//! The tiering advisor (HSP-326) and its applicable half (HSP-418): the pure
//! core, its validated configuration, and the one door through which a
//! recommendation may become a placement.
//!
//! The advisor recommends, per digest, the tier a blob would live in **given the
//! facts the platform really has**, and cites every fact it used. By itself it
//! never places anything.
//!
//! # Facts that exist and facts that do not
//!
//! | Fact | Source | Status |
//! | --- | --- | --- |
//! | `size_bytes` | content store metadata | used |
//! | `age_secs` (since last written or reused) | content store metadata | used when the store keeps a date |
//! | `references` (roots of the repository naming the digest) | catalog ledger | used |
//! | tier costs | deployment configuration | used |
//! | read-route counters (`gets`, `heads`, `range_gets`, `bytes_served`) | the backend's own counters (HSP-415, `hodei-hub-s3::ReadRouteCounters`) | cited WHEN the backend keeps them, at STORE level |
//! | access frequency, per digest across the deployment | process-local observations cover only one route | **globally missing** |
//! | last access, per digest across the deployment | process-local observations cover only one route | **globally missing** |
//!
//! The advisor cites retained process-local observations separately. An explicit
//! optional usage guard may defer advice from positive activity or return unknown
//! when partial history cannot establish low usage. The base eligibility remains
//! unchanged and never implies coverage of other routes or replicas.
//!
//! A missing fact is never invented or defaulted: it is listed in
//! `missing_facts`, and recency means "since last written", never "since last
//! read". A backend that keeps read-route counters (an S3 store served by
//! HSP-415's instrumentation) has its MEASURED numbers cited with their
//! provenance -- but at store level only: a cumulative counter of a whole
//! store is not one digest's recency, and it is never dressed up as one. A
//! backend without them (the file store) is declared as such.
//!
//! The vendor's storage class is NOT modeled: a tier is Hodei's LOGICAL
//! policy (hot, warm, cold -- conditions and logical cost). What storage
//! class the provider applies at the destination a placement points to is
//! that destination's own business, never a field of a tier.
//!
//! # The decision
//!
//! Tiers are ordered from hottest to coldest. A tier is *eligible* for a blob
//! when every one of its conditions holds: the blob is at least `min_age_secs`
//! old (an unknown age satisfies only a tier whose `min_age_secs` is 0), at
//! least `min_size_bytes` long, and referenced by at most `max_references`
//! roots. The recommendation is the **coldest eligible tier**; the hottest tier
//! has no conditions, so there is always one. The function is pure: same policy
//! and facts, same advice.
//!
//! # Placement: applicable, but only under an explicit decision (HSP-418)
//!
//! A recommendation becomes a placement ONLY through [`TieringExecutor`],
//! which the deployment constructs only when its configuration enables
//! placement, and which runs ONLY when a caller hands it an explicit
//! [`PlacementDecision`] -- a value only `PlacementDecision::explicit` builds,
//! naming the digest, the tier and WHO decided. There is no schedule, no
//! timer, no cron, and no code path that places by recommendation: a
//! recommendation the operator never acted on moves no byte. A placement
//! copies and verifies (the migration machinery), and switches reads through
//! the location journal -- it NEVER retires the origin and NEVER deletes:
//! retirement stays the operator's separate, explicit relocation call, holds
//! gate it there, and tiering holds no delete capability at all.

use hodei_evidence::ContentDigest;
use serde::{Deserialize, Serialize};

use crate::recovery::{Migrator, Moved, RelocateOperation, Relocated, Relocator};

/// Facts unavailable across the deployment. Process-local measurements are
/// cited separately and do not imply complete per-digest coverage.
pub const MISSING_FACTS: [&str; 2] = ["access_frequency", "last_access"];

/// The read-route facts a backend MEASURED about its own reads (HSP-418).
/// They are the numbers HSP-415's instrumentation counts on a store that
/// keeps them (`hodei-hub-s3::ReadRouteCounters`: `gets`, `heads`,
/// `range_gets`, `bytes_served`); the advisor cites them as they were
/// measured, at STORE level, with the provenance the deployment declares --
/// they are never scaled, divided or extrapolated into a per-digest
/// frequency, and a backend that keeps none is declared, not guessed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MeasuredReads {
    /// Whole-object reads the backend counted.
    pub gets: u64,
    /// Head calls the backend counted.
    pub heads: u64,
    /// Range reads the backend counted.
    pub range_gets: u64,
    /// The bytes the read route actually served.
    pub bytes_served: u64,
    /// Where the numbers come from: the counter's own name and slice (for
    /// example `hodei-hub-s3::ReadRouteCounters, HSP-415, since boot`).
    pub source: String,
}

pub(crate) const USAGE_WINDOW_SECS: u64 = 3600;
pub(crate) const USAGE_RETENTION_SECS: u64 = 24 * USAGE_WINDOW_SECS;
pub(crate) const USAGE_MAX_WINDOWS: usize = 10_000;

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct UsageWindow {
    pub window_start: u64,
    pub authorized: u64,
    pub heads: u64,
    pub started: u64,
    pub ranges: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub cache_mixed: u64,
    pub cache_unknown: u64,
    pub completed: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub bytes_emitted: u64,
    // A successful HEAD or the first server-side body poll, never completion.
    pub last_access: Option<u64>,
}

#[derive(Debug, Default)]
struct UsageState {
    windows: std::collections::BTreeMap<(String, String, String, u64), UsageWindow>,
    pruned_window: Option<u64>,
}

/// Bounded, volatile observations for this server process only.
#[derive(Debug, Default)]
pub struct UsageObservations {
    state: std::sync::Mutex<UsageState>,
}

impl UsageObservations {
    pub(crate) fn update(
        &self,
        account: &str,
        repository: &str,
        digest: &str,
        update: impl FnOnce(&mut UsageWindow),
    ) {
        let Ok(elapsed) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
            return;
        };
        let now = elapsed.as_secs();
        self.update_at(now, account, repository, digest, update);
    }

    fn update_at(
        &self,
        now: u64,
        account: &str,
        repository: &str,
        digest: &str,
        update: impl FnOnce(&mut UsageWindow),
    ) {
        let window = now / USAGE_WINDOW_SECS * USAGE_WINDOW_SECS;
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.pruned_window != Some(window) {
            state
                .windows
                .retain(|(_, _, _, start), _| start.saturating_add(USAGE_RETENTION_SECS) > now);
            state.pruned_window = Some(window);
        }
        let windows = &mut state.windows;
        let key = (
            account.to_owned(),
            repository.to_owned(),
            digest.to_owned(),
            window,
        );
        if !windows.contains_key(&key) && windows.len() >= USAGE_MAX_WINDOWS {
            return;
        }
        let entry = windows.entry(key).or_insert_with(|| UsageWindow {
            window_start: window,
            ..UsageWindow::default()
        });
        update(entry);
    }

    pub(crate) fn mark_access(&self, account: &str, repository: &str, digest: &str) {
        let Ok(elapsed) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
            return;
        };
        let at = elapsed.as_secs();
        self.update_at(at, account, repository, digest, |entry| {
            entry.last_access = Some(entry.last_access.map_or(at, |last| last.max(at)));
        });
    }

    #[cfg(test)]
    pub(crate) fn seed_windows(&self, account: &str, repository: &str, digest: &str, count: u64) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let current = now / USAGE_WINDOW_SECS * USAGE_WINDOW_SECS;
        let mut state = self.state.lock().unwrap();
        for offset in 0..count {
            let start = current.saturating_sub(offset * USAGE_WINDOW_SECS);
            state.windows.insert(
                (account.into(), repository.into(), digest.into(), start),
                UsageWindow {
                    window_start: start,
                    authorized: 2,
                    heads: 3,
                    ranges: 4,
                    started: 1,
                    completed: 5,
                    failed: 6,
                    cancelled: 7,
                    bytes_emitted: 8,
                    cache_hits: 9,
                    cache_misses: 10,
                    cache_mixed: 11,
                    cache_unknown: 12,
                    last_access: Some(start),
                    ..UsageWindow::default()
                },
            );
        }
        state.pruned_window = None;
    }

    pub(crate) fn snapshot(
        &self,
        account: &str,
        repository: &str,
        digest: &str,
    ) -> Vec<UsageWindow> {
        let Ok(elapsed) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
            return Vec::new();
        };
        let now = elapsed.as_secs();
        let Ok(mut state) = self.state.lock() else {
            return Vec::new();
        };
        let window = now / USAGE_WINDOW_SECS * USAGE_WINDOW_SECS;
        if state.pruned_window != Some(window) {
            state
                .windows
                .retain(|(_, _, _, start), _| start.saturating_add(USAGE_RETENTION_SECS) > now);
            state.pruned_window = Some(window);
        }
        let from = (
            account.to_owned(),
            repository.to_owned(),
            digest.to_owned(),
            0,
        );
        let through = (
            account.to_owned(),
            repository.to_owned(),
            digest.to_owned(),
            u64::MAX,
        );
        state
            .windows
            .range(from..=through)
            .filter(|((_, _, _, start), _)| start.saturating_add(USAGE_RETENTION_SECS) > now)
            .map(|(_, v)| v.clone())
            .collect()
    }
}

