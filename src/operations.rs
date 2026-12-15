//! The persisted registry of the operations the administrative surface
//! starts.
//!
//! An operation is work the caller asks for over HTTP and the service
//! answers for across calls: the selective reevaluation of a repository's
//! trust, the placement of digests in a tier, the plan that names those
//! placements. The registry gives every operation ONE durable identity and
//! a state machine whose every state is a real path, so a caller that loses
//! the connection asks [`GET /api/v1/operations/{id}`] later and reads
//! what became of its work.
//!
//! The identity is PERSISTED IDEMPOTENCE: it is derived from the verified
//! account, the verified principal, the kind of operation and the exact
//! body, so repeating the same body returns the SAME operation, never a
//! second one. The rows live in a [`OperationLedger`]; the memory table
//! serves the tests and the deployments that do not outlive their own
//! process, and the graph-backed ledger keeps the rows across a restart.
//!
//! # Recovery
//!
//! A restart never makes an operation in course disappear. The resume pass
//! runs before the surface answers: every row that is not terminal is
//! either retaken (the work is idempotent, so running it again converges)
//! or, when it cannot be retaken, presented as `interrupted` -- declared,
//! never deleted, never read as a success.
//!
//! # Retention
//!
//! Terminal rows are readable for [`TERMINAL_RETENTION_SECS`] after their
//! last change and the prune pass removes them in bounded batches. The
//! declaration travels with every answer, so a caller knows how long the
//! window is.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hodei_evidence::ContentDigest;
use serde::Deserialize;
use serde_json::Value;

/// The work one operation runs: it receives the row as it was taken and
/// answers with the result the row closes with, or with the failure the
/// row declares.
pub type OperationWork =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, OperationFailure>> + Send>>;

/// How long a terminal operation (completed or failed) stays readable
/// after its last change. The declaration is part of the contract: an
/// answer older than this is the same absence as a never-existing one.
pub const TERMINAL_RETENTION_SECS: u64 = 48 * 3600;

/// How long one worker may hold an operation before another resume may
/// retake it.
pub const LEASE_SECS: u64 = 300;

/// How many rows one resume or prune pass touches at most.
pub const PASS_LIMIT: usize = 16;

/// The reason a declared row carries when no worker for its kind exists
/// in this deployment.
const NO_WORKER_FOR_KIND: &str = "no worker for this kind of operation exists in this deployment";

/// What the operation is. The kind names the work and nothing else: it is
/// not an authorization decision and it carries no credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum OperationKind {
    /// The operator fixed which digest goes to which tier.
    TieringPlan,
    /// A confirmed plan was executed: copy, verify, switch.
    Placement,
    /// The selective reevaluation of a repository's trust.
    Reevaluation,
}

impl OperationKind {
    /// The name the wire and the ledger say.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::TieringPlan => "tiering_plan",
            Self::Placement => "placement",
            Self::Reevaluation => "reevaluation",
        }
    }

    /// The kind a wire name says, or nothing for a name nobody declared.
    pub fn of_wire(text: &str) -> Option<Self> {
        match text {
            "tiering_plan" => Some(Self::TieringPlan),
            "placement" => Some(Self::Placement),
            "reevaluation" => Some(Self::Reevaluation),
            _ => None,
        }
    }
}

/// Where the operation is. Every state is a path the work actually
/// walks; there is no state that only exists on paper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationState {
    /// Said and durable, not yet taken by a worker.
    Accepted,
    /// A worker holds it under a live lease.
    Running,
    /// The work finished and the result is in the row.
    Completed,
    /// The work failed with a reason; whether trying again can work is
    /// declared beside it.
    Failed,
    /// The process died mid-run and the row says so: the partial result
    /// is kept and the work may be retaken. It is never read as a
    /// success or as a failure.
    Interrupted,
}

impl OperationState {
    /// The name the wire and the ledger say.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }
}

/// Whether the ledger already held the identity the put carried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutOutcome {
    /// The row is new.
    Created,
    /// The row was already there and is returned as it stands: the same
    /// body is the same operation, never a second one.
    Existing(Box<OperationRecord>),
}

/// Why the work of an operation did not finish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationFailure {
    /// The reason, redacted of anything that names another account.
    pub reason: String,
    /// Whether running the work again can work (`None` when nobody
    /// could tell).
    pub retryable: Option<bool>,
}

/// One operation as the ledger keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationRecord {
    /// The durable identity: derived, stable, the idempotence key.
    pub identity: String,
    /// The account the operation belongs to.
    pub account: String,
    /// The principal that started it.
    pub principal: String,
    /// What the operation is.
    pub kind: OperationKind,
    /// The digest of the exact body that started it.
    pub body_digest: String,
    /// Where the operation is.
    pub state: OperationState,
    /// What the work carries. Data, never secrets.
    pub payload: Value,
    /// What the work produced, when it produced something.
    pub result: Option<Value>,
    /// Why the work failed, when it failed.
    pub failure: Option<OperationFailure>,
    /// Who holds the lease, when a lease is live.
    pub lease_owner: Option<String>,
    /// When the lease dies, when a lease is live.
    pub lease_until: Option<DateTime<Utc>>,
    /// When the operation was said.
    pub created_at: DateTime<Utc>,
    /// When the row last changed.
    pub updated_at: DateTime<Utc>,
}

