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
//! The advisor cites retained process-local observations separately. They do not
//! change tier eligibility and never imply coverage of other routes or replicas.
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

use crate::recovery::{Migrator, RelocateOperation, Relocator};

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
    /// The copy to the tier's destination did not verify.
    #[error("the copy did not verify: {0}")]
    TransferFailed(String),
    /// The switch of reads did not verify through the journal.
    #[error("the switch did not verify: {0}")]
    SwitchFailed(String),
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
    /// Whether the reads now go to the destination (through the journal).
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
            return Err(PlacementError::TransferFailed(format!("{moved:?}")));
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
            return Err(PlacementError::SwitchFailed(format!(
                "{:?}",
                relocation.entries[0].result
            )));
        }
        Ok(PlacementReport {
            digest: decision.digest.to_string(),
            tier: decision.tier.clone(),
            decided_by: decision.decided_by.clone(),
            matches_recommendation: recommended_tier == decision.tier,
            recommended_tier,
            bytes_copied,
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