const BYTES_PER_GIB: u128 = 1 << 30;

/// One tier of the configured ladder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TierConfig {
    /// The tier name, `[a-z0-9_-]{1,32}`, unique.
    pub name: String,
    /// What a GiB costs in this tier per month, in millionths of `cost_unit`.
    pub monthly_cost_micro_per_gib: u64,
    /// The blob must be at least this old (seconds since written or reused).
    #[serde(default)]
    pub min_age_secs: u64,
    /// The blob must be at least this long (bytes): tiny blobs are not worth moving.
    #[serde(default)]
    pub min_size_bytes: u64,
    /// The blob must be referenced by at most this many roots of the
    /// repository: a widely shared blob stays hot.
    #[serde(default)]
    pub max_references: Option<u32>,
}

/// An explicit, read-only guard against recommending cold tiers from incomplete use data.
/// No field has a default: enabling the guard requires all thresholds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageGuard {
    /// A HEAD or stream start within this many seconds delays a cold recommendation.
    pub recent_access_secs: u64,
    /// Count observed stream starts in hourly windows wholly inside this lookback.
    pub frequency_window_secs: u64,
    /// At least this many starts delays a cold recommendation; incomplete streams count.
    pub min_observed_starts: u64,
}

/// The `[tiering]` section: tiers, thresholds and the cost bounds of the endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TieringConfig {
    /// A label for the cost figures (for example `USD`), 1 to 8 characters.
    #[serde(default = "default_cost_unit")]
    pub cost_unit: String,
    /// Tiers from hottest to coldest, 1 to 8.
    pub tiers: Vec<TierConfig>,
    /// The most digests one answer advises on (1 to 1000).
    #[serde(default = "default_max_digests")]
    pub max_digests: usize,
    /// The most ledger rows one request may read (1 to 100000).
    #[serde(default = "default_max_rows")]
    pub max_rows: usize,
    /// The most bytes of one answer (1024 to 4 MiB).
    #[serde(default = "default_max_response_bytes")]
    pub max_response_bytes: usize,
    /// The deadline of one request, in seconds (1 to 120).
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// The most requests served at once (1 to 32).
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: usize,
    /// Whether the deployment made the advisor APPLICABLE (HSP-418, opt-in):
    /// a tiering executor may be constructed at all. False -- the default --
    /// keeps the advisor read-only forever, and nothing in the platform
    /// places a byte by recommendation. Enabling it does NOT place anything
    /// by itself: a placement still needs an explicit decision naming the
    /// digest, the tier and who decided, and there is no schedule anywhere
    /// that could issue one.
    #[serde(default)]
    pub placement_enabled: bool,
    /// Optional use-based deferral of advice. Absent preserves the legacy policy.
    /// This guard never authorizes or executes placement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_guard: Option<UsageGuard>,
}

fn default_cost_unit() -> String {
    "USD".to_string()
}
fn default_max_digests() -> usize {
    200
}
fn default_max_rows() -> usize {
    10_000
}
fn default_max_response_bytes() -> usize {
    256 * 1024
}
fn default_timeout_secs() -> u64 {
    20
}
fn default_max_concurrent() -> usize {
    4
}

fn bad(message: impl std::fmt::Display) -> String {
    format!("Invalid tiering configuration: {message}")
}

impl TieringConfig {
    /// Checks every range and the shape of the ladder. A configuration that
    /// fails here stops the boot.
    pub fn validate(&self) -> Result<(), String> {
        if self.cost_unit.is_empty()
            || self.cost_unit.len() > 8
            || !self.cost_unit.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Err(bad("cost_unit must be 1 to 8 alphanumeric characters"));
        }
        if self.tiers.is_empty() || self.tiers.len() > 8 {
            return Err(bad("tiers must declare between 1 and 8 tiers"));
        }
        let ranges = [
            ("max_digests", self.max_digests as u64, 1, 1_000),
            ("max_rows", self.max_rows as u64, 1, 100_000),
            (
                "max_response_bytes",
                self.max_response_bytes as u64,
                1_024,
                4 * 1024 * 1024,
            ),
            ("timeout_secs", self.timeout_secs, 1, 120),
            ("max_concurrent", self.max_concurrent as u64, 1, 32),
        ];
        for (name, value, low, high) in ranges {
            if !(low..=high).contains(&value) {
                return Err(bad(format_args!(
                    "{name} must be between {low} and {high}, and {value} was given"
                )));
            }
        }
        if let Some(guard) = &self.usage_guard {
            let minimum = usage_guard_min_response_bytes();
            if self.max_response_bytes < minimum {
                return Err(bad(format!(
                    "usage_guard requires max_response_bytes >= {minimum}; configured {}",
                    self.max_response_bytes
                )));
            }
            if !(1..=USAGE_RETENTION_SECS).contains(&guard.recent_access_secs) {
                return Err(bad(
                    "usage_guard.recent_access_secs must fit retained history",
                ));
            }
            if !(USAGE_WINDOW_SECS..=USAGE_RETENTION_SECS).contains(&guard.frequency_window_secs)
                || guard.frequency_window_secs % USAGE_WINDOW_SECS != 0
            {
                return Err(bad(
                    "usage_guard.frequency_window_secs must be whole retained hours",
                ));
            }
            if guard.min_observed_starts == 0 {
                return Err(bad("usage_guard.min_observed_starts must be positive"));
            }
        }
        let mut seen = std::collections::HashSet::new();
        for (index, tier) in self.tiers.iter().enumerate() {
            if tier.name.is_empty()
                || tier.name.len() > 32
                || !tier
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
            {
                return Err(bad(format_args!(
                    "tier name '{}' must match [a-z0-9_-]{{1,32}}",
                    tier.name
                )));
            }
            if !seen.insert(tier.name.as_str()) {
                return Err(bad(format_args!("tier '{}' is declared twice", tier.name)));
            }
            if tier.monthly_cost_micro_per_gib > 1_000_000_000_000 {
                return Err(bad(format_args!(
                    "tier '{}': monthly_cost_micro_per_gib is above 1000000000000",
                    tier.name
                )));
            }
            if index == 0 {
                if tier.min_age_secs != 0
                    || tier.min_size_bytes != 0
                    || tier.max_references.is_some()
                {
                    return Err(bad(format_args!(
                        "the hottest tier '{}' is the baseline and takes no conditions",
                        tier.name
                    )));
                }
            } else {
                let hotter = &self.tiers[index - 1];
                if tier.monthly_cost_micro_per_gib > hotter.monthly_cost_micro_per_gib {
                    return Err(bad(format_args!(
                        "tier '{}' costs more than the hotter tier '{}': tiers go from hottest to coldest, cheapest last",
                        tier.name, hotter.name
                    )));
                }
                if tier.min_age_secs < hotter.min_age_secs {
                    return Err(bad(format_args!(
                        "tier '{}' accepts younger blobs than the hotter tier '{}': min_age_secs must not decrease",
                        tier.name, hotter.name
                    )));
                }
            }
            if tier.min_age_secs > 10 * 365 * 24 * 3600 {
                return Err(bad(format_args!(
                    "tier '{}': min_age_secs is above ten years",
                    tier.name
                )));
            }
        }
        Ok(())
    }
}

/// What is known of one blob. `age_secs` is `None` when the store keeps no date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Facts {
    /// The bytes of the blob.
    pub size_bytes: u64,
    /// Seconds since it was last written or reused, if the store says.
    pub age_secs: Option<u64>,
    /// How many roots of the repository name this digest.
    pub references: u32,
}

/// One cited fact: what was measured and the rule it was compared with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Citation {
    /// The fact: `size_bytes`, `age_secs`, `references` or `cost`.
    pub fact: &'static str,
    /// The value used, when it has one.
    pub value: Option<u64>,
    /// The rule it satisfied, or the one that kept a colder tier away.
    pub rule: String,
}