impl OperationRecord {
    /// Whether the row is a terminal one (the prune reads only these).
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.state,
            OperationState::Completed | OperationState::Failed
        )
    }
}

/// Why the ledger could not answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LedgerFailure {
    /// The ledger is not reachable: the answer nobody could give.
    #[error("the operation ledger is unavailable: {0}")]
    Unavailable(String),
    /// The row is not what the transition expected: corruption, not a
    /// refusal.
    #[error("the operation row is inconsistent: {0}")]
    Inconsistent(String),
}

/// The persisted side of the registry: rows keyed by identity, the
/// transitions the states allow, and the recovery and retention passes.
///
/// Every transition is guarded: a write that does not match the state it
/// saw changes nothing. The underlying store makes the identity unique
/// (an `@upsert` key or the map key), so the same identity is one row.
#[async_trait]
pub trait OperationLedger: Send + Sync {
    /// Says an operation, born accepted. Saying the same identity again
    /// is the same as saying it once: the row that is already there
    /// stays and is returned.
    async fn put(&self, record: &OperationRecord) -> Result<PutOutcome, LedgerFailure>;

    /// Reads one row by identity, whatever account it belongs to; the
    /// account filter is the caller's business.
    async fn read(&self, identity: &str) -> Result<Option<OperationRecord>, LedgerFailure>;

    /// Takes a row to `running` under a lease. Only `accepted` rows, or
    /// `interrupted` and `running` rows whose lease died, can be taken:
    /// a live lease belongs to its owner.
    async fn take(
        &self,
        identity: &str,
        owner: &str,
        lease_until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Option<OperationRecord>, LedgerFailure>;

    /// Closes a taken row: `completed` with its result, or `failed` with
    /// its reason. Only a row whose lease the caller still holds
    /// changes.
    async fn finish(
        &self,
        identity: &str,
        owner: &str,
        state: OperationState,
        result: Option<Value>,
        failure: Option<OperationFailure>,
        now: DateTime<Utc>,
    ) -> Result<Option<OperationRecord>, LedgerFailure>;

    /// Declares a non-terminal row whose work nobody in this deployment
    /// can retake as `interrupted`, with the reason it stands. Only a
    /// row that is not terminal and holds no live lease changes; a row
    /// already `interrupted` stays as it is. The declaration carries no
    /// retryable answer and is never read as a success or a failure: a
    /// deployment that names a worker for the kind retakes the row.
    async fn declare_interrupted(
        &self,
        identity: &str,
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<OperationRecord>, LedgerFailure>;

    /// The rows a restart has to recover: `accepted` rows, and rows
    /// `running` or `interrupted` whose lease has died. The ones with a
    /// live lease are NOT here: they belong to their owner.
    async fn resume_set(&self, now: DateTime<Utc>) -> Result<Vec<OperationRecord>, LedgerFailure>;

    /// The account's rows of one kind, newest first, in a bounded
    /// batch. The answer does NOT claim completeness: whether the bound
    /// may have hidden older rows is the caller's to say, from whether
    /// the batch came back full.
    async fn list_by_kind(
        &self,
        account: &str,
        kind: OperationKind,
        limit: usize,
    ) -> Result<Vec<OperationRecord>, LedgerFailure>;

    /// Removes terminal rows past their retention, in a bounded batch,
    /// and answers with how many went.
    async fn prune(
        &self,
        now: DateTime<Utc>,
        retention_secs: u64,
        limit: usize,
    ) -> Result<usize, LedgerFailure>;
}

/// The views the served contract answers with: one operation, its state
/// and the result its work produced. Every shape is typed with derive;
/// there is no free JSON on this surface.
///
/// The states say only paths the work actually walks: `accepted` before
/// a worker takes it, `running` under a live lease, `completed` and
/// `failed` terminal, and `interrupted` for a row a restart left behind
/// -- declared, never deleted, never read as a success.

/// One operation as the caller reads it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct OperationView {
    /// The durable identity: the same body is this same id.
    pub id: String,
    /// What the operation is: `tiering_plan`, `placement` or
    /// `reevaluation`.
    pub kind: String,
    /// Where the operation stands: `accepted`, `running`, `completed`,
    /// `failed` or `interrupted`.
    pub state: String,
    /// Whether trying again can work (`null` when nobody could tell;
    /// only a failed operation carries it).
    pub retryable: Option<bool>,
    /// What the work produced, when it produced something.
    pub result: Option<OperationResultView>,
    /// Why the work failed, when it failed.
    pub failure: Option<String>,
    /// How long the terminal answer stays readable, in seconds: the
    /// declared retention of this surface.
    pub retention_secs: u64,
    /// When the operation was said.
    pub created_at: String,
    /// When the row last changed.
    pub updated_at: String,
}

impl OperationView {
    /// The view of one row: the state, the failure and the result the
    /// ledger keeps, said the way the wire says them.
    pub fn of(record: &OperationRecord) -> Self {
        Self {
            id: record.identity.clone(),
            kind: record.kind.as_str().to_string(),
            state: record.state.as_str().to_string(),
            retryable: record
                .failure
                .as_ref()
                .and_then(|failure| failure.retryable),
            result: record
                .result
                .as_ref()
                .and_then(|result| serde_json::from_value(result.clone()).ok()),
            failure: record
                .failure
                .as_ref()
                .map(|failure| failure.reason.clone()),
            retention_secs: TERMINAL_RETENTION_SECS,
            created_at: rfc3339_of(record.created_at),
            updated_at: rfc3339_of(record.updated_at),
        }
    }
}

/// What the work of an operation produced: one shape per kind, typed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
#[serde(untagged)]
pub enum OperationResultView {
    /// The plan the operator fixed: the entries the executor judged.
    Plan(PlanResultView),
    /// The placement the plan drove: the phases of every digest.
    Placement(PlacementResultView),
    /// The reevaluation: the explained selection and what the pass did.
    Reevaluation(ReevaluationResultView),
}

/// The result of a fixed plan: what the executor judged, digest by
/// digest.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct PlanResultView {
    /// The repository the plan is about.
    pub repository: String,
    /// The version the placement confirms: derived from the exact body,
    /// stable, and the same for the same plan.
    pub version: u64,
    /// Who decided: the operator or the ticket that speaks for one.
    pub decided_by: String,
    /// One entry per decision, in the order the plan named.
    pub entries: Vec<PlanEntryView>,
}