/// The recommendation for one blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Advice {
    /// The coldest eligible tier.
    pub recommended_tier: String,
    /// The facts the decision rests on.
    pub facts: Facts,
    /// Every fact used, with the rule it met.
    pub reasons: Vec<Citation>,
    /// Why the next colder tier was not recommended, if there is one.
    pub colder_tier_blocked_by: Option<Citation>,
    /// Monthly cost of the blob in the recommended tier (millionths of the unit).
    pub monthly_cost_micro: u128,
    /// Monthly cost in the hottest tier, for comparison.
    pub hottest_monthly_cost_micro: u128,
    /// The facts the platform does not have and the advice could not use.
    pub missing_facts: Vec<&'static str>,
    /// What a backend MEASURED about its reads (HSP-415's read-route
    /// counters), cited with its provenance; or the declaration that this
    /// backend keeps no such counters. Empty only for the plain [`advise`]
    /// call, whose shape predates the measurements (HSP-418): the keys above
    /// never change.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub read_facts: Vec<Citation>,
}

fn monthly_cost(size_bytes: u64, micro_per_gib: u64) -> u128 {
    // Rounded up: an estimate never understates a cost to zero for a real blob.
    (u128::from(size_bytes) * u128::from(micro_per_gib)).div_ceil(BYTES_PER_GIB)
}

/// The first condition of `tier` that `facts` do not meet, if any.
fn blocker(tier: &TierConfig, facts: &Facts) -> Option<Citation> {
    match facts.age_secs {
        None if tier.min_age_secs > 0 => {
            return Some(Citation {
                fact: "age_secs",
                value: None,
                rule: format!(
                    "unknown age cannot satisfy min_age_secs {} of tier '{}'",
                    tier.min_age_secs, tier.name
                ),
            });
        }
        Some(age) if age < tier.min_age_secs => {
            return Some(Citation {
                fact: "age_secs",
                value: Some(age),
                rule: format!(
                    "< min_age_secs {} of tier '{}'",
                    tier.min_age_secs, tier.name
                ),
            });
        }
        _ => {}
    }
    if facts.size_bytes < tier.min_size_bytes {
        return Some(Citation {
            fact: "size_bytes",
            value: Some(facts.size_bytes),
            rule: format!(
                "< min_size_bytes {} of tier '{}'",
                tier.min_size_bytes, tier.name
            ),
        });
    }
    if let Some(max) = tier.max_references
        && facts.references > max
    {
        return Some(Citation {
            fact: "references",
            value: Some(u64::from(facts.references)),
            rule: format!("> max_references {max} of tier '{}'", tier.name),
        });
    }
    None
}

/// The pure decision. `tiers` must have passed [`TieringConfig::validate`].
///
/// Returns `None` only for an empty ladder (a configuration that cannot exist
/// once validated), so the caller fails closed instead of inventing a tier.
pub fn advise(tiers: &[TierConfig], facts: Facts) -> Option<Advice> {
    // The shape the read-only advisor always answered (HSP-326): no measured
    // reads in the answer, no new key in its JSON.
    let mut advice = advise_measured(tiers, facts, None)?;
    advice.read_facts.clear();
    Some(advice)
}

pub(crate) fn advise_observed(
    tiers: &[TierConfig],
    facts: Facts,
    windows: &[UsageWindow],
) -> Option<Advice> {
    let mut advice = advise(tiers, facts)?;
    if !windows.is_empty() {
        let starts = windows
            .iter()
            .fold(0u64, |sum, window| sum.saturating_add(window.started));
        let last = windows.iter().filter_map(|window| window.last_access).max();
        advice.read_facts.push(Citation {
            fact: "observed_stream_starts",
            value: Some(starts),
            rule: "partial; local process and authorized repository".to_owned(),
        });
        advice.read_facts.push(Citation {
            fact: "observed_last_access_unix_secs",
            value: last,
            rule: "HEAD or server stream start; not client receipt".to_owned(),
        });
    }
    Some(advice)
}

/// Evaluates the explicitly configured guard using positive process-local facts.
/// Missing or partial history cannot establish low usage, so it remains unknown.
pub(crate) fn guarded_advice(
    config: &TieringConfig,
    facts: Facts,
    windows: &[UsageWindow],
    now: Option<u64>,
) -> Option<serde_json::Value> {
    let base = advise_observed(&config.tiers, facts, windows)?;
    let mut entry = serde_json::to_value(&base).ok()?;
    let Some(guard) = config.usage_guard.as_ref() else {
        return Some(entry);
    };
    let hottest = config.tiers.first()?;
    // A wall-clock rollback can leave future accesses inside the current hour.
    // Reject the whole contaminated window for both signals, not just recency.
    let timely_windows = windows.iter().filter(|window| {
        now.is_some_and(|at| {
            window.window_start <= at && window.last_access.is_some_and(|last| last <= at)
        })
    });
    let last = timely_windows
        .clone()
        .filter_map(|window| window.last_access)
        .max();
    let cutoff = now.map(|at| at.saturating_sub(guard.frequency_window_secs));
    let starts = cutoff.map(|cutoff| {
        timely_windows
            .filter(|window| window.window_start >= cutoff)
            .fold(0u64, |sum, window| sum.saturating_add(window.started))
    });
    let signal = if let (Some(at), Some(last)) = (now, last)
        && at
            .checked_sub(last)
            .is_some_and(|age| age <= guard.recent_access_secs)
    {
        Some(Citation {
            fact: "observed_last_access_unix_secs",
            value: Some(last),
            rule: format!(
                "within configured recent_access_secs {}",
                guard.recent_access_secs
            ),
        })
    } else if let Some(starts) = starts
        && starts >= guard.min_observed_starts
    {
        Some(Citation {
            fact: "observed_stream_starts",
            value: Some(starts),
            rule: format!(
                ">= configured min_observed_starts {} in {} seconds; aligned hourly lower bound",
                guard.min_observed_starts, guard.frequency_window_secs
            ),
        })
    } else {
        None
    };
    entry["base_recommended_tier"] = serde_json::json!(base.recommended_tier);
    entry["base_monthly_cost_micro"] = serde_json::json!(base.monthly_cost_micro);
    match signal {
        Some(reason) => {
            // Recompute citations and estimated cost for the effective hot tier.
            let effective = advise(&config.tiers[..1], facts)?;
            entry["recommended_tier"] = serde_json::json!(hottest.name);
            entry["monthly_cost_micro"] = serde_json::json!(effective.monthly_cost_micro);
            entry["reasons"] = serde_json::json!(effective.reasons);
            entry["colder_tier_blocked_by"] = if base.recommended_tier != hottest.name {
                serde_json::json!(reason)
            } else {
                serde_json::Value::Null
            };
            entry["usage_guard"] = serde_json::json!({"state": "deferred", "reason": reason,
                "coverage": "partial; this process and authorized repository only"});
        }
        None => {
            entry["recommended_tier"] = serde_json::Value::Null;
            entry["monthly_cost_micro"] = serde_json::Value::Null;
            entry["reasons"] = serde_json::json!([]);
            entry["colder_tier_blocked_by"] = serde_json::Value::Null;
            entry["usage_guard"] = serde_json::json!({"state": "unknown",
                "reason": "partial history or invalid time; no effective recommendation"});
        }
    }
    Some(entry)
}

fn summarize_usage(windows: &[crate::tiering::UsageWindow]) -> serde_json::Value {
    if windows.is_empty() {
        return serde_json::json!({"window_count": 0, "coverage": "partial; no observations"});
    }
    let mut total = crate::tiering::UsageWindow::default();
    for w in windows {
        total.authorized = total.authorized.saturating_add(w.authorized);
        total.heads = total.heads.saturating_add(w.heads);
        total.started = total.started.saturating_add(w.started);
        total.ranges = total.ranges.saturating_add(w.ranges);
        total.cache_hits = total.cache_hits.saturating_add(w.cache_hits);
        total.cache_misses = total.cache_misses.saturating_add(w.cache_misses);
        total.cache_mixed = total.cache_mixed.saturating_add(w.cache_mixed);
        total.cache_unknown = total.cache_unknown.saturating_add(w.cache_unknown);
        total.completed = total.completed.saturating_add(w.completed);
        total.failed = total.failed.saturating_add(w.failed);
        total.cancelled = total.cancelled.saturating_add(w.cancelled);
        total.bytes_emitted = total.bytes_emitted.saturating_add(w.bytes_emitted);
        total.last_access = total.last_access.max(w.last_access);
    }
    total.window_start = windows.first().map_or(0, |w| w.window_start);
    serde_json::json!({
        "window_count": windows.len(),
        "window_seconds": crate::tiering::USAGE_WINDOW_SECS,
        "retention_seconds": crate::tiering::USAGE_RETENTION_SECS,
        "first_window": windows.first().map(|w| w.window_start),
        "last_window": windows.last().map(|w| w.window_start),
        "totals": total,
        "coverage": "partial; one process/repository asset route; loss or restart possible",
        "completion": "server body only",
    })
}

pub(crate) fn advice_entry(
    config: &TieringConfig,
    facts: Facts,
    windows: &[UsageWindow],
    now: Option<u64>,
    digest: &str,
) -> Option<serde_json::Value> {
    let mut entry = guarded_advice(config, facts, windows, now)?;
    entry["observed_usage"] = summarize_usage(windows);
    entry["cost_provenance"] = serde_json::json!("estimate; not measured or billed");
    entry["digest"] = serde_json::json!(digest);
    entry["status"] = serde_json::json!("advised");
    Some(entry)
}

pub(crate) fn advice_envelope(
    repository: &str,
    config: &TieringConfig,
    entries: Vec<serde_json::Value>,
    rows: usize,
    next_after: Option<&str>,
    cut_by: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "repository": repository, "read_only": true, "cost_unit": config.cost_unit,
        "tiers": config.tiers.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        "entries": entries, "truncated": cut_by.is_some(), "truncated_by": cut_by,
        "next_after": next_after, "rows_read": rows, "missing_facts": MISSING_FACTS,
    })
}

/// The minimum reserves one full guarded entry using the production builders.
/// Bounds: eight validated 32-byte tier names, 128 ASCII repository bytes
/// (the repository creation contract), a SHA-512 digest/cursor, all numeric
/// fields widened to u64::MAX and costs to 39 digits. Imported malformed names
/// or digests remain subject to the endpoint's dynamic 413, not this floor.
pub(crate) fn usage_guard_min_response_bytes() -> usize {
    static FLOOR: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *FLOOR.get_or_init(|| {
        let config = TieringConfig {
            cost_unit: "U".repeat(8),
            tiers: (0..8)
                .map(|i| TierConfig {
                    name: format!("{}{}", "t".repeat(31), i),
                    monthly_cost_micro_per_gib: 1_000_000_000_000,
                    min_age_secs: 0,
                    min_size_bytes: 0,
                    max_references: None,
                })
                .collect(),
            max_digests: 1000,
            max_rows: 100_000,
            max_response_bytes: 4 * 1024 * 1024,
            timeout_secs: 120,
            max_concurrent: 32,
            placement_enabled: false,
            usage_guard: Some(UsageGuard {
                recent_access_secs: 86400,
                frequency_window_secs: 86400,
                min_observed_starts: u64::MAX,
            }),
        };
        let now = 1_000_000;
        let mut window = UsageWindow {
            window_start: now,
            last_access: Some(1),
            ..Default::default()
        };
        window.authorized = u64::MAX;
        window.heads = u64::MAX;
        window.started = u64::MAX;
        window.ranges = u64::MAX;
        window.cache_hits = u64::MAX;
        window.cache_misses = u64::MAX;
        window.cache_mixed = u64::MAX;
        window.cache_unknown = u64::MAX;
        window.completed = u64::MAX;
        window.failed = u64::MAX;
        window.cancelled = u64::MAX;
        window.bytes_emitted = u64::MAX;
        let windows = vec![window; 24];
        let mut recent_windows = windows.clone();
        for window in &mut recent_windows {
            window.last_access = Some(now);
        }
        let facts = Facts {
            size_bytes: 1 << 30,
            age_secs: Some(u64::MAX),
            references: u32::MAX,
        };
        let digest = format!("sha512:{}", "f".repeat(128));
        let mut max_bytes = 0;
        for (history, clock) in [
            (&windows[..], Some(now)),
            (&recent_windows[..], Some(now)),
            (&windows[..], Some(now + 172800)),
            (&[][..], None),
        ] {
            let Some(entry) = advice_entry(&config, facts, history, clock, &digest) else {
                return usize::MAX;
            };
            let mut response = advice_envelope(
                &"r".repeat(128),
                &config,
                vec![entry],
                usize::MAX,
                Some(&digest),
                Some("digests"),
            );
            widen_budget_numbers(&mut response);
            // `false` is one byte longer than `true`; reserve it with a cursor.
            response["truncated"] = serde_json::json!(false);
            let Some(entry) = response["entries"][0].as_object_mut() else {
                return usize::MAX;
            };
            for field in [
                "monthly_cost_micro",
                "hottest_monthly_cost_micro",
                "base_monthly_cost_micro",
            ] {
                // Quoting a 39-digit u128 is a conservative two-byte surplus.
                if entry.get(field).is_some_and(|v| !v.is_null()) {
                    entry.insert(field.into(), serde_json::json!("9".repeat(39)));
                }
            }
            let Ok(bytes) = serde_json::to_vec(&response) else {
                return usize::MAX;
            };
            max_bytes = max_bytes.max(bytes.len());
        }
        max_bytes
    })
}

fn widen_budget_numbers(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Number(_) => *value = serde_json::json!(u64::MAX),
        serde_json::Value::Array(items) => items.iter_mut().for_each(widen_budget_numbers),
        serde_json::Value::Object(fields) => fields.values_mut().for_each(widen_budget_numbers),
        _ => {}
    }
}

/// The same decision, with what the backend MEASURED about reads (HSP-418):
/// `Some(measured)` cites the counters with their provenance, `None` declares
/// that this backend keeps no read-route counters -- the absence is stated,
/// never papered over with a zero. Everything else is exactly [`advise`].
pub fn advise_measured(
    tiers: &[TierConfig],
    facts: Facts,
    measured: Option<&MeasuredReads>,
) -> Option<Advice> {
    let hottest = tiers.first()?;
    let chosen = tiers
        .iter()
        .rposition(|tier| blocker(tier, &facts).is_none())?;
    let tier = &tiers[chosen];
    let mut reasons = Vec::new();
    if tier.min_age_secs > 0 {
        reasons.push(Citation {
            fact: "age_secs",
            value: facts.age_secs,
            rule: format!(
                ">= min_age_secs {} of tier '{}'",
                tier.min_age_secs, tier.name
            ),
        });
    }
    if tier.min_size_bytes > 0 {
        reasons.push(Citation {
            fact: "size_bytes",
            value: Some(facts.size_bytes),
            rule: format!(
                ">= min_size_bytes {} of tier '{}'",
                tier.min_size_bytes, tier.name
            ),
        });
    }
    if let Some(max) = tier.max_references {
        reasons.push(Citation {
            fact: "references",
            value: Some(u64::from(facts.references)),
            rule: format!("<= max_references {max} of tier '{}'", tier.name),
        });
    }
    let cost = monthly_cost(facts.size_bytes, tier.monthly_cost_micro_per_gib);
    reasons.push(Citation {
        fact: "cost",
        value: u64::try_from(cost).ok(),
        rule: format!(
            "{} micro per GiB-month of tier '{}'",
            tier.monthly_cost_micro_per_gib, tier.name
        ),
    });
    // The measured reads, as measured, with their provenance. Store-level
    // facts about the route: never converted into a digest's recency.
    let read_facts = match measured {
        Some(m) => {
            let mut cited = Vec::with_capacity(4);
            for (fact, value) in [
                ("read_gets", m.gets),
                ("read_heads", m.heads),
                ("read_range_gets", m.range_gets),
                ("read_bytes_served", m.bytes_served),
            ] {
                cited.push(Citation {
                    fact,
                    value: Some(value),
                    rule: format!("measured by {}", m.source),
                });
            }
            cited
        }
        None => vec![Citation {
            fact: "read_route_counters",
            value: None,
            rule: "this backend keeps no read-route counters (HSP-415): read \
                   frequency is unknown, never inferred"
                .to_string(),
        }],
    };
    let mut missing_facts = MISSING_FACTS.to_vec();
    if facts.age_secs.is_none() {
        missing_facts.push("age_secs");
    }
    Some(Advice {
        recommended_tier: tier.name.clone(),
        facts,
        reasons,
        colder_tier_blocked_by: tiers.get(chosen + 1).and_then(|next| blocker(next, &facts)),
        monthly_cost_micro: cost,
        hottest_monthly_cost_micro: monthly_cost(
            facts.size_bytes,
            hottest.monthly_cost_micro_per_gib,
        ),
        missing_facts,
        read_facts,
    })
}

/// The validated advisor: the ladder, the bounds and the gate on concurrency.
/// It holds no connection and writes nothing.
#[derive(Debug)]
pub struct TieringAdvisor {
    config: TieringConfig,
    permits: std::sync::Arc<tokio::sync::Semaphore>,
}

impl TieringAdvisor {
    /// Builds the advisor from a configuration, validating it again so no
    /// caller can hold an unchecked one.
    pub fn new(config: TieringConfig) -> Result<Self, String> {
        config.validate()?;
        let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(config.max_concurrent));
        Ok(Self { config, permits })
    }

    /// The validated configuration.
    pub fn config(&self) -> &TieringConfig {
        &self.config
    }

    /// A place among the requests served at once, or `None` when all are taken.
    pub fn try_reserve(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.permits.clone().try_acquire_owned().ok()
    }

    /// Whether the deployment made the advisor applicable (HSP-418).
    pub fn placement_enabled(&self) -> bool {
        self.config.placement_enabled
    }
}