/// One judged decision of a plan.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct PlanEntryView {
    /// The content, `sha256:<hex>`.
    pub digest: String,
    /// The tier the decision named.
    pub tier: String,
    /// `eligible`, `not_eligible` or `unknown`: an unknown fact is
    /// neither a refusal nor an acceptance.
    pub decision: String,
    /// The coldest eligible tier the advisor would have recommended,
    /// when it could be computed.
    pub recommended_tier: Option<String>,
    /// Whether the decision chose the recommended tier (`null` when the
    /// recommendation could not be computed).
    pub matches_recommendation: Option<bool>,
    /// The first condition that refused the digest, when it was
    /// refused.
    pub blocked_by: Option<String>,
    /// The facts nobody could read for this digest: `age_secs`,
    /// `references`. A tier that requires a fact nobody could read is
    /// answered `unknown`, never `not_eligible`.
    pub unknown_facts: Vec<String>,
}

/// The result of a placement: the phases of every digest it drove.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct PlacementResultView {
    /// The repository the placement is about.
    pub repository: String,
    /// The plan that was confirmed.
    pub plan: String,
    /// The version of the plan that was confirmed.
    pub plan_version: u64,
    /// One entry per digest of the plan, in the plan's order.
    pub entries: Vec<PlacementEntryView>,
    /// The bytes the placement copied and verified.
    pub bytes_copied: u64,
    /// Always `true`: a placement copies, verifies and switches -- it
    /// never retires the origin copy and never deletes. The retirement
    /// is the operator's separate, hold-gated relocation call.
    pub origin_retained: bool,
}

/// One digest of a placement, with its phases named apart.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct PlacementEntryView {
    /// The content, `sha256:<hex>`.
    pub digest: String,
    /// The tier the plan names for it.
    pub tier: String,
    /// `placed`, `partially_placed`, `held`, `failed`, `deferred` or
    /// `unknown`.
    pub outcome: String,
    /// The copy phase: `copied`, `already_in_destination`,
    /// `not_attempted`, `failed`, `deferred` or `unknown`.
    pub copy: String,
    /// The verification phase: `verified`, `not_attempted`, `failed`,
    /// `deferred` or `unknown`.
    pub verify: String,
    /// The switch phase: `switched`, `already_switched`,
    /// `not_attempted`, `held`, `failed`, `deferred` or `unknown`.
    pub switch: String,
    /// The hold that reached the digest, when the caller's account owns
    /// it; a hold of another account, or a digest hold (which names no
    /// account), is reported without its identifier.
    pub hold: Option<String>,
}

/// The result of a selective reevaluation: the explained selection of
/// the repository this operation named, and the counters of the pass the
/// reactive cycle ran. The two are DIFFERENT planes and their numbers do
/// not add up to one another: the selection is of the repository's own
/// grants, while the pass is the deployment's own sweep and may name
/// concessions outside the repository.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct ReevaluationResultView {
    /// The repository the reevaluation is about.
    pub repository: String,
    /// Why these subjects and no others: the criterion the selection
    /// applied to this repository's grants, said so a reader can check
    /// it, and what the pass that rides the cycle is.
    pub criterion: String,
    /// The subjects of THIS repository the selection named, each with
    /// the reason that named it.
    pub affected: Vec<AffectedSubjectView>,
    /// How many subjects of THIS repository the selection left, because
    /// they declare the active version and their validity holds: the
    /// analysis they cost is reused.
    pub reused: usize,
    /// The counters of the deployment's own sweep, NOT scoped to this
    /// repository: the pass rides the reactive cycle and may reevaluate
    /// concessions of any account. These numbers are the pass's own
    /// accounting; they neither add to nor subtract from `affected` and
    /// `reused`.
    pub effect: ReevaluationEffectView,
}