/// The EXPLICIT decision to place one digest in one tier (HSP-418). There is
/// no other constructor and no default: no recommendation, no schedule and no
/// background task can build one -- an operator (or the ticket that speaks for
/// one) names the digest, the tier and WHO decided, and that value is the only
/// key [`TieringExecutor::place`] accepts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlacementDecision {
    /// The content to place, `sha256:<hex>`.
    pub digest: ContentDigest,
    /// The tier it goes to. It must exist in the ladder and the blob's facts
    /// must satisfy it: an explicit decision is not a license to break the
    /// policy, it is the operator choosing among the tiers the facts allow.
    pub tier: String,
    /// Who decided (the operator or the ticket that speaks for one). It goes
    /// in the report, so every placement carries its provenance.
    pub decided_by: String,
}

impl PlacementDecision {
    /// The one way to decide a placement. Returns `None` for a decision with
    /// no decider: an unnamed decision is a decision nobody made.
    pub fn explicit(digest: ContentDigest, tier: &str, decided_by: &str) -> Option<Self> {
        (tier.len() <= 32 && !decided_by.trim().is_empty()).then_some(Self {
            digest,
            tier: tier.to_string(),
            decided_by: decided_by.trim().to_string(),
        })
    }
}

/// Why a placement did not happen.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlacementError {
    /// The deployment did not enable placement: the advisor stays read-only.
    #[error(
        "placement is not enabled in the tiering configuration: nothing is placed by recommendation"
    )]
    Disabled,
    /// The decision names a tier the ladder does not declare.
    #[error("tier '{tier}' is not declared in the ladder")]
    UnknownTier {
        /// The tier the decision named.
        tier: String,
    },
    /// The blob's facts do not satisfy the tier's conditions. The citation is
    /// the FIRST condition that failed, the same the advice reports.
    #[error("tier '{tier}' does not accept these facts: {blocked}")]
    NotEligible {
        /// The tier the decision named.
        tier: String,
        /// The condition that refused the blob.
        blocked: String,
    },
    /// The places of the migration or the relocation are taken.
    #[error("too many placements are running")]
    Busy,
    /// The copy to the tier's destination did not verify: the verdict
    /// the migration machinery gave, said as it said it.
    #[error("the copy did not verify: {0:?}")]
    TransferFailed(Moved),
    /// The switch of reads did not verify through the journal: the
    /// verdict the journal gave, said as it said it.
    #[error("the switch did not verify: {0:?}")]
    SwitchFailed(Relocated),
}

/// What a placement did (HSP-418). It never reports a deletion: a placement
/// copies, verifies and switches -- the origin copy stays exactly where it
/// was, and its retirement remains the operator's separate relocation call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlacementReport {
    /// The content placed, `sha256:<hex>`.
    pub digest: String,
    /// The tier the decision named.
    pub tier: String,
    /// Who decided.
    pub decided_by: String,
    /// The coldest eligible tier the advisor would have recommended.
    pub recommended_tier: String,
    /// Whether the decision chose the recommended tier.
    pub matches_recommendation: bool,
    /// The bytes copied and verified in the destination.
    pub bytes_copied: u64,
    /// The verdict of the copy-and-verify phase, said as the migration
    /// machinery said it: the phases of a placement travel apart, so a
    /// reader can tell what was copied, what was re-read and what was
    /// not attempted.
    pub copy: Moved,
    /// The verdict of the switch phase, said as the journal said it.
    pub switched: bool,
    /// Always `true`: the origin copy is intact, and tiering holds no delete
    /// capability at all. Retirement is a separate, explicit relocation.
    pub origin_retained: bool,
    /// Every fact the eligibility judgment used (the advice's citations).
    pub reasons: Vec<Citation>,
}

/// The applicable half of the advisor (HSP-418): the one door through which a
/// tier recommendation becomes bytes in a destination. It is built only when
/// the deployment enabled placement, it runs only for an explicit
/// [`PlacementDecision`], and it is composed of the deployment's OWN
/// migration machinery: the same Dgraph authority, the same location journal,
/// the same bounded transfer. There is no schedule, no timer and no cron
/// anywhere in this type, and no method but `place` moves a byte.
pub struct TieringExecutor {
    advisor: std::sync::Arc<TieringAdvisor>,
    migrator: std::sync::Arc<Migrator>,
    relocator: std::sync::Arc<Relocator>,
}

impl TieringExecutor {
    /// Builds the executor from the deployment's advisor and its migration
    /// machinery. Refuses when the configuration did not enable placement:
    /// an applicable advisor is opt-in, never a default.
    pub fn new(
        advisor: std::sync::Arc<TieringAdvisor>,
        migrator: std::sync::Arc<Migrator>,
        relocator: std::sync::Arc<Relocator>,
    ) -> Result<Self, PlacementError> {
        if !advisor.placement_enabled() {
            return Err(PlacementError::Disabled);
        }
        Ok(Self {
            advisor,
            migrator,
            relocator,
        })
    }

    /// The validated configuration.
    pub fn config(&self) -> &TieringConfig {
        self.advisor.config()
    }

    /// The plan the decision produces, judged against `facts`: pure, executes
    /// nothing. The tier must be declared, and the blob's facts must satisfy
    /// it -- an unknown age satisfies only a tier with no age condition,
    /// exactly as the advice says.
    pub fn plan(
        &self,
        decision: &PlacementDecision,
        facts: Facts,
    ) -> Result<(String, Vec<Citation>), PlacementError> {
        let tiers = &self.advisor.config().tiers;
        let Some(tier) = tiers.iter().find(|t| t.name == decision.tier) else {
            return Err(PlacementError::UnknownTier {
                tier: decision.tier.clone(),
            });
        };
        if let Some(blocked) = blocker(tier, &facts) {
            return Err(PlacementError::NotEligible {
                tier: decision.tier.clone(),
                blocked: blocked.rule,
            });
        }
        // The recommendation, for the report's provenance.
        let advice = advise(tiers, facts).ok_or(PlacementError::UnknownTier {
            tier: decision.tier.clone(),
        })?;
        Ok((advice.recommended_tier, advice.reasons))
    }

    /// Executes ONE placement under an EXPLICIT decision: copies the digest
    /// to the destination the deployment configured (verified by re-hashing),
    /// and -- only then -- switches the reads through the location journal.
    /// The origin copy is NEVER retired and NEVER deleted by a placement:
    /// retirement stays the operator's separate relocation call, holds gate
    /// it there, and this type holds no delete capability at all. No
    /// schedule calls this; nothing in the platform places by recommendation.
    pub async fn place(
        &self,
        decision: &PlacementDecision,
        facts: Facts,
        account: &str,
    ) -> Result<PlacementReport, PlacementError> {
        let (recommended_tier, reasons) = self.plan(decision, facts)?;
        let migrator_place = self
            .migrator
            .reserve(account)
            .map_err(|_| PlacementError::Busy)?;
        // The copy: the migration machinery's own verdict, digest by digest.
        let report = self
            .migrator
            .migrate(&migrator_place, std::slice::from_ref(&decision.digest))
            .await
            .map_err(|_| PlacementError::Busy)?;
        let moved = &report.entries[0].moved;
        if !moved.is_verified() {
            return Err(PlacementError::TransferFailed(moved.clone()));
        }
        let bytes_copied = report.bytes_copied;
        drop(migrator_place);
        // The switch: the journal is the only switch, and the relocator
        // refuses it unless the destination verifies NOW.
        let relocator_place = self
            .relocator
            .reserve(account)
            .map_err(|_| PlacementError::Busy)?;
        let relocation = self
            .relocator
            .relocate(
                &relocator_place,
                RelocateOperation::Switch,
                std::slice::from_ref(&decision.digest),
            )
            .await
            .map_err(|_| PlacementError::Busy)?;
        let switched = relocation.entries[0].result.is_done();
        if !switched {
            return Err(PlacementError::SwitchFailed(
                relocation.entries[0].result.clone(),
            ));
        }
        Ok(PlacementReport {
            digest: decision.digest.to_string(),
            tier: decision.tier.clone(),
            decided_by: decision.decided_by.clone(),
            matches_recommendation: recommended_tier == decision.tier,
            recommended_tier,
            bytes_copied,
            copy: moved.clone(),
            switched,
            origin_retained: true,
            reasons,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400;

    fn guarded_config() -> TieringConfig {
        let mut config = config(ladder());
        config.usage_guard = Some(UsageGuard {
            recent_access_secs: 60,
            frequency_window_secs: 3600,
            min_observed_starts: 3,
        });
        config
    }

    #[test]
    fn usage_guard_absent_preserves_the_full_legacy_answer() {
        let config = config(ladder());
        let facts = facts(1 << 30, Some(200 * DAY), 1);
        let answer = guarded_advice(&config, facts, &[], None).unwrap();
        assert_eq!(
            answer,
            serde_json::to_value(advise(&config.tiers, facts).unwrap()).unwrap()
        );
        assert!(answer.get("usage_guard").is_none());
    }

    #[test]
    fn usage_guard_recent_access_changes_cold_advice_and_estimated_cost() {
        let config = guarded_config();
        let now = 7200;
        let windows = [UsageWindow {
            window_start: now,
            last_access: Some(now - 30),
            ..Default::default()
        }];
        let answer = guarded_advice(
            &config,
            facts(1 << 30, Some(200 * DAY), 1),
            &windows,
            Some(now),
        )
        .unwrap();
        assert_eq!(answer["base_recommended_tier"], "cold");
        assert_eq!(answer["recommended_tier"], "hot");
        assert_eq!(answer["usage_guard"]["state"], "deferred");
        assert_eq!(
            answer["usage_guard"]["reason"]["fact"],
            "observed_last_access_unix_secs"
        );
        assert_eq!(answer["monthly_cost_micro"], 23_000_000);
        assert_eq!(answer["base_monthly_cost_micro"], 4_000_000);
    }

    #[test]
    fn usage_guard_rejects_future_access_inside_the_current_hour() {
        let mut cfg = guarded_config();
        cfg.usage_guard.as_mut().unwrap().min_observed_starts = 1;
        let window = UsageWindow {
            window_start: 7200,
            last_access: Some(7300),
            started: 1,
            ..Default::default()
        };
        let result = guarded_advice(
            &cfg,
            facts(1 << 30, Some(200 * DAY), 1),
            &[window],
            Some(7250),
        )
        .unwrap();
        assert_eq!(result["usage_guard"]["state"], "unknown");
        assert!(result["recommended_tier"].is_null());
    }

    #[test]
    fn usage_guard_clock_boundaries_filter_only_unusable_windows() {
        let mut cfg = guarded_config();
        let guard = cfg.usage_guard.as_mut().unwrap();
        guard.recent_access_secs = 1;
        guard.min_observed_starts = 1;
        let facts = facts(1 << 30, Some(200 * DAY), 1);
        for (now, start, last, expected, fact) in [
            (7250, 7200, Some(7251), "unknown", None),
            (7250, 10800, Some(7250), "unknown", None),
            (7250, 10800, Some(10800), "unknown", None),
            (7250, 7200, None, "unknown", None),
            (
                7250,
                7200,
                Some(7250),
                "deferred",
                Some("observed_last_access_unix_secs"),
            ),
            (
                7200,
                7200,
                Some(7200),
                "deferred",
                Some("observed_last_access_unix_secs"),
            ),
            (
                7250,
                7200,
                Some(7200),
                "deferred",
                Some("observed_stream_starts"),
            ),
            (
                10800,
                7200,
                Some(7200),
                "deferred",
                Some("observed_stream_starts"),
            ),
            (10801, 7200, Some(7200), "unknown", None),
        ] {
            let window = UsageWindow {
                window_start: start,
                last_access: last,
                started: 1,
                ..Default::default()
            };
            let result = guarded_advice(&cfg, facts, &[window], Some(now)).unwrap();
            assert_eq!(
                result["usage_guard"]["state"], expected,
                "now={now} start={start} last={last:?}"
            );
            if let Some(fact) = fact {
                assert_eq!(result["usage_guard"]["reason"]["fact"], fact);
                assert_eq!(result["recommended_tier"], "hot");
            } else {
                assert!(result["recommended_tier"].is_null());
            }
        }
        cfg.usage_guard.as_mut().unwrap().recent_access_secs = 5;
        let future = UsageWindow {
            window_start: 10800,
            last_access: Some(10900),
            started: u64::MAX,
            ..Default::default()
        };
        let valid = UsageWindow {
            window_start: 7200,
            last_access: Some(10799),
            ..Default::default()
        };
        let result = guarded_advice(&cfg, facts, &[future, valid], Some(10801)).unwrap();
        assert_eq!(result["usage_guard"]["state"], "deferred");
        assert_eq!(result["usage_guard"]["reason"]["value"], 10799);
        assert_eq!(
            result["usage_guard"]["reason"]["fact"],
            "observed_last_access_unix_secs"
        );
    }

    #[test]
    fn usage_guard_frequency_uses_only_in_window_starts_and_counts_incomplete_streams() {
        let config = guarded_config();
        let now = 10_800;
        let window = UsageWindow {
            window_start: 7200,
            started: 3,
            completed: 0,
            cancelled: 3,
            last_access: Some(7300),
            ..Default::default()
        };
        let facts = facts(1 << 30, Some(200 * DAY), 1);
        let answer = guarded_advice(&config, facts, &[window.clone()], Some(now)).unwrap();
        assert_eq!(answer["recommended_tier"], "hot");
        assert_eq!(
            answer["usage_guard"]["reason"]["fact"],
            "observed_stream_starts"
        );
        assert_eq!(answer["usage_guard"]["reason"]["value"], 3);
        let old = UsageWindow {
            window_start: 3600,
            ..window.clone()
        };
        let future = UsageWindow {
            window_start: 14_400,
            last_access: Some(14_400),
            ..window
        };
        for (windows, clock) in [
            (vec![old], Some(now)),
            (vec![future], Some(now)),
            (vec![], Some(now)),
            (vec![], None),
        ] {
            let answer = guarded_advice(&config, facts, &windows, clock).unwrap();
            assert_eq!(answer["usage_guard"]["state"], "unknown");
            assert!(answer["recommended_tier"].is_null());
            assert!(answer["monthly_cost_micro"].is_null());
            assert_eq!(answer["base_recommended_tier"], "cold");
        }
        let below = UsageWindow {
            window_start: 7200,
            started: 2,
            ..Default::default()
        };
        let answer = guarded_advice(&config, facts, &[below], Some(now)).unwrap();
        assert_eq!(answer["usage_guard"]["state"], "unknown");
    }

    #[test]
    fn usage_guard_configuration_is_explicit_and_bounded() {
        let text = r#"{"tiers":[{"name":"hot","monthly_cost_micro_per_gib":1}]}"#;
        let config: TieringConfig = serde_json::from_str(text).unwrap();
        assert!(config.usage_guard.is_none());
        let mut json: serde_json::Value = serde_json::from_str(text).unwrap();
        json["usage_guard"] = serde_json::json!({"recent_access_secs": 60});
        assert!(serde_json::from_value::<TieringConfig>(json.clone()).is_err());
        json["usage_guard"] = serde_json::json!({"recent_access_secs": 60, "frequency_window_secs": 3600, "min_observed_starts": 3});
        let valid: TieringConfig = serde_json::from_value(json.clone()).unwrap();
        assert!(valid.validate().is_ok());
        assert_eq!(
            serde_json::from_value::<TieringConfig>(serde_json::to_value(&valid).unwrap()).unwrap(),
            valid
        );
        for (field, value) in [
            ("recent_access_secs", 0),
            ("recent_access_secs", 86401),
            ("frequency_window_secs", 3599),
            ("frequency_window_secs", 86401),
            ("min_observed_starts", 0),
        ] {
            let mut bad = json.clone();
            bad["usage_guard"][field] = serde_json::json!(value);
            assert!(
                serde_json::from_value::<TieringConfig>(bad)
                    .unwrap()
                    .validate()
                    .is_err(),
                "{field}={value}"
            );
        }
    }

    #[test]
    fn usage_guard_budget_rejects_below_floor_and_accepts_exact_boundary() {
        let floor = usage_guard_min_response_bytes();
        println!("usage_guard_min_response_bytes={floor}");
        assert!(floor > 1372 && floor < 4 * 1024 * 1024);
        let mut guarded = guarded_config();
        for too_small in [1024, floor - 1] {
            guarded.max_response_bytes = too_small;
            assert!(
                guarded
                    .validate()
                    .unwrap_err()
                    .contains("usage_guard requires max_response_bytes")
            );
            assert!(TieringAdvisor::new(guarded.clone()).is_err());
        }
        guarded.max_response_bytes = floor;
        assert!(guarded.validate().is_ok());
        assert!(TieringAdvisor::new(guarded.clone()).is_ok());
        guarded.usage_guard = None;
        guarded.max_response_bytes = 1024;
        assert!(guarded.validate().is_ok());
    }

    #[test]
    fn usage_guard_budget_preserves_all_max_counters_and_bounded_names() {
        let mut cfg = guarded_config();
        cfg.max_response_bytes = usage_guard_min_response_bytes();
        cfg.cost_unit = "U".repeat(8);
        cfg.tiers = (0..8)
            .map(|i| TierConfig {
                name: format!("{}{}", "t".repeat(31), i),
                monthly_cost_micro_per_gib: 1_000_000_000_000,
                min_age_secs: 0,
                min_size_bytes: 0,
                max_references: None,
            })
            .collect();
        cfg.usage_guard.as_mut().unwrap().min_observed_starts = u64::MAX;
        let mut window = UsageWindow {
            window_start: 7200,
            started: u64::MAX,
            last_access: Some(1),
            ..Default::default()
        };
        window.authorized = u64::MAX;
        window.heads = u64::MAX;
        window.ranges = u64::MAX;
        window.cache_hits = u64::MAX;
        window.cache_misses = u64::MAX;
        window.cache_mixed = u64::MAX;
        window.cache_unknown = u64::MAX;
        window.completed = u64::MAX;
        window.failed = u64::MAX;
        window.cancelled = u64::MAX;
        window.bytes_emitted = u64::MAX;
        let digest = format!("sha512:{}", "f".repeat(128));
        for history in [vec![window; 24], vec![]] {
            let item = advice_entry(
                &cfg,
                facts(1 << 30, Some(u64::MAX), u32::MAX),
                &history,
                Some(7200),
                &digest,
            )
            .unwrap();
            let response = advice_envelope(
                &"r".repeat(128),
                &cfg,
                vec![item],
                100_000,
                Some(&digest),
                Some("digests"),
            );
            let bytes = serde_json::to_vec(&response).unwrap();
            println!(
                "guard_bound_state={} bytes={} floor={}",
                response["entries"][0]["usage_guard"]["state"],
                bytes.len(),
                cfg.max_response_bytes
            );
            assert!(bytes.len() <= cfg.max_response_bytes);
            if !history.is_empty() {
                let total = &response["entries"][0]["observed_usage"]["totals"];
                assert_eq!(total.as_object().unwrap().len(), 14);
                for field in [
                    "authorized",
                    "heads",
                    "ranges",
                    "started",
                    "completed",
                    "failed",
                    "cancelled",
                    "bytes_emitted",
                    "cache_hits",
                    "cache_misses",
                    "cache_mixed",
                    "cache_unknown",
                ] {
                    assert_eq!(total[field], u64::MAX, "required metric {field}");
                }
                assert_eq!(
                    response["entries"][0]["usage_guard"]["reason"]["value"],
                    u64::MAX
                );
            }
        }
    }

    #[test]
    fn observed_usage_is_partitioned_and_the_advisor_cites_only_measured_facts() {
        let usage = UsageObservations::default();
        usage.update("a", "repo", "one", |entry| entry.started += 1);
        usage.mark_access("a", "repo", "one");
        usage.update("b", "repo", "one", |entry| entry.started += 3);
        usage.update("a", "repo", "two", |entry| entry.started += 5);
        usage.update("a", "other-repo", "one", |entry| entry.started += 7);
        assert_eq!(usage.snapshot("a", "other-repo", "one")[0].started, 7);
        let windows = usage.snapshot("a", "repo", "one");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].started, 1);
        assert!(usage.snapshot("c", "repo", "one").is_empty());
        let advice = advise_observed(&ladder(), facts(100, Some(DAY), 1), &windows).unwrap();
        assert!(
            advice
                .read_facts
                .iter()
                .any(|c| c.fact == "observed_stream_starts" && c.value == Some(1))
        );
        assert!(
            advice
                .read_facts
                .iter()
                .any(|c| c.fact == "observed_last_access_unix_secs" && c.value.is_some())
        );
        assert!(advice.missing_facts.contains(&"access_frequency"));
        assert!(
            advise_observed(&ladder(), facts(100, Some(DAY), 1), &[])
                .unwrap()
                .read_facts
                .is_empty()
        );
    }

    #[test]
    fn old_usage_is_not_returned_even_when_no_new_update_runs() {
        let usage = UsageObservations::default();
        usage.state.lock().unwrap().windows.insert(
            ("a".into(), "repo".into(), "d".into(), 0),
            UsageWindow::default(),
        );
        assert!(usage.snapshot("a", "repo", "d").is_empty());
    }

    #[test]
    fn usage_capacity_drops_new_keys_but_preserves_existing_keys() {
        let usage = UsageObservations::default();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let window = now / USAGE_WINDOW_SECS * USAGE_WINDOW_SECS;
        {
            let mut state = usage.state.lock().unwrap();
            for i in 0..USAGE_MAX_WINDOWS {
                state.windows.insert(
                    ("a".into(), "repo".into(), i.to_string(), window),
                    UsageWindow::default(),
                );
            }
        }
        usage.update("a", "repo", "new", |entry| entry.started += 1);
        usage.update("a", "repo", "0", |entry| entry.started += 1);
        let state = usage.state.lock().unwrap();
        assert_eq!(state.windows.len(), USAGE_MAX_WINDOWS);
        assert!(
            !state
                .windows
                .contains_key(&("a".into(), "repo".into(), "new".into(), window))
        );
        assert_eq!(
            state
                .windows
                .get(&("a".into(), "repo".into(), "0".into(), window))
                .unwrap()
                .started,
            1
        );
    }

    fn tier(name: &str, cost: u64, age: u64, size: u64, refs: Option<u32>) -> TierConfig {
        TierConfig {
            name: name.to_string(),
            monthly_cost_micro_per_gib: cost,
            min_age_secs: age,
            min_size_bytes: size,
            max_references: refs,
        }
    }

    fn ladder() -> Vec<TierConfig> {
        vec![
            tier("hot", 23_000_000, 0, 0, None),
            tier("warm", 12_500_000, 30 * DAY, 1024, None),
            tier("cold", 4_000_000, 180 * DAY, 1024, Some(1)),
        ]
    }

    fn config(tiers: Vec<TierConfig>) -> TieringConfig {
        TieringConfig {
            cost_unit: default_cost_unit(),
            tiers,
            max_digests: 200,
            max_rows: 10_000,
            max_response_bytes: 256 * 1024,
            timeout_secs: 20,
            max_concurrent: 4,
            placement_enabled: false,
            usage_guard: None,
        }
    }

    fn facts(size: u64, age: Option<u64>, refs: u32) -> Facts {
        Facts {
            size_bytes: size,
            age_secs: age,
            references: refs,
        }
    }

    /// The measured reads of an S3 backend (HSP-415's counters), the way the
    /// deployment's wiring would hand them over.
    fn measured() -> MeasuredReads {
        MeasuredReads {
            gets: 41,
            heads: 9,
            range_gets: 7,
            bytes_served: 1 << 20,
            source: "hodei-hub-s3::ReadRouteCounters, HSP-415, since boot".to_string(),
        }
    }

    #[test]
    fn a_young_blob_stays_hot_and_cites_the_cost() {
        let advice = advise(&ladder(), facts(1 << 20, Some(DAY), 1)).unwrap();
        assert_eq!(advice.recommended_tier, "hot");
        assert_eq!(
            advice.colder_tier_blocked_by.unwrap().fact,
            "age_secs",
            "the warm tier is refused because of the age"
        );
        assert!(advice.reasons.iter().any(|c| c.fact == "cost"));
    }

    #[test]
    fn an_old_unshared_blob_goes_to_the_coldest_tier_citing_its_facts() {
        let advice = advise(&ladder(), facts(1 << 30, Some(200 * DAY), 1)).unwrap();
        assert_eq!(advice.recommended_tier, "cold");
        let facts_cited: Vec<_> = advice.reasons.iter().map(|c| c.fact).collect();
        assert_eq!(
            facts_cited,
            ["age_secs", "size_bytes", "references", "cost"]
        );
        assert_eq!(advice.monthly_cost_micro, 4_000_000);
        assert_eq!(advice.hottest_monthly_cost_micro, 23_000_000);
    }

    #[test]
    fn a_shared_old_blob_stops_at_the_tier_that_tolerates_sharing() {
        let advice = advise(&ladder(), facts(1 << 20, Some(200 * DAY), 3)).unwrap();
        assert_eq!(advice.recommended_tier, "warm");
        let blocked = advice.colder_tier_blocked_by.unwrap();
        assert_eq!((blocked.fact, blocked.value), ("references", Some(3)));
    }

    #[test]
    fn a_tiny_blob_is_not_worth_moving() {
        let advice = advise(&ladder(), facts(10, Some(400 * DAY), 1)).unwrap();
        assert_eq!(advice.recommended_tier, "hot");
        assert_eq!(advice.colder_tier_blocked_by.unwrap().fact, "size_bytes");
    }

    #[test]
    fn an_unknown_age_is_never_taken_for_old_and_is_declared_missing() {
        let advice = advise(&ladder(), facts(1 << 30, None, 1)).unwrap();
        assert_eq!(advice.recommended_tier, "hot");
        assert!(advice.missing_facts.contains(&"age_secs"));
    }

    #[test]
    fn the_access_facts_are_always_declared_missing() {
        let advice = advise(&ladder(), facts(1 << 30, Some(DAY), 1)).unwrap();
        assert!(advice.missing_facts.contains(&"access_frequency"));
        assert!(advice.missing_facts.contains(&"last_access"));
    }

    #[test]
    fn the_cost_is_rounded_up_and_does_not_overflow() {
        assert_eq!(monthly_cost(1, 1), 1);
        assert_eq!(monthly_cost(0, 1_000_000_000_000), 0);
        assert!(monthly_cost(u64::MAX, 1_000_000_000_000) > 0);
    }

    #[test]
    fn an_empty_ladder_gives_no_advice() {
        assert!(advise(&[], facts(1, Some(1), 1)).is_none());
    }

    #[test]
    fn the_validation_refuses_what_would_make_a_wrong_ladder() {
        let refused = |tiers: Vec<TierConfig>, needle: &str| {
            let error = config(tiers).validate().unwrap_err();
            assert!(error.contains(needle), "{error}");
        };
        refused(vec![], "between 1 and 8");
        refused(vec![tier("Hot", 1, 0, 0, None)], "must match");
        refused(
            vec![tier("a", 1, 0, 0, None), tier("a", 1, 1, 0, None)],
            "declared twice",
        );
        refused(vec![tier("a", 1, 5, 0, None)], "baseline");
        refused(
            vec![tier("a", 1, 0, 0, None), tier("b", 2, 1, 0, None)],
            "costs more",
        );
        refused(
            vec![
                tier("a", 9, 0, 0, None),
                tier("b", 5, 10, 0, None),
                tier("c", 4, 5, 0, None),
            ],
            "must not decrease",
        );
        refused(vec![tier("a", 2_000_000_000_000, 0, 0, None)], "above");
        let mut c = config(ladder());
        c.max_digests = 0;
        assert!(c.validate().unwrap_err().contains("max_digests"));
        c = config(ladder());
        c.timeout_secs = 121;
        assert!(c.validate().unwrap_err().contains("timeout_secs"));
        c = config(ladder());
        c.max_response_bytes = 10;
        assert!(c.validate().unwrap_err().contains("max_response_bytes"));
        assert!(config(ladder()).validate().is_ok());
    }

    #[test]
    fn an_unknown_field_is_refused_when_the_section_is_read() {
        let text = r#"{"tiers":[{"name":"hot","monthly_cost_micro_per_gib":1}],"surprise":1}"#;
        assert!(serde_json::from_str::<TieringConfig>(text).is_err());
        let text = r#"{"tiers":[{"name":"hot","monthly_cost_micro_per_gib":1,"typo":1}]}"#;
        assert!(serde_json::from_str::<TieringConfig>(text).is_err());
    }

    /// A deterministic sweep of the fact space (no external generator): sizes,
    /// ages (known and unknown) and reference counts around every threshold.
    fn space() -> Vec<Facts> {
        let sizes = [0, 1, 1023, 1024, 1025, 1 << 20, 1 << 30, 1 << 40, u64::MAX];
        let ages = [
            None,
            Some(0),
            Some(30 * DAY - 1),
            Some(30 * DAY),
            Some(180 * DAY - 1),
            Some(180 * DAY),
            Some(u64::MAX),
        ];
        let refs = [0, 1, 2, 5, u32::MAX];
        let mut all = Vec::new();
        for size in sizes {
            for age in ages {
                for references in refs {
                    all.push(facts(size, age, references));
                }
            }
        }
        all
    }

    fn rank(tiers: &[TierConfig], f: Facts) -> usize {
        let advice = advise(tiers, f).unwrap();
        tiers
            .iter()
            .position(|t| t.name == advice.recommended_tier)
            .unwrap()
    }

    #[test]
    fn property_the_advice_is_the_coldest_eligible_tier() {
        let tiers = ladder();
        for f in space() {
            let index = rank(&tiers, f);
            assert!(blocker(&tiers[index], &f).is_none(), "{f:?}");
            for colder in &tiers[index + 1..] {
                assert!(blocker(colder, &f).is_some(), "{f:?}");
            }
        }
    }

    #[test]
    fn property_ageing_never_warms_a_blob() {
        let tiers = ladder();
        for f in space() {
            let Some(age) = f.age_secs else { continue };
            let older = Facts {
                age_secs: Some(age.saturating_add(DAY)),
                ..f
            };
            assert!(rank(&tiers, older) >= rank(&tiers, f), "{f:?}");
        }
    }

    #[test]
    fn property_the_recommendation_never_costs_more_than_the_hottest() {
        for f in space() {
            let advice = advise(&ladder(), f).unwrap();
            assert!(advice.monthly_cost_micro <= advice.hottest_monthly_cost_micro);
        }
    }

    #[test]
    fn property_a_validated_ladder_always_advises_and_declares_the_missing() {
        assert!(config(ladder()).validate().is_ok());
        for f in space() {
            let advice = advise(&ladder(), f).unwrap();
            assert!(advice.missing_facts.contains(&"access_frequency"));
            assert_eq!(
                advice.missing_facts.contains(&"age_secs"),
                f.age_secs.is_none()
            );
        }
    }

    // ------------------------------------------------------------------
    // HSP-418: the measured reads are cited with their provenance; the
    // absence of counters is declared; the shape of `advise` never changed.
    // ------------------------------------------------------------------

    #[test]
    fn the_measured_reads_are_cited_at_store_level_with_their_provenance() {
        let advice =
            advise_measured(&ladder(), facts(1 << 20, Some(DAY), 1), Some(&measured())).unwrap();
        let cited: Vec<_> = advice
            .read_facts
            .iter()
            .map(|c| (c.fact, c.value))
            .collect();
        assert_eq!(
            cited,
            [
                ("read_gets", Some(41)),
                ("read_heads", Some(9)),
                ("read_range_gets", Some(7)),
                ("read_bytes_served", Some(1 << 20)),
            ],
            "every counter the backend measured, exactly as it measured it"
        );
        assert!(
            advice
                .read_facts
                .iter()
                .all(|c| c.rule.contains("hodei-hub-s3::ReadRouteCounters, HSP-415")),
            "every measured citation names its provenance: {:?}",
            advice.read_facts
        );
        // A store-wide counter is NOT a digest's recency: the per-digest
        // unknowns stay declared, never dressed up as known.
        assert!(advice.missing_facts.contains(&"access_frequency"));
        assert!(advice.missing_facts.contains(&"last_access"));
        // The decision itself is untouched by the measurements.
        assert_eq!(advice.recommended_tier, "hot");
    }

    #[test]
    fn a_backend_without_counters_declares_it_instead_of_inventing() {
        let advice = advise_measured(&ladder(), facts(1 << 30, Some(200 * DAY), 1), None).unwrap();
        assert_eq!(advice.read_facts.len(), 1);
        let declared = &advice.read_facts[0];
        assert_eq!(declared.fact, "read_route_counters");
        assert_eq!(
            declared.value, None,
            "nothing is invented for what nobody measured"
        );
        assert!(
            declared.rule.contains("never inferred"),
            "{}",
            declared.rule
        );
        assert_eq!(advice.recommended_tier, "cold", "the decision is the same");
    }

    #[test]
    fn the_read_only_advice_keeps_its_shape() {
        // The keys the HSP-326 answer already had never change: `advise`
        // carries no read facts at all, and its JSON shows none.
        let advice = advise(&ladder(), facts(1 << 20, Some(DAY), 1)).unwrap();
        assert!(advice.read_facts.is_empty());
        let json = serde_json::to_value(&advice).unwrap();
        assert!(
            json.get("read_facts").is_none(),
            "no new key in the old answer"
        );
        for key in [
            "recommended_tier",
            "facts",
            "reasons",
            "monthly_cost_micro",
            "hottest_monthly_cost_micro",
            "missing_facts",
            "colder_tier_blocked_by",
        ] {
            assert!(json.get(key).is_some(), "the key '{key}' must stay");
        }
        // And the applicable answer only ADDS a key.
        let json_measured = serde_json::to_value(
            advise_measured(&ladder(), facts(1 << 20, Some(DAY), 1), Some(&measured())).unwrap(),
        )
        .unwrap();
        assert!(json_measured.get("read_facts").is_some());
    }

    #[test]
    fn a_decision_without_a_decider_is_not_a_decision() {
        let digest = ContentDigest::of_bytes(b"a placement needs a name behind it");
        assert!(PlacementDecision::explicit(digest.clone(), "cold", "  ").is_none());
        assert!(PlacementDecision::explicit(digest, "cold", "operator/alice").is_some());
    }
}