/// One subject the selection named, with the reason.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct AffectedSubjectView {
    /// The subject, as an HRN.
    pub subject: String,
    /// What moved under it: `policy_version` when the version it
    /// declared is no longer the active one, `validity` when the
    /// validity it carried lapsed.
    pub what: String,
    /// The version the subject declared, when the reason is a version.
    pub declared: Option<String>,
    /// The version the deployment runs now, when the reason is a
    /// version.
    pub active: Option<String>,
    /// When the validity it carried ended, when the reason is a lapse.
    pub lapsed_at: Option<String>,
}

/// What the reactive pass did with the intents it planned.
#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema, Default,
)]
pub struct ReevaluationEffectView {
    /// Lapsed concessions the pass reevaluated, of the WHOLE deployment
    /// the sweep walked -- not only this repository's.
    pub expired_reevaluated: usize,
    /// Concessions of the whole sweep whose declared version is no
    /// longer the active one of their account.
    pub superseded_reevaluated: usize,
    /// Concessions the pass granted again, wherever they belonged.
    pub regenerated: usize,
    /// Effects already said: the reactive cycle does not repeat effects.
    pub already_said: usize,
}

fn rfc3339_of(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

/// The registry the handlers talk to: identity derivation, the run of
/// one operation, the recovery pass and the retention pass.
pub struct OperationsAuthority {
    ledger: Arc<dyn OperationLedger>,
    lease: Duration,
    /// The recovery runs at most once per authority instance: a fresh
    /// instance is a fresh boot, and a boot recovers what it inherited.
    /// The value is how many rows the pass retaken.
    resume_gate: tokio::sync::OnceCell<usize>,
}

impl OperationsAuthority {
    /// Builds the authority over a ledger.
    pub fn over(ledger: Arc<dyn OperationLedger>) -> Self {
        Self {
            ledger,
            lease: Duration::from_secs(LEASE_SECS),
            resume_gate: tokio::sync::OnceCell::const_new(),
        }
    }

    /// The identity of one operation: the verified account, the verified
    /// principal, the kind and the exact body, hashed into one stable
    /// name. The same body from the same principal in the same account
    /// is the same operation, always.
    pub fn the_identity(
        kind: OperationKind,
        account: &str,
        principal: &str,
        body: &Value,
    ) -> (String, String) {
        let canonical = serde_json::to_vec(body).unwrap_or_default();
        let digest = ContentDigest::of_bytes(&canonical);
        let identity = format!(
            "op:{}:{}:{}:{}",
            kind.as_str(),
            account,
            slug(principal),
            &digest.value[..16]
        );
        (identity, digest.value)
    }

    /// Says an operation and answers with the row that now stands: a
    /// fresh `accepted` one, or the one the same body already had.
    pub async fn start(
        &self,
        kind: OperationKind,
        account: &str,
        principal: &str,
        payload: Value,
        now: DateTime<Utc>,
    ) -> Result<(OperationRecord, bool), LedgerFailure> {
        let (identity, body_digest) = Self::the_identity(kind, account, principal, &payload);
        let record = OperationRecord {
            identity,
            account: account.to_string(),
            principal: principal.to_string(),
            kind,
            body_digest,
            state: OperationState::Accepted,
            payload,
            result: None,
            failure: None,
            lease_owner: None,
            lease_until: None,
            created_at: now,
            updated_at: now,
        };
        match self.ledger.put(&record).await? {
            PutOutcome::Created => Ok((record, true)),
            PutOutcome::Existing(existing) => Ok((*existing, false)),
        }
    }

    /// Runs the work of a said operation: takes the row under a lease,
    /// runs the work, and closes the row with what the work produced.
    /// A work that fails closes the row as `failed` with the reason it
    /// named; the caller that says the same body again reads THAT row.
    pub async fn run(
        &self,
        identity: &str,
        work: impl FnOnce(OperationRecord) -> OperationWork,
    ) -> Result<OperationRecord, LedgerFailure> {
        let owner = format!("worker-{}", std::process::id());
        let lease_until = now_plus(self.lease);
        let now = Utc::now();
        let Some(taken) = self.ledger.take(identity, &owner, lease_until, now).await? else {
            // Somebody else holds it (or it is terminal): the row as it
            // stands is the answer.
            return self.read_or_inconsistent(identity).await;
        };
        let outcome = work(taken.clone()).await;
        match outcome {
            Ok(result) => {
                let closed = self
                    .ledger
                    .finish(
                        identity,
                        &owner,
                        OperationState::Completed,
                        Some(result),
                        None,
                        Utc::now(),
                    )
                    .await?;
                Ok(closed.unwrap_or(taken))
            }
            Err(failure) => {
                let closed = self
                    .ledger
                    .finish(
                        identity,
                        &owner,
                        OperationState::Failed,
                        None,
                        Some(failure),
                        Utc::now(),
                    )
                    .await?;
                Ok(closed.unwrap_or(taken))
            }
        }
    }

    /// The recovery pass: retakes the rows a restart left behind and
    /// runs their work again. The work is the caller's to name per
    /// kind; a row whose work nobody can retake here is DECLARED
    /// `interrupted`, with the reason it stands -- never deleted, never
    /// readable as a success or a failure, and retakeable by a
    /// deployment that names a worker for the kind. A row an earlier
    /// pass already declared stays declared. The pass is bounded.
    pub async fn resume(
        &self,
        work_for: impl Fn(&OperationRecord) -> Option<OperationWork>,
    ) -> Result<usize, LedgerFailure> {
        let rows = self.ledger.resume_set(Utc::now()).await?;
        let mut retaken = 0usize;
        for record in rows.into_iter().take(PASS_LIMIT) {
            let Some(work) = work_for(&record) else {
                // Nobody in this deployment can retake this row's work.
                // A row already declared stays declared; any other row a
                // restart left behind is DECLARED interrupted, with the
                // reason it stands -- never deleted, never readable as a
                // success or a failure.
                if record.state != OperationState::Interrupted {
                    match self
                        .ledger
                        .declare_interrupted(&record.identity, NO_WORKER_FOR_KIND, Utc::now())
                        .await
                    {
                        Ok(_) => {}
                        Err(error) => tracing::warn!(
                            identity = %record.identity,
                            %error,
                            "the row a restart left behind could not be declared interrupted"
                        ),
                    }
                }
                continue;
            };
            match self.run(&record.identity, |_| work).await {
                Ok(_) => retaken += 1,
                Err(error) => tracing::warn!(
                    identity = %record.identity,
                    %error,
                    "the recovery pass could not retake an operation"
                ),
            }
        }
        Ok(retaken)
    }

    /// The recovery pass, at most once per authority instance: the
    /// surface calls it before it answers, so the rows a restart left
    /// behind are retaken or stay declared before anybody reads them.
    /// A second call answers what the pass that already ran retaken.
    pub async fn resume_once(
        &self,
        work_for: impl Fn(&OperationRecord) -> Option<OperationWork>,
    ) -> usize {
        *self
            .resume_gate
            .get_or_init(|| async {
                self.resume(work_for).await.unwrap_or_else(|error| {
                    tracing::warn!(
                        %error,
                        "the operations left behind could not be retaken; they stay declared"
                    );
                    0
                })
            })
            .await
    }

    /// The retention pass: removes the terminal rows past their
    /// declared window, in one bounded batch.
    pub async fn prune(&self, now: DateTime<Utc>) -> Result<usize, LedgerFailure> {
        self.ledger
            .prune(now, TERMINAL_RETENTION_SECS, PASS_LIMIT)
            .await
    }

    /// Reads one row, mapping an absent ledger answer to the failure it
    /// is.
    pub async fn read(&self, identity: &str) -> Result<Option<OperationRecord>, LedgerFailure> {
        self.ledger.read(identity).await
    }

    /// The account's rows of one kind, newest first, in a bounded
    /// batch. Whether the bound may have hidden older rows is the
    /// caller's to say, from whether the batch came back full.
    pub async fn list_by_kind(
        &self,
        account: &str,
        kind: OperationKind,
        limit: usize,
    ) -> Result<Vec<OperationRecord>, LedgerFailure> {
        self.ledger.list_by_kind(account, kind, limit).await
    }

    async fn read_or_inconsistent(&self, identity: &str) -> Result<OperationRecord, LedgerFailure> {
        self.ledger
            .read(identity)
            .await?
            .ok_or_else(|| LedgerFailure::Inconsistent(format!("the row {identity} vanished")))
    }
}

fn now_plus(lease: Duration) -> DateTime<Utc> {
    Utc::now() + chrono::Duration::from_std(lease).unwrap_or_else(|_| chrono::Duration::minutes(5))
}

/// The principal inside an identity: bounded and reduced to the
/// characters a row key accepts.
fn slug(text: &str) -> String {
    let reduced: String = text
        .chars()
        .map(|character| match character {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' => character,
            _ => '.',
        })
        .take(64)
        .collect();
    reduced
}

/// The registry over the process memory: the same transitions, the same
/// states, the same idempotence. What the graph ledger keeps across a
/// restart, this one keeps for the life of the process -- which is what
/// the tests and the deployments without a graph lane need.
#[derive(Debug, Default)]
pub struct InMemoryOperationLedger {
    rows: std::sync::Mutex<std::collections::BTreeMap<String, OperationRecord>>,
}

impl InMemoryOperationLedger {
    /// An empty registry.
    pub fn empty() -> Self {
        Self::default()
    }
}

#[async_trait]
impl OperationLedger for InMemoryOperationLedger {
    async fn put(&self, record: &OperationRecord) -> Result<PutOutcome, LedgerFailure> {
        let mut rows = self
            .rows
            .lock()
            .map_err(|_| LedgerFailure::Unavailable("the registry lock is poisoned".into()))?;
        match rows.get(&record.identity) {
            Some(existing) => Ok(PutOutcome::Existing(Box::new(existing.clone()))),
            None => {
                rows.insert(record.identity.clone(), record.clone());
                Ok(PutOutcome::Created)
            }
        }
    }

    async fn read(&self, identity: &str) -> Result<Option<OperationRecord>, LedgerFailure> {
        let rows = self
            .rows
            .lock()
            .map_err(|_| LedgerFailure::Unavailable("the registry lock is poisoned".into()))?;
        Ok(rows.get(identity).cloned())
    }

    async fn take(
        &self,
        identity: &str,
        owner: &str,
        lease_until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Option<OperationRecord>, LedgerFailure> {
        let mut rows = self
            .rows
            .lock()
            .map_err(|_| LedgerFailure::Unavailable("the registry lock is poisoned".into()))?;
        let Some(record) = rows.get_mut(identity) else {
            return Ok(None);
        };
        let claimable = record.state == OperationState::Accepted
            || (matches!(
                record.state,
                OperationState::Running | OperationState::Interrupted
            ) && record.lease_until.is_none_or(|until| until <= now));
        if !claimable {
            return Ok(None);
        }
        record.state = OperationState::Running;
        record.lease_owner = Some(owner.to_string());
        record.lease_until = Some(lease_until);
        record.updated_at = now;
        Ok(Some(record.clone()))
    }

    async fn finish(
        &self,
        identity: &str,
        owner: &str,
        state: OperationState,
        result: Option<Value>,
        failure: Option<OperationFailure>,
        now: DateTime<Utc>,
    ) -> Result<Option<OperationRecord>, LedgerFailure> {
        let mut rows = self
            .rows
            .lock()
            .map_err(|_| LedgerFailure::Unavailable("the registry lock is poisoned".into()))?;
        let Some(record) = rows.get_mut(identity) else {
            return Ok(None);
        };
        // Only the worker that holds the lease closes the row.
        if record.lease_owner.as_deref() != Some(owner) {
            return Ok(None);
        }
        record.state = state;
        record.result = result;
        record.failure = failure;
        record.lease_owner = None;
        record.lease_until = None;
        record.updated_at = now;
        Ok(Some(record.clone()))
    }

    async fn declare_interrupted(
        &self,
        identity: &str,
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<OperationRecord>, LedgerFailure> {
        let mut rows = self
            .rows
            .lock()
            .map_err(|_| LedgerFailure::Unavailable("the registry lock is poisoned".into()))?;
        let Some(record) = rows.get_mut(identity) else {
            return Ok(None);
        };
        // A terminal row is what it is, and a row under a live lease
        // belongs to its owner: only a row a restart left behind is
        // declared. A row already interrupted stays as it is -- the
        // declaration is idempotent and does not churn the row.
        let declarable =
            !record.is_terminal() && record.lease_until.is_none_or(|until| until <= now);
        if !declarable {
            return Ok(None);
        }
        if record.state == OperationState::Interrupted {
            return Ok(Some(record.clone()));
        }
        record.state = OperationState::Interrupted;
        record.failure = Some(OperationFailure {
            reason: reason.to_string(),
            retryable: None,
        });
        record.lease_owner = None;
        record.lease_until = None;
        record.updated_at = now;
        Ok(Some(record.clone()))
    }

    async fn resume_set(&self, now: DateTime<Utc>) -> Result<Vec<OperationRecord>, LedgerFailure> {
        let rows = self
            .rows
            .lock()
            .map_err(|_| LedgerFailure::Unavailable("the registry lock is poisoned".into()))?;
        Ok(rows
            .values()
            .filter(|record| {
                record.state == OperationState::Accepted
                    || (matches!(
                        record.state,
                        OperationState::Running | OperationState::Interrupted
                    ) && record.lease_until.is_none_or(|until| until <= now))
            })
            .cloned()
            .collect())
    }

    async fn list_by_kind(
        &self,
        account: &str,
        kind: OperationKind,
        limit: usize,
    ) -> Result<Vec<OperationRecord>, LedgerFailure> {
        let rows = self
            .rows
            .lock()
            .map_err(|_| LedgerFailure::Unavailable("the registry lock is poisoned".into()))?;
        let mut matched: Vec<OperationRecord> = rows
            .values()
            .filter(|record| record.account == account && record.kind == kind)
            .cloned()
            .collect();
        matched.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        matched.truncate(limit);
        Ok(matched)
    }

    async fn prune(
        &self,
        now: DateTime<Utc>,
        retention_secs: u64,
        limit: usize,
    ) -> Result<usize, LedgerFailure> {
        let mut rows = self
            .rows
            .lock()
            .map_err(|_| LedgerFailure::Unavailable("the registry lock is poisoned".into()))?;
        let horizon = now - chrono::Duration::seconds(retention_secs.min(i64::MAX as u64) as i64);
        let expired: Vec<String> = rows
            .values()
            .filter(|record| record.is_terminal() && record.updated_at <= horizon)
            .take(limit)
            .map(|record| record.identity.clone())
            .collect();
        for identity in &expired {
            rows.remove(identity);
        }
        Ok(expired.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body() -> Value {
        json!({"repository": "repo", "digests": ["sha256:aa"]})
    }

    async fn said() -> (
        OperationsAuthority,
        Arc<InMemoryOperationLedger>,
        OperationRecord,
    ) {
        let ledger = Arc::new(InMemoryOperationLedger::empty());
        let authority = OperationsAuthority::over(ledger.clone());
        let (record, fresh) = authority
            .start(
                OperationKind::Placement,
                "acme",
                "alice",
                body(),
                Utc::now(),
            )
            .await
            .expect("the operation is said");
        assert!(fresh);
        (authority, ledger, record)
    }

    /// The same body is the same operation: the identity does not move
    /// and the put answers the row that was already there.
    #[tokio::test]
    async fn the_same_body_is_the_same_operation() {
        let (authority, _ledger, record) = said().await;
        let (again, fresh) = authority
            .start(
                OperationKind::Placement,
                "acme",
                "alice",
                body(),
                Utc::now(),
            )
            .await
            .expect("the repeat is answered");
        assert!(!fresh, "the same body must not say a second operation");
        assert_eq!(again, record);
    }

    /// A different body, a different principal or another kind is
    /// another identity: the idempotence is per account, principal,
    /// operation and body.
    #[tokio::test]
    async fn another_body_or_principal_is_another_operation() {
        let (authority, _ledger, _record) = said().await;
        let other_body = json!({"repository": "repo", "digests": ["sha256:bb"]});
        let (_, fresh) = authority
            .start(
                OperationKind::Placement,
                "acme",
                "alice",
                other_body,
                Utc::now(),
            )
            .await
            .expect("the other body says its own operation");
        assert!(fresh);
        let (_, fresh) = authority
            .start(OperationKind::Placement, "acme", "bob", body(), Utc::now())
            .await
            .expect("the other principal says its own operation");
        assert!(fresh);
    }

    /// The run closes the row with what the work produced, and the same
    /// work is not run twice: the second run reads the closed row.
    #[tokio::test]
    async fn the_run_closes_the_row_and_repeats_read_it() {
        let (authority, ledger, record) = said().await;
        let runs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = runs.clone();
        let closed = authority
            .run(&record.identity, move |_taken| {
                Box::pin(async move {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(json!({"entries": 1}))
                })
            })
            .await
            .expect("the run closes the row");
        assert_eq!(closed.state, OperationState::Completed);
        assert_eq!(closed.result, Some(json!({"entries": 1})));
        // The row is terminal now: another run cannot take it and the
        // work does not run again.
        let value = runs.clone();
        let _ = authority
            .run(&record.identity, move |_taken| {
                Box::pin(async move {
                    value.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(json!({}))
                })
            })
            .await
            .expect("the repeat reads the closed row");
        assert_eq!(
            runs.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the terminal row is not run again"
        );
        let standing = ledger
            .read(&record.identity)
            .await
            .expect("the row is readable")
            .expect("the row is there");
        assert_eq!(standing.state, OperationState::Completed);
    }

    /// A failure closes the row as failed with the reason, and the
    /// caller that repeats the body reads THAT row, not a new one.
    #[tokio::test]
    async fn a_failure_is_declared_in_the_row_the_body_returns() {
        let (authority, _ledger, record) = said().await;
        let closed = authority
            .run(&record.identity, move |_taken| {
                Box::pin(async {
                    Err(OperationFailure {
                        reason: "the destination did not verify".into(),
                        retryable: Some(true),
                    })
                })
            })
            .await
            .expect("the failure closes the row");
        assert_eq!(closed.state, OperationState::Failed);
        let failure = closed.failure.expect("the reason travels");
        assert_eq!(failure.reason, "the destination did not verify");
        assert_eq!(failure.retryable, Some(true));
    }

    /// The recovery pass retakes what a dead process left behind, and
    /// the work converges: the same operation, not a second one.
    #[tokio::test]
    async fn the_recovery_pass_retakes_what_a_restart_left() {
        let (authority, _ledger, record) = said().await;
        // Take the row and let the lease die: the shape of a process
        // that died mid-run.
        let taken = authority
            .ledger
            .take(
                &record.identity,
                "dead-worker",
                Utc::now() - chrono::Duration::seconds(1),
                Utc::now(),
            )
            .await
            .expect("the row is taken")
            .expect("the row was claimable");
        assert_eq!(taken.state, OperationState::Running);
        let retaken = authority
            .resume(|_| Some(Box::pin(async { Ok(json!({"resumed": true})) }) as OperationWork))
            .await
            .expect("the pass retakes the row");
        assert_eq!(retaken, 1);
        let standing = authority
            .read(&record.identity)
            .await
            .expect("the row is readable")
            .expect("the row is there");
        assert_eq!(standing.state, OperationState::Completed);
        assert_eq!(
            standing.result,
            Some(json!({"resumed": true})),
            "the retaken work finished in the SAME row"
        );
    }

    /// A row a restart left behind whose work nobody here can retake is
    /// DECLARED interrupted, with the reason it stands: never deleted,
    /// never read as a success or a failure. The declaration stands on a
    /// second pass, and a deployment that names a worker for the kind
    /// retakes the declared row.
    #[tokio::test]
    async fn a_row_nobody_can_retake_is_declared_interrupted() {
        let (authority, _ledger, record) = said().await;
        // The dead shape: the row was said and nobody took it.
        let retaken = authority
            .resume(|_: &OperationRecord| None)
            .await
            .expect("the pass runs");
        assert_eq!(retaken, 0, "nothing was retaken");
        let standing = authority
            .read(&record.identity)
            .await
            .expect("the row is readable")
            .expect("the row is there");
        assert_eq!(standing.state, OperationState::Interrupted);
        let failure = standing
            .failure
            .expect("the declaration carries its reason");
        assert_eq!(failure.reason, NO_WORKER_FOR_KIND);
        assert_eq!(
            failure.retryable, None,
            "a declaration is not a retryable answer"
        );
        assert_eq!(standing.lease_owner, None, "the dead lease went");
        assert_eq!(standing.lease_until, None);

        // The second pass finds the declaration standing and does not
        // churn the row.
        let declared_at = standing.updated_at;
        let retaken = authority
            .resume(|_: &OperationRecord| None)
            .await
            .expect("the second pass runs");
        assert_eq!(retaken, 0);
        let standing = authority
            .read(&record.identity)
            .await
            .expect("the row is readable")
            .expect("the row is there");
        assert_eq!(standing.state, OperationState::Interrupted);
        assert_eq!(standing.updated_at, declared_at, "the row did not churn");

        // A deployment that names a worker for the kind retakes the
        // declared row: the same operation, finished.
        let retaken = authority
            .resume(|_| Some(Box::pin(async { Ok(json!({"late": true})) }) as OperationWork))
            .await
            .expect("the retaking pass runs");
        assert_eq!(retaken, 1, "the declared row is retakeable");
        let standing = authority
            .read(&record.identity)
            .await
            .expect("the row is readable")
            .expect("the row is there");
        assert_eq!(standing.state, OperationState::Completed);
        assert_eq!(standing.result, Some(json!({"late": true})));
    }

    /// A live lease belongs to its owner: the recovery pass does not
    /// retake it and the row stands as running.
    #[tokio::test]
    async fn a_live_lease_is_not_retaken() {
        let (authority, _ledger, record) = said().await;
        let taken = authority
            .ledger
            .take(
                &record.identity,
                "live-worker",
                Utc::now() + chrono::Duration::seconds(300),
                Utc::now(),
            )
            .await
            .expect("the row is taken")
            .expect("the row was claimable");
        assert_eq!(taken.state, OperationState::Running);
        let retaken = authority
            .resume(|_: &OperationRecord| None)
            .await
            .expect("the pass runs");
        assert_eq!(retaken, 0, "a live lease is somebody else's");
        let standing = authority
            .read(&record.identity)
            .await
            .expect("the row is readable")
            .expect("the row is there");
        assert_eq!(standing.state, OperationState::Running);
    }

    /// The retention: a terminal row past its window goes, a fresh one
    /// and an interrupted one stay.
    #[tokio::test]
    async fn the_retention_takes_only_expired_terminal_rows() {
        let ledger = Arc::new(InMemoryOperationLedger::empty());
        let authority = OperationsAuthority::over(ledger.clone());
        let now = Utc::now();
        let old = now - chrono::Duration::hours(49);
        let mut expired = OperationRecord {
            identity: "op:placement:a:1".into(),
            account: "a".into(),
            principal: "p".into(),
            kind: OperationKind::Placement,
            body_digest: "d".into(),
            state: OperationState::Completed,
            payload: json!({}),
            result: Some(json!({})),
            failure: None,
            lease_owner: None,
            lease_until: None,
            created_at: old,
            updated_at: old,
        };
        ledger.put(&expired).await.expect("the expired row is put");
        let fresh = OperationRecord {
            identity: "op:placement:a:2".into(),
            created_at: now,
            updated_at: now,
            ..expired.clone()
        };
        ledger.put(&fresh).await.expect("the fresh row is put");
        expired.identity = "op:placement:a:3".into();
        expired.state = OperationState::Interrupted;
        expired.updated_at = old;
        ledger
            .put(&expired)
            .await
            .expect("the interrupted row is put");
        let removed = authority.prune(now).await.expect("the pass runs");
        assert_eq!(removed, 1, "only the expired terminal row goes");
        assert!(ledger.read("op:placement:a:1").await.unwrap().is_none());
        assert!(ledger.read("op:placement:a:2").await.unwrap().is_some());
        assert!(ledger.read("op:placement:a:3").await.unwrap().is_some());
    }
}
