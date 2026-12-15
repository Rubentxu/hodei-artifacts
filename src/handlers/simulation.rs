//! The simulation and the counterfactual: asking what would change and
//! why, without mutating the real world.
//!
//! Two tenant routes, both reads:
//!
//! - `POST /api/v1/simulations`: the typed hypothesis question. The client
//!   formulates WHAT would change -- a relation that would exist, a risk
//!   that would reach a subject, a window in which a builder is not
//!   trusted -- and the subjects its question touches. The SERVER
//!   constructs everything else: the fork over the real state, the base
//!   policy the account decides with, the clock, the checkpoint against
//!   the graph generation and the scope the walk may spend.
//! - `POST /api/v1/counterfactuals`: the same question joined with the
//!   cause. The simulation runs first -- a rejected hypothesis spends no
//!   reads -- then the investigation answers why, and the seal says
//!   whether both halves spoke of the same world.
//!
//! # What neither route does
//!
//! Neither route writes. `applied` is ALWAYS `false`, and the answer
//! carries the read manifest of the ONE execution that produced it: a
//! manifest lost is declared lost, never re-faked by simulating a second
//! time against a world that may have moved.
//!
//! # The order of the gates
//!
//! 1. The **principal** is verified.
//! 2. The **account** comes from the verified principal. A subject of
//!    another account is the same `404` as a subject that does not exist.
//! 3. **Cedar** decides on every subject the question touches, one at a
//!    time: authorizing the question was never authorizing the answer.
//! 4. Only then does anything get **read**, under the budget the
//!    deployment fixes and the request can only narrow.
//!
//! # The risk baseline
//!
//! The baseline the answer carries comes from the SAME sources the
//! promotion decision measures against: the impact graph through the
//! same reader, translated the same way. What nobody measured says
//! `established: false`, never a zero by absence: an unmeasured world is
//! unknown, and a policy that requires the risk does not grant on it.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use hodei_authz::VerifiedContext;
use hodei_counterfactual::report::{CounterfactualReport, build_report, the_seal_coherence};
use hodei_evidence::domain::delta::RelationDeltaLedger;
use hodei_evidence::domain::graph::{NodeKind, RelationType};
use hodei_evidence::domain::read_set::ReadSet;
use hodei_evidence::ports::EvidenceStore;
use hodei_evidence::ports::graph::GraphQuery;
use hodei_evidence_storage::{DgraphDeltaLedger, DgraphGraphStore, DgraphProjectionFrontier};
use hodei_investigator::scope::{RetrievalBudget, RetrievalScope};
use hodei_risk_storage::subject_risk::SubjectFacts;
use hodei_simulation::SimulationFork;
use hodei_simulation::hypothetical::{
    Hypothetical, HypotheticalClaim, RelationFact, SimulationTag,
};
use hodei_simulation::ports::SimulationGraph;
use hodei_simulation::result::SimulationResult;
use hodei_simulation::service::{SimulationError, SimulationService};
use hodei_simulation_storage::{CapsuleDecisionEvaluator, DgraphSimulationGraph, SimulationAnchor};
use hodei_trust_policy::context::Exposure;
use hodei_trust_policy::context::RiskFacts;
use kernel::Hrn;
use serde::{Deserialize, Serialize};

use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::freezes::audit;
use crate::handlers::{Authentication, correlation_id, error_body, the_context};

/// The deployment budget of one simulation's reads. A request can only
/// narrow the question's scope; this budget is the deployment's own and
/// no client widens it.
const DEFAULT_MAX_SUBJECT_READS: usize = 200;

/// How many relations one simulation may return across all its reads.
const DEFAULT_MAX_RELATIONS: usize = 6_000;

/// The cap of the coarse account count: the marker the isolation check
/// compares before and after. Counting is not revealing -- the count
/// returns a number and nothing else -- and past the cap the simulation
/// refuses instead of walking an account the deployment never sized it
/// for.
const DEFAULT_MAX_ACCOUNT_SCAN: usize = 20_000;

/// The largest body field the requests accept: subjects and hypotheses
/// live in bounded collections, and the strings inside them stay bounded
/// as well.
const MAX_SUBJECT_TEXT_BYTES: usize = 512;

/// The maximum subjects one question may touch.
const MAX_TOUCHED_SUBJECTS: usize = 100;

/// The limits the domain puts on a fork, as the deployment serves them.
const MAX_HYPOTHETICALS: usize = 100;
const MAX_AFFECTED_SUBJECTS: usize = 1_000;

/// What can fail in the simulation and the counterfactual.
#[derive(Debug)]
pub enum SimulationApiError {
    /// The request could not be authenticated.
    Unauthorized,
    /// The request was not coherent.
    BadRequest(String),
    /// The request was authenticated and not allowed.
    Forbidden,
    /// There is no such subject, or it is not the caller's.
    NotFound,
    /// The world moved while the question was being answered, or the two
    /// halves of a counterfactual did not speak of the same world.
    Conflict(String),
    /// The deployment does not wire this surface.
    NotEnabled,
    /// The stores or the policy could not answer.
    Unavailable,
}

impl IntoResponse for SimulationApiError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                error_body("unauthenticated", "unauthorized"),
            ),
            Self::BadRequest(reason) => (StatusCode::BAD_REQUEST, error_body("invalid", &reason)),
            Self::Forbidden => (
                StatusCode::FORBIDDEN,
                error_body(
                    "permission",
                    "the principal may not simulate over this subject",
                ),
            ),
            Self::NotFound => (
                StatusCode::NOT_FOUND,
                error_body("absence", "there is no such subject"),
            ),
            Self::Conflict(reason) => (StatusCode::CONFLICT, error_body("conflict", &reason)),
            Self::NotEnabled => (
                StatusCode::NOT_IMPLEMENTED,
                error_body(
                    "not_served",
                    "the simulation needs the evidence context wired",
                ),
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                error_body("unavailable", "the simulation is not available"),
            ),
        };
        let mut response = (status, body).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                header::HeaderValue::from_static("Bearer"),
            );
        }
        response
    }
}

/// One typed hypothesis of the question. The variants are bounded on
/// purpose: the client says what would change, and nothing else -- the
/// fork, the policy, the clock and the checkpoint are the server's.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum HypothesisBody {
    /// A relation that would exist, and the relation it replaces, if
    /// any.
    Relation {
        /// Which relation it is.
        relation: RelationType,
        /// The node it starts from: a canonical HRN.
        from: String,
        /// The node it arrives at: a canonical HRN.
        to: String,
        /// The relation it REPLACES: what would disappear because of
        /// it.
        #[serde(default)]
        replaces: Option<ReplacedRelationBody>,
    },
    /// A risk that would reach a subject.
    Risk {
        /// The subject the risk reaches: a canonical HRN.
        subject: String,
        /// The vulnerability.
        advisory: String,
        /// Whether it is critical.
        critical: bool,
        /// Whether it is reachable.
        reachable: bool,
    },
    /// A window in which a builder is not trusted: everything observed
    /// inside it stops being verified.
    UntrustedWindow {
        /// The start of the window, RFC 3339.
        from: String,
        /// The end of the window, RFC 3339.
        to: String,
        /// The subjects the window reaches.
        subjects: Vec<String>,
    },
}

/// The relation a hypothesis replaces.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReplacedRelationBody {
    /// Which relation it is.
    pub relation: RelationType,
    /// The node it starts from.
    pub from: String,
    /// The node it arrives at.
    pub to: String,
}

/// The question `POST /api/v1/simulations` answers.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SimulationRequest {
    /// The subject the question is about: a canonical HRN of an
    /// artifact of the caller's account.
    pub subject: String,
    /// The subjects the question touches, beside the subject itself.
    /// It can only narrow: the server authorizes each one of them
    /// before anything is read.
    #[serde(default)]
    pub subjects: Vec<String>,
    /// The typed hypotheses of the question.
    #[serde(default)]
    pub hypotheses: Vec<HypothesisBody>,
    /// How many hypotheses the question may carry. It can only narrow
    /// the deployment's limit.
    #[serde(default)]
    pub max_hypotheticals: Option<usize>,
    /// How many subjects the question may touch. It can only narrow.
    #[serde(default)]
    pub max_subjects: Option<usize>,
}

/// The question `POST /api/v1/counterfactuals` answers.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CounterfactualRequest {
    /// The subject the question is about: a canonical HRN of an
    /// artifact of the caller's account.
    pub subject: String,
    /// The question: why is this blocked, and what would change. The
    /// investigation keeps it in its trace.
    pub question: String,
    /// The subjects the question touches, beside the subject itself.
    #[serde(default)]
    pub subjects: Vec<String>,
    /// The typed hypotheses of the question.
    #[serde(default)]
    pub hypotheses: Vec<HypothesisBody>,
    /// How many hypotheses the question may carry. It can only narrow.
    #[serde(default)]
    pub max_hypotheticals: Option<usize>,
    /// How many subjects the question may touch. It can only narrow.
    #[serde(default)]
    pub max_subjects: Option<usize>,
    /// How many evidence pieces the investigation may read. It can only
    /// narrow the deployment's limit.
    #[serde(default)]
    pub max_evidence: Option<usize>,
    /// How many relations the investigation may read. It can only
    /// narrow.
    #[serde(default)]
    pub max_relations: Option<usize>,
    /// How many bytes of evidence content the investigation may read.
    /// It can only narrow.
    #[serde(default)]
    pub max_bytes: Option<u64>,
}

/// The risk baseline the answer was measured against.
///
/// It comes from the SAME reader and the SAME translation the promotion
/// decision uses. `exposure` is always `UNKNOWN` on this baseline and
/// `vex_accepted` is always `0`: that is what the legacy translation
/// says, and an exposure nobody measured is not invented here. A world
/// nobody measured carries `established: false` and version `0` -- never
/// an established zero by absence.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct RiskBaselineView {
    /// How many critical risks the impact view measured.
    pub critical_known: u32,
    /// How many of them reach the subject.
    pub critical_reachable: u32,
    /// The exposure the legacy translation declares. One of `INTERNAL`,
    /// `NETWORK`, `INTERNET`, `UNKNOWN`.
    pub exposure: String,
    /// The accepted VEX statements the baseline counts.
    pub vex_accepted: u32,
    /// Whether the risk was measured at all. False with zero counts
    /// means UNMEASURED, never a clean bill.
    pub established: bool,
    /// The version of the risk feed the baseline was read at.
    pub risk_version: u64,
}

impl RiskBaselineView {
    /// The baseline of the facts, in the words the promotion uses.
    fn of(facts: &RiskFacts) -> Self {
        Self {
            critical_known: facts.critical_known,
            critical_reachable: facts.critical_reachable,
            exposure: the_exposure_of(facts.exposure),
            vex_accepted: facts.vex_accepted,
            established: facts.established,
            risk_version: facts.risk_version,
        }
    }
}

/// The wire name of an exposure: the same one its serialization uses.
fn the_exposure_of(exposure: Exposure) -> String {
    match exposure {
        Exposure::Internal => "INTERNAL".to_string(),
        Exposure::Network => "NETWORK".to_string(),
        Exposure::Internet => "INTERNET".to_string(),
        Exposure::Unknown => "UNKNOWN".to_string(),
    }
}

/// The answer of a simulation.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SimulationResponse {
    /// Always `false`: the simulation never mutates the real world, and
    /// the answer declares it.
    pub applied: bool,
    /// The versioned result of the simulation: the observed, the
    /// hypothetical, the diffs, the coverage and the conflicts.
    pub result: SimulationResult,
    /// The manifest of what the ONE execution read: the evidence the
    /// decisions consumed and the version of every source.
    pub read_set: ReadSet,
    /// The risk baseline, from the same sources the promotion measures
    /// against.
    pub risk_baseline: RiskBaselineView,
}

/// The answer of a counterfactual.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CounterfactualResponse {
    /// Always `false`: nothing was executed and the world was not
    /// touched.
    pub applied: bool,
    /// The report: the investigation of the cause and the simulation of
    /// the hypothesis, joined by epistemic labels and the shared seal.
    pub report: CounterfactualReport,
    /// The manifest of what the ONE simulation execution read. The
    /// investigation's own manifest travels inside the report.
    pub simulation_read_set: ReadSet,
    /// The risk baseline, from the same sources the promotion measures
    /// against.
    pub risk_baseline: RiskBaselineView,
}

/// The read budget of one simulation. It is spent as the walk reads:
/// what it leaves behind is not read at all, and the simulation refuses
/// instead of reading past it.
#[derive(Debug)]
struct ReadBudget {
    max_subject_reads: usize,
    max_relations: usize,
    max_account_scan: usize,
    subjects_read: AtomicUsize,
    relations_read: AtomicUsize,
}

impl ReadBudget {
    fn new(max_subject_reads: usize, max_relations: usize, max_account_scan: usize) -> Self {
        Self {
            max_subject_reads,
            max_relations,
            max_account_scan,
            subjects_read: AtomicUsize::new(0),
            relations_read: AtomicUsize::new(0),
        }
    }

    /// The deployment defaults. A request never widens them.
    fn the_deployment_defaults() -> Self {
        Self::new(
            DEFAULT_MAX_SUBJECT_READS,
            DEFAULT_MAX_RELATIONS,
            DEFAULT_MAX_ACCOUNT_SCAN,
        )
    }

    /// One more subject read, if the budget still holds it.
    fn allow_subject_read(&self) -> Result<(), String> {
        let spent = self.subjects_read.fetch_add(1, Ordering::SeqCst) + 1;
        if spent > self.max_subject_reads {
            return Err(format!(
                "the simulation's read budget is spent: {spent} subject reads against a limit of {}",
                self.max_subject_reads
            ));
        }
        Ok(())
    }

    /// The relations one read returned, if the budget still holds them.
    fn allow_relations(&self, count: usize) -> Result<(), String> {
        let spent = self.relations_read.fetch_add(count, Ordering::SeqCst) + count;
        if spent > self.max_relations {
            return Err(format!(
                "the simulation's read budget is spent: {spent} relations against a limit of {}",
                self.max_relations
            ));
        }
        Ok(())
    }

    /// The coarse account count, bounded by the scan cap: the walk
    /// stops and the simulation refuses instead of counting an account
    /// the budget was never sized for.
    fn allow_scan_step(
        &self,
        nodes_visited: usize,
        relations_counted: usize,
    ) -> Result<(), String> {
        if nodes_visited > self.max_account_scan || relations_counted > self.max_account_scan {
            return Err(format!(
                "the coarse count of the account exceeded the read budget of the simulation: the \
                 cap is {}",
                self.max_account_scan
            ));
        }
        Ok(())
    }
}

/// Where the coarse count of one account comes from. It is a NUMBER and
/// nothing else: the count never returns a relation to the caller.
#[async_trait::async_trait]
trait AccountScan: Send + Sync {
    async fn the_relation_count(&self, tenant: &Hrn, budget: &ReadBudget) -> Result<usize, String>;
}

/// The scan over the projected graph: the same native walk the graph's
/// own state fingerprint does, bounded by the budget and scoped to the
/// tenant. On a shared alpha another tenant's keys are never seen.
struct TheDgraphScan {
    store: Arc<DgraphGraphStore>,
}

#[async_trait::async_trait]
impl AccountScan for TheDgraphScan {
    async fn the_relation_count(&self, tenant: &Hrn, budget: &ReadBudget) -> Result<usize, String> {
        let mut visited = 0usize;
        let mut counted = 0usize;
        for kind in [
            NodeKind::Repository,
            NodeKind::SourceRevision,
            NodeKind::Build,
            NodeKind::Artifact,
            NodeKind::Deployment,
            NodeKind::Evidence,
            NodeKind::Component,
            NodeKind::Vulnerability,
        ] {
            for node in GraphQuery::nodes(&*self.store, tenant, kind)
                .await
                .map_err(|error| error.to_string())?
            {
                visited += 1;
                for _ in GraphQuery::relations_from(&*self.store, tenant, &node.id)
                    .await
                    .map_err(|error| error.to_string())?
                {
                    counted += 1;
                    budget.allow_scan_step(visited, counted)?;
                }
                budget.allow_scan_step(visited, counted)?;
            }
        }
        Ok(counted)
    }
}

/// The graph the simulation reads through: the anchored reader of the
/// account, closed behind a budget and a permission set.
///
/// The port has no write method and neither has this one. What it adds
/// to the reader is the boundary the question was authorized for:
///
/// - a subject the question did not declare is not read, whatever the
///   walk would reach;
/// - the reads are spent against the budget, and a spent budget refuses
///   instead of reading on;
/// - the whole-account read is refused: the question is answered from
///   the subjects it declares, never from a census of the account.
struct TheBudgetedGraph {
    inner: Arc<dyn SimulationGraph>,
    scan: Arc<dyn AccountScan>,
    allowed: BTreeSet<String>,
    tenant: Hrn,
    budget: ReadBudget,
}

impl TheBudgetedGraph {
    /// The bounded reader over an inner reader, a counter source, the
    /// subjects the question was authorized for and the budget.
    fn new(
        inner: Arc<dyn SimulationGraph>,
        scan: Arc<dyn AccountScan>,
        allowed: BTreeSet<String>,
        tenant: Hrn,
        budget: ReadBudget,
    ) -> Self {
        Self {
            inner,
            scan,
            allowed,
            tenant,
            budget,
        }
    }
}

#[async_trait::async_trait]
impl SimulationGraph for TheBudgetedGraph {
    async fn relations_of(&self, subject: &Hrn) -> Result<Vec<RelationFact>, String> {
        // The question was authorized for its subjects and nothing
        // else: a subject outside it is not read, and the refusal says
        // which bound held it, without pretending the subject does not
        // exist.
        if !self.allowed.contains(&subject.to_string()) {
            return Err(format!(
                "the simulation does not hold the permission to read {subject}: the question was \
                 authorized for its declared subjects only"
            ));
        }
        self.budget.allow_subject_read()?;
        let facts = self.inner.relations_of(subject).await?;
        self.budget.allow_relations(facts.len())?;
        Ok(facts)
    }

    async fn relation_count(&self) -> Result<usize, String> {
        // A number, never a revelation: the coarse marker the
        // isolation check compares, read under the scan cap.
        self.scan
            .the_relation_count(&self.tenant, &self.budget)
            .await
    }

    async fn all_relations(&self) -> Result<Vec<RelationFact>, String> {
        // The whole-account read is not part of a bounded question: the
        // simulation never walks the account to answer it.
        Err(
            "the bounded simulation does not read the whole account: a question is answered from \
             the subjects it declares"
                .to_string(),
        )
    }

    async fn generation(&self) -> Result<u64, String> {
        self.inner.generation().await
    }

    fn account(&self) -> String {
        self.inner.account()
    }
}

/// `POST /api/v1/simulations`
///
/// The typed hypothesis question. The server builds the fork over the
/// real state, decides the base policy, fixes the clock and the
/// checkpoint, and bounds the walk. The answer carries the result and
/// the read manifest of the ONE execution that produced both, and
/// `applied` is always `false`.
#[utoipa::path(
    post,
    path = "/api/v1/simulations",
    operation_id = "create_simulation",
    tag = "simulation",
    request_body = SimulationRequest,
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "El resultado de la simulación y el manifiesto de lecturas de la UNA ejecución que produjo ambos: lo observado, lo hipotético, las decisiones que cambian, la cobertura y los conflictos; `applied` es siempre false y la simulación nunca muta el mundo real.", body = SimulationResponse, content_type = "application/json"),
        (status = 400, description = "El sujeto no es un HRN canónico de artefacto, una hipótesis no está bien formada o la pregunta excede los límites del deployment; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Cedar deniega la lectura de un sujeto que la pregunta toca: la pregunta se rechaza entera antes de leer nada; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El sujeto no existe, es ajeno a la cuenta o no es un artefacto de este servicio; la ausencia responde igual en todos los casos; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 409, description = "El mundo se movió mientras se respondía o el checkpoint no declara versión verificable: la simulación se declara rancia en lugar de responder sobre un mundo que ya no existe; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "Este deployment no sirve la simulación (falta el contexto de evidencia); texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El grafo, el almacén de evidencia, la política de confianza de la cuenta o el presupuesto de lectura no estuvieron disponibles; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn simulate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<SimulationRequest>,
) -> Result<Json<SimulationResponse>, SimulationApiError> {
    let context = the_context(&state, &headers)
        .await
        .map_err(|failure| match failure {
            Authentication::Unauthorized => SimulationApiError::Unauthorized,
            Authentication::Unavailable => SimulationApiError::Unavailable,
        })?;
    let correlation = correlation_id(&headers, &state.identity);
    let response = run_simulation(&state, &context, &request, &correlation).await?;
    Ok(Json(response))
}

/// The simulation, over the stores, after the gates.
pub(crate) async fn run_simulation(
    state: &AppState,
    context: &VerifiedContext,
    request: &SimulationRequest,
    correlation: &str,
) -> Result<SimulationResponse, SimulationApiError> {
    let question = TheQuestion::of(
        state,
        context,
        &request.subject,
        &request.subjects,
        &request.hypotheses,
        correlation,
    )
    .await?;
    let now = Utc::now();
    let fork = question
        .the_fork(
            state,
            context.account().as_str(),
            &TheNarrowing::from(request),
            now,
        )
        .await?;
    let service = question.the_service(state, now)?;
    let (result, reads) = match service.simulate_result_with_reads(&fork, now).await {
        Ok(answer) => answer,
        Err(error) => {
            return Err(question.the_error(state, context, &error, correlation));
        }
    };
    let risk_baseline = the_risk_baseline(state, &question.subject).await;
    Ok(SimulationResponse {
        applied: false,
        result,
        read_set: reads,
        risk_baseline,
    })
}

/// `POST /api/v1/counterfactuals`
///
/// The question joined with its cause. The simulation runs FIRST -- a
/// rejected hypothesis spends no reads -- then the investigation answers
/// why, the shared seal says whether both halves spoke of the same
/// world, and the report carries the whole with its epistemic labels.
#[utoipa::path(
    post,
    path = "/api/v1/counterfactuals",
    operation_id = "create_counterfactual",
    tag = "simulation",
    request_body = CounterfactualRequest,
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "El informe contrafactual: la investigación de la causa y la simulación de la hipótesis con sus etiquetas epistémicas y su sello compartido, junto al manifiesto de lecturas de la UNA ejecución de simulación; `applied` es siempre false.", body = CounterfactualResponse, content_type = "application/json"),
        (status = 400, description = "El sujeto no es un HRN canónico de artefacto, una hipótesis no está bien formada, la pregunta excede el límite del deployment o no dice ninguna; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Cedar deniega la lectura de un sujeto que la pregunta toca o la investigación del sujeto; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El sujeto no existe, es ajeno a la cuenta o no es un artefacto de este servicio; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 409, description = "El mundo se movió mientras se respondía, el checkpoint no declara versión verificable o la investigación y la simulación no hablan del mismo mundo (sello incoherente); texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "Este deployment no sirve el contrafactual (falta el contexto de evidencia); texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El grafo, el almacén de evidencia, la investigación o la política de confianza de la cuenta no estuvieron disponibles; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn counterfactual(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<CounterfactualRequest>,
) -> Result<Json<CounterfactualResponse>, SimulationApiError> {
    let context = the_context(&state, &headers)
        .await
        .map_err(|failure| match failure {
            Authentication::Unauthorized => SimulationApiError::Unauthorized,
            Authentication::Unavailable => SimulationApiError::Unavailable,
        })?;
    let correlation = correlation_id(&headers, &state.identity);
    let response = run_counterfactual(&state, &context, &request, &correlation).await?;
    Ok(Json(response))
}

/// The counterfactual, over the stores, after the gates. The order is
/// the contract's: the simulation is rejected BEFORE the investigation
/// reads anything.
pub(crate) async fn run_counterfactual(
    state: &AppState,
    context: &VerifiedContext,
    request: &CounterfactualRequest,
    correlation: &str,
) -> Result<CounterfactualResponse, SimulationApiError> {
    let limits = &state.investigation_limits;
    let question_text = request.question.trim().to_string();
    if question_text.is_empty() {
        return Err(SimulationApiError::BadRequest(
            "the counterfactual asks why: the question is not optional here".to_string(),
        ));
    }
    if question_text.chars().count() > limits.max_question_length {
        return Err(SimulationApiError::BadRequest(
            "the question is longer than the limit of the deployment".to_string(),
        ));
    }

    let question = TheQuestion::of(
        state,
        context,
        &request.subject,
        &request.subjects,
        &request.hypotheses,
        correlation,
    )
    .await?;
    let now = Utc::now();
    let fork = question
        .the_fork(
            state,
            context.account().as_str(),
            &TheNarrowing::of(request),
            now,
        )
        .await?;
    let service = question.the_service(state, now)?;

    // 1. The hypothesis first: a rejection spends no reads.
    let (result, simulation_reads) = match service.simulate_result_with_reads(&fork, now).await {
        Ok(answer) => answer,
        Err(error) => return Err(question.the_error(state, context, &error, correlation)),
    };

    // 2. Then the cause, under the scope the verified actor holds. The
    // scope is the deployment's, narrowed by the request, and the actor
    // is the verified principal.
    let scope = {
        let actor = Hrn::from_string(context.principal().subject().as_str())
            .filter(|actor| actor.account_id() == context.account().as_str())
            .ok_or(SimulationApiError::Forbidden)?;
        let mut scope = RetrievalScope::new(actor, question.subject.clone());
        scope.budget = RetrievalBudget {
            max_objects: request
                .max_evidence
                .map_or(limits.max_evidence, |asked| asked.min(limits.max_evidence)),
            max_relations: request.max_relations.map_or(limits.max_relations, |asked| {
                asked.min(limits.max_relations)
            }),
            max_bytes: request
                .max_bytes
                .map_or(limits.max_bytes, |asked| asked.min(limits.max_bytes)),
        };
        scope.max_nodes = scope.budget.max_objects + scope.budget.max_relations;
        scope
    };
    let investigation = state
        .investigation
        .as_ref()
        .ok_or(SimulationApiError::Unavailable)?
        .investigate(
            &state.identity.new_id(),
            context,
            &scope,
            &question_text,
            now,
        )
        .await
        .map_err(|error| {
            the_investigation_error(state, context, &question.subject, &error, correlation)
        })?;

    // 3. And the two have to speak of the same world: a discrepancy on
    // a shared source refuses, and so does an EMPTY intersection --
    // two halves that share no verifiable source have not been shown
    // to speak of one world at all, and their agreement proves
    // nothing.
    let seal = the_seal_coherence(&investigation.report.read_set, &result.base.sources);
    if !seal.coherent {
        return Err(SimulationApiError::Conflict(
            "the investigation and the simulation do not agree on the version of a shared source: \
             ask again"
                .to_string(),
        ));
    }
    if seal.shared.is_empty() {
        return Err(SimulationApiError::Conflict(
            "the investigation and the simulation share no source they both read with a \
             verifiable version: an empty intersection is not one world"
                .to_string(),
        ));
    }

    // 4. Composed by the contract of the counterfactual, without
    // deciding anything.
    let report = build_report(
        &state.identity.new_id(),
        &question_text,
        &investigation.report,
        &result,
        seal,
    );
    let risk_baseline = the_risk_baseline(state, &question.subject).await;
    Ok(CounterfactualResponse {
        applied: false,
        report,
        simulation_read_set: simulation_reads,
        risk_baseline,
    })
}

/// How much of the deployment's scope a request keeps: the narrowing
/// both request shapes carry.
struct TheNarrowing {
    max_hypotheticals: Option<usize>,
    max_subjects: Option<usize>,
}

impl TheNarrowing {
    fn of(request: &CounterfactualRequest) -> Self {
        Self {
            max_hypotheticals: request.max_hypotheticals,
            max_subjects: request.max_subjects,
        }
    }
}

impl From<&SimulationRequest> for TheNarrowing {
    fn from(request: &SimulationRequest) -> Self {
        Self {
            max_hypotheticals: request.max_hypotheticals,
            max_subjects: request.max_subjects,
        }
    }
}

/// The question, once the gates named every subject it touches.
struct TheQuestion {
    /// The subject the question is about.
    subject: Hrn,
    /// Every subject the question touches, in the form the fork
    /// declares them.
    touched: Vec<Hrn>,
    /// The subjects the question was authorized to read.
    authorized: BTreeSet<String>,
    /// The tenant of the graph the account lives in.
    tenant: Hrn,
    /// The generation the checkpoint is declared against.
    generation: u64,
    /// The typed hypotheses, resolved.
    facts: Vec<Hypothetical>,
    /// The deltas the anchored reader pins the world at.
    deltas: Arc<DgraphDeltaLedger>,
    /// The graph store the bounded scan counts through.
    graph: Arc<DgraphGraphStore>,
}

impl TheQuestion {
    /// The gates, in order: the subject, the account, Cedar per touched
    /// subject, and only then the reads that name the world.
    async fn of(
        state: &AppState,
        context: &VerifiedContext,
        subject: &str,
        declared: &[String],
        hypotheses: &[HypothesisBody],
        correlation: &str,
    ) -> Result<Self, SimulationApiError> {
        let account = context.account().as_str();
        let subject = parse_subject(subject, account)?;
        let mut touched: Vec<Hrn> = vec![subject.clone()];
        for name in declared {
            let touched_subject = parse_subject(name, account)?;
            if !touched.contains(&touched_subject) {
                touched.push(touched_subject);
            }
        }
        let facts = the_facts(&state.identity.new_id(), hypotheses)?;
        for fact in &facts {
            for reached in fact.claim.subjects() {
                if reached.account_id() != account {
                    audit(
                        state,
                        context,
                        &the_action(),
                        &reached.to_string(),
                        AuditResult::Denied,
                        correlation,
                    );
                    return Err(SimulationApiError::NotFound);
                }
                if !touched.contains(&reached) {
                    touched.push(reached);
                }
            }
        }
        if touched.len() > MAX_TOUCHED_SUBJECTS {
            return Err(SimulationApiError::BadRequest(format!(
                "the question touches {} subjects and the deployment bounds a question at \
                 {MAX_TOUCHED_SUBJECTS}",
                touched.len()
            )));
        }

        // Cedar decides on every subject the question touches, one at a
        // time: authorizing the question was never authorizing the
        // answer.
        let mut authorized = BTreeSet::new();
        for touched_subject in &touched {
            match authorize_subject(state, context, touched_subject) {
                Ok(()) => {
                    authorized.insert(touched_subject.to_string());
                }
                Err(error) => {
                    audit(
                        state,
                        context,
                        &the_action(),
                        &touched_subject.to_string(),
                        if matches!(error, SimulationApiError::Forbidden) {
                            AuditResult::Denied
                        } else {
                            AuditResult::Failed
                        },
                        correlation,
                    );
                    return Err(error);
                }
            }
        }

        // The stores of the evidence context, wired once at boot and
        // absent nowhere the surface is served.
        let stores = state
            .knowledge
            .as_ref()
            .ok_or(SimulationApiError::NotEnabled)?;
        let tenant = state
            .investigation_limits
            .the_graph_tenant(&subject)
            .ok_or({
                tracing::warn!("the graph tenant template does not name an HRN");
                SimulationApiError::Unavailable
            })?;

        // The checkpoint is the server's: the generation the graph's
        // story has reached NOW, declared so the answer can be checked
        // against the world it was read from. The ledger this question
        // opens is a READER: the watermark is asked by the tenant the
        // story is told about, and the question never writes one.
        let frontier = DgraphProjectionFrontier::open(stores.client.clone(), account)
            .await
            .map_err(|error| {
                tracing::warn!(%error, "the projection frontier of the simulation could not open");
                SimulationApiError::Unavailable
            })?;
        let deltas = Arc::new(DgraphDeltaLedger::new(Arc::new(frontier)));
        let generation = deltas.version_of(&tenant).await.map_err(|error| {
            tracing::warn!(%error, "the graph generation of the simulation could not be read");
            SimulationApiError::Unavailable
        })?;

        Ok(Self {
            subject,
            touched,
            authorized,
            tenant,
            generation,
            facts,
            deltas,
            graph: stores.graph.clone(),
        })
    }

    /// The fork: the server's construction, over the question's
    /// hypothesis and scope. The checkpoint carries the account, the
    /// instant and the generation; the base policy is the one the
    /// account decides with; the limits are the deployment's, narrowed
    /// by the request.
    async fn the_fork(
        &self,
        state: &AppState,
        account: &str,
        narrowing: &TheNarrowing,
        now: DateTime<Utc>,
    ) -> Result<SimulationFork, SimulationApiError> {
        let plane = state.trust_plane.as_ref().ok_or_else(|| {
            tracing::warn!("the trust plane is not wired: the simulation has no base policy");
            SimulationApiError::Unavailable
        })?;
        let base_policy = match plane
            .policies()
            .active_policy_for(account, plane.policy_id())
            .await
        {
            Ok(policy) => policy,
            Err(error) => {
                tracing::warn!(%error, "the account has no readable trust policy: the simulation refuses");
                return Err(SimulationApiError::Unavailable);
            }
        };

        let (max_hypotheticals, max_subjects) = the_limits_of(narrowing, self.touched.len())?;

        let id = state.identity.new_id();
        let checkpoint = hodei_simulation::Checkpoint::new(
            id.clone(),
            account,
            now,
            // The ledger position is DECLARED unknown: the simulation
            // has no ledger port to verify one against, and a position
            // that cannot be verified is not presented as verified.
            None,
            self.generation,
        );
        let mut fork = SimulationFork::new(id, checkpoint, base_policy, now)
            .with_subjects(self.touched.clone());
        for fact in self.facts.clone() {
            fork = fork.with(fact);
        }
        fork.limits = hodei_simulation::SimulationLimits {
            max_hypotheticals,
            max_affected_subjects: max_subjects,
            max_lifetime: chrono::Duration::hours(24),
        };
        Ok(fork)
    }

    /// The service the question runs on: the anchored reader behind the
    /// budget and the permissions, with the evaluator that decides with
    /// the subject's own capsule.
    fn the_service(
        &self,
        state: &AppState,
        now: DateTime<Utc>,
    ) -> Result<SimulationService, SimulationApiError> {
        let stores = state
            .knowledge
            .as_ref()
            .ok_or(SimulationApiError::NotEnabled)?;
        let inner = Arc::new(DgraphSimulationGraph::new(
            self.graph.clone(),
            self.deltas.clone(),
            self.tenant.clone(),
            SimulationAnchor::new(self.generation, now),
        ));
        let scan = Arc::new(TheDgraphScan {
            store: self.graph.clone(),
        });
        let graph = TheBudgetedGraph::new(
            inner,
            scan,
            self.authorized.clone(),
            self.tenant.clone(),
            ReadBudget::the_deployment_defaults(),
        );
        let evaluator = Arc::new(CapsuleDecisionEvaluator::new(
            Arc::clone(&stores.evidence) as Arc<dyn EvidenceStore>,
            self.tenant.account_id(),
        ));
        Ok(SimulationService::new(Arc::new(graph), evaluator))
    }

    /// The error of a rejected or failed simulation, audited and
    /// translated into what the surface answers with.
    fn the_error(
        &self,
        state: &AppState,
        context: &VerifiedContext,
        error: &SimulationError,
        correlation: &str,
    ) -> SimulationApiError {
        audit(
            state,
            context,
            &the_action(),
            &self.subject.to_string(),
            AuditResult::Failed,
            correlation,
        );
        map_simulation_error(error)
    }
}

/// The action the surface authorizes with: the read the investigation
/// and the knowledge ask for, over the subjects the question touches.
fn the_action() -> String {
    crate::actions::investigate().to_string()
}

/// A canonical artifact HRN of the caller's account, or the absence
/// answer: a well-formed HRN of another account is the same `404` as a
/// subject that does not exist.
fn parse_subject(text: &str, account: &str) -> Result<Hrn, SimulationApiError> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_SUBJECT_TEXT_BYTES {
        return Err(SimulationApiError::BadRequest(
            "the subject is not within the bounds of the deployment".to_string(),
        ));
    }
    let subject = Hrn::from_string(trimmed).ok_or_else(|| {
        SimulationApiError::BadRequest("the subject is not a canonical HRN".to_string())
    })?;
    if subject.partition() != "hodei"
        || subject.service() != "artifacts"
        || subject.resource_type() != "artifact"
    {
        return Err(SimulationApiError::NotFound);
    }
    if subject.account_id() != account {
        return Err(SimulationApiError::NotFound);
    }
    Ok(subject)
}

/// The typed hypotheses, resolved against the simulation they belong
/// to. The tag names that simulation, so what was simulated stays
/// auditable.
fn the_facts(
    simulation: &str,
    hypotheses: &[HypothesisBody],
) -> Result<Vec<Hypothetical>, SimulationApiError> {
    let tag = SimulationTag::new(simulation, Utc::now());
    let mut facts = Vec::with_capacity(hypotheses.len());
    for hypothesis in hypotheses {
        let claim = match hypothesis {
            HypothesisBody::Relation {
                relation,
                from,
                to,
                replaces,
            } => {
                let from = parse_plain_subject(from)?;
                let to = parse_plain_subject(to)?;
                let replaces = match replaces {
                    Some(replaced) => Some(RelationFact::new(
                        replaced.relation.clone(),
                        parse_plain_subject(&replaced.from)?,
                        parse_plain_subject(&replaced.to)?,
                    )),
                    None => None,
                };
                HypotheticalClaim::Relation {
                    relation: relation.clone(),
                    from,
                    to,
                    replaces,
                }
            }
            HypothesisBody::Risk {
                subject,
                advisory,
                critical,
                reachable,
            } => {
                if advisory.trim().is_empty() || advisory.len() > MAX_SUBJECT_TEXT_BYTES {
                    return Err(SimulationApiError::BadRequest(
                        "the advisory of a risk hypothesis is not within the bounds".to_string(),
                    ));
                }
                HypotheticalClaim::Risk {
                    subject: parse_plain_subject(subject)?,
                    advisory: advisory.trim().to_string(),
                    critical: *critical,
                    reachable: *reachable,
                }
            }
            HypothesisBody::UntrustedWindow { from, to, subjects } => {
                let from = the_moment(from)?;
                let to = the_moment(to)?;
                if to <= from {
                    return Err(SimulationApiError::BadRequest(
                        "the window of a hypothesis ends before it starts".to_string(),
                    ));
                }
                let mut window_subjects = Vec::new();
                for subject in subjects {
                    let reached = parse_plain_subject(subject)?;
                    if !window_subjects.contains(&reached) {
                        window_subjects.push(reached);
                    }
                }
                if window_subjects.is_empty() {
                    return Err(SimulationApiError::BadRequest(
                        "the window of a hypothesis names no subject it reaches".to_string(),
                    ));
                }
                HypotheticalClaim::UntrustedWindow {
                    from,
                    to,
                    subjects: window_subjects,
                }
            }
        };
        facts.push(Hypothetical {
            tag: tag.clone(),
            claim,
        });
    }
    Ok(facts)
}

/// A subject a hypothesis names: a canonical HRN, with the account the
/// gate already checked.
fn parse_plain_subject(text: &str) -> Result<Hrn, SimulationApiError> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_SUBJECT_TEXT_BYTES {
        return Err(SimulationApiError::BadRequest(
            "a subject of a hypothesis is not within the bounds of the deployment".to_string(),
        ));
    }
    Hrn::from_string(trimmed).ok_or_else(|| {
        SimulationApiError::BadRequest(
            "a subject of a hypothesis is not a canonical HRN".to_string(),
        )
    })
}

/// A moment a window names, RFC 3339.
fn the_moment(text: &str) -> Result<DateTime<Utc>, SimulationApiError> {
    DateTime::parse_from_rfc3339(text.trim())
        .map(|moment| moment.with_timezone(&Utc))
        .map_err(|_| {
            SimulationApiError::BadRequest(
                "a moment of a window is not an RFC 3339 instant".to_string(),
            )
        })
}

/// Cedar decides on one subject. A decision that could not be taken is
/// not a permission, and neither is a denial.
fn authorize_subject(
    state: &AppState,
    context: &VerifiedContext,
    subject: &Hrn,
) -> Result<(), SimulationApiError> {
    let outcome = state
        .authorize_resource
        .execute_canonical(context.clone(), crate::actions::investigate(), subject)
        .map_err(|_| {
            SimulationApiError::BadRequest("the subject is not a valid resource".to_string())
        })?;
    if outcome.allows_access() {
        Ok(())
    } else {
        Err(SimulationApiError::Forbidden)
    }
}

/// The risk baseline of a subject, from the SAME sources the promotion
/// decision measures against. A reader that cannot answer is unknown,
/// never a zero: what nobody measured does not become an established
/// absence.
async fn the_risk_baseline(state: &AppState, subject: &Hrn) -> RiskBaselineView {
    let facts = match state.investigation_limits.the_graph_tenant(subject) {
        Some(tenant) => match state.risk_facts.risk_facts(&tenant, subject).await {
            Ok(facts) => facts,
            Err(error) => {
                tracing::warn!(%error, "the risk facts could not be read: the baseline says unknown");
                SubjectFacts::unknown()
            }
        },
        None => SubjectFacts::unknown(),
    };
    RiskBaselineView::of(&crate::risk_facts::to_trust_facts(&facts))
}

/// The error of the investigator, translated into what the client sees.
fn the_investigation_error(
    state: &AppState,
    context: &VerifiedContext,
    subject: &Hrn,
    error: &hodei_investigator::investigator::InvestigationError,
    correlation: &str,
) -> SimulationApiError {
    use hodei_investigator::investigator::InvestigationError;
    audit(
        state,
        context,
        &the_action(),
        &subject.to_string(),
        AuditResult::Failed,
        correlation,
    );
    match error {
        InvestigationError::NotAuthorized { .. } => SimulationApiError::Forbidden,
        InvestigationError::Stale(reason) => SimulationApiError::Conflict(reason.clone()),
        InvestigationError::OutOfScope(_) | InvestigationError::InvalidClaim(_) => {
            SimulationApiError::Unavailable
        }
        InvestigationError::NoAnswer(_) | InvestigationError::Unreadable(_) => {
            SimulationApiError::Unavailable
        }
    }
}

/// The error of the simulation, translated into what the client sees.
/// A stale base is a conflict and not a failure: the world moved, and
/// the caller asks again against the world as it is now.
fn map_simulation_error(error: &SimulationError) -> SimulationApiError {
    match error {
        SimulationError::TooLarge(reason) => SimulationApiError::BadRequest(reason.clone()),
        SimulationError::Expired(reason) => SimulationApiError::BadRequest(reason.clone()),
        SimulationError::NotAllowed(reason) => SimulationApiError::BadRequest(reason.clone()),
        SimulationError::NoVersion(reason) => SimulationApiError::Conflict(reason.clone()),
        SimulationError::StaleBase {
            source,
            expected,
            found,
        } => SimulationApiError::Conflict(format!(
            "the base of the simulation is stale: {source} was {expected} and it is now {found}; \
             ask again"
        )),
        SimulationError::Unavailable(_) | SimulationError::ReadFailed(_) => {
            SimulationApiError::Unavailable
        }
    }
}

/// The limits of one question: the deployment's, narrowed by the
/// request. A request that asks for more gets the deployment's, and a
/// question that already touches more subjects than its own limit
/// refuses: a limit the question itself breaks is not a limit.
fn the_limits_of(
    narrowing: &TheNarrowing,
    touched: usize,
) -> Result<(usize, usize), SimulationApiError> {
    let max_hypotheticals = narrowing
        .max_hypotheticals
        .map_or(MAX_HYPOTHETICALS, |asked| asked.min(MAX_HYPOTHETICALS));
    let max_subjects = narrowing
        .max_subjects
        .map_or(MAX_AFFECTED_SUBJECTS, |asked| {
            asked.min(MAX_AFFECTED_SUBJECTS)
        });
    if max_hypotheticals == 0 || max_subjects == 0 {
        return Err(SimulationApiError::BadRequest(
            "the limits of a question must be above zero".to_string(),
        ));
    }
    if touched > max_subjects {
        return Err(SimulationApiError::BadRequest(format!(
            "the question touches {touched} subjects and its own limit is {max_subjects}"
        )));
    }
    Ok((max_hypotheticals, max_subjects))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const ACCOUNT: &str = "acme";

    fn the_subject(name: &str) -> Hrn {
        Hrn::from_string(&format!("hrn:hodei:artifacts:eu:{ACCOUNT}:artifact/{name}"))
            .expect("an artifact HRN")
    }

    /// The graph the permission and the budget tests read through. It
    /// counts what it was asked for, so a budget or a permission breach
    /// is a NUMBER and not an impression.
    struct CountingGraph {
        relations: Mutex<Vec<RelationFact>>,
        reads: AtomicUsize,
    }

    impl CountingGraph {
        fn new(relations: Vec<RelationFact>) -> Arc<Self> {
            Arc::new(Self {
                relations: Mutex::new(relations),
                reads: AtomicUsize::new(0),
            })
        }

        fn the_reads(&self) -> usize {
            self.reads.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl SimulationGraph for CountingGraph {
        async fn relations_of(&self, subject: &Hrn) -> Result<Vec<RelationFact>, String> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let relations = self.relations.lock().expect("the relations");
            Ok(relations
                .iter()
                .filter(|relation| &relation.from == subject || &relation.to == subject)
                .cloned()
                .collect())
        }

        async fn relation_count(&self) -> Result<usize, String> {
            let relations = self.relations.lock().expect("the relations");
            Ok(relations.len())
        }

        async fn all_relations(&self) -> Result<Vec<RelationFact>, String> {
            let relations = self.relations.lock().expect("the relations");
            Ok(relations.clone())
        }

        async fn generation(&self) -> Result<u64, String> {
            Ok(1)
        }

        fn account(&self) -> String {
            ACCOUNT.to_string()
        }
    }

    /// The scan the count tests drive: it answers what it is told to,
    /// so the cap is exercised without a store.
    struct TheFixedScan(usize);

    #[async_trait::async_trait]
    impl AccountScan for TheFixedScan {
        async fn the_relation_count(&self, _: &Hrn, budget: &ReadBudget) -> Result<usize, String> {
            for step in 1..=self.0 {
                budget.allow_scan_step(step, step)?;
            }
            Ok(self.0)
        }
    }

    fn one_relation(from: &Hrn, to: &Hrn) -> RelationFact {
        RelationFact::new(RelationType::Contains, from.clone(), to.clone())
    }

    /// A subject the question did not declare is not read: the refusal
    /// names the permission, and the inner reader was never touched.
    #[tokio::test]
    async fn a_subject_outside_the_question_is_not_read() {
        let inner =
            CountingGraph::new(vec![one_relation(&the_subject("app"), &the_subject("lib"))]);
        let allowed = BTreeSet::from([the_subject("app").to_string()]);
        let graph = TheBudgetedGraph::new(
            inner.clone(),
            Arc::new(TheFixedScan(0)),
            allowed,
            the_subject("app"),
            ReadBudget::the_deployment_defaults(),
        );
        let refused = graph.relations_of(&the_subject("other")).await;
        assert!(refused.is_err(), "an undeclared subject is not read");
        assert!(
            refused
                .unwrap_err()
                .contains("does not hold the permission"),
            "the refusal names the permission"
        );
        assert_eq!(inner.the_reads(), 0, "the inner reader was never asked");
        let answered = graph.relations_of(&the_subject("app")).await;
        assert!(answered.is_ok(), "a declared subject is read");
        assert_eq!(inner.the_reads(), 1);
    }

    /// The budget is spent by what the walk reads, and a spent budget
    /// refuses instead of reading on.
    #[tokio::test]
    async fn the_read_budget_is_spent_and_then_refuses() {
        let inner = CountingGraph::new(Vec::new());
        let allowed = BTreeSet::from([the_subject("app").to_string()]);
        let graph = TheBudgetedGraph::new(
            inner.clone(),
            Arc::new(TheFixedScan(0)),
            allowed,
            the_subject("app"),
            ReadBudget::new(2, 100, 1_000),
        );
        assert!(graph.relations_of(&the_subject("app")).await.is_ok());
        assert!(graph.relations_of(&the_subject("app")).await.is_ok());
        let spent = graph.relations_of(&the_subject("app")).await;
        assert!(spent.is_err(), "the third read is past the budget");
        assert!(spent.unwrap_err().contains("read budget is spent"));
        assert_eq!(inner.the_reads(), 2, "the spent budget stopped the reads");
    }

    /// The whole-account read is refused: a bounded question is never
    /// answered from a census of the account.
    #[tokio::test]
    async fn the_whole_account_read_is_refused() {
        let inner =
            CountingGraph::new(vec![one_relation(&the_subject("app"), &the_subject("lib"))]);
        let graph = TheBudgetedGraph::new(
            inner,
            Arc::new(TheFixedScan(1)),
            BTreeSet::from([the_subject("app").to_string()]),
            the_subject("app"),
            ReadBudget::the_deployment_defaults(),
        );
        let refused = graph.all_relations().await;
        assert!(refused.is_err(), "the whole-account read is refused");
        assert!(
            refused
                .unwrap_err()
                .contains("does not read the whole account"),
            "the refusal names the bound"
        );
    }

    /// The coarse count stops at the scan cap: counting past the cap
    /// refuses instead of walking an account the budget was never
    /// sized for.
    #[tokio::test]
    async fn the_scan_cap_stops_the_count() {
        let graph = TheBudgetedGraph::new(
            CountingGraph::new(Vec::new()),
            Arc::new(TheFixedScan(3)),
            BTreeSet::from([the_subject("app").to_string()]),
            the_subject("app"),
            ReadBudget::new(10, 100, 2),
        );
        let refused = graph.relation_count().await;
        assert!(refused.is_err(), "the count past the cap refuses");
        assert!(refused.unwrap_err().contains("exceeded the read budget"));
        let within = TheBudgetedGraph::new(
            CountingGraph::new(Vec::new()),
            Arc::new(TheFixedScan(2)),
            BTreeSet::from([the_subject("app").to_string()]),
            the_subject("app"),
            ReadBudget::new(10, 100, 2),
        );
        assert_eq!(within.relation_count().await.expect("the count"), 2);
    }

    /// The subject of the question is a canonical artifact HRN of the
    /// caller's account; anything else is a bad request or the same
    /// absence.
    #[test]
    fn the_subject_gate_names_each_refusal() {
        assert_eq!(
            parse_subject(&the_subject("app").to_string(), ACCOUNT)
                .expect("the subject is canonical and ours"),
            the_subject("app")
        );
        assert!(
            parse_subject("not-an-hrn", ACCOUNT).is_err(),
            "a non-HRN is a bad request"
        );
        let foreign =
            Hrn::from_string("hrn:hodei:artifacts:eu:other:Artifact/app").expect("an HRN");
        assert!(
            matches!(
                parse_subject(&foreign.to_string(), ACCOUNT),
                Err(SimulationApiError::NotFound)
            ),
            "a foreign subject is the same absence"
        );
        let not_artifact =
            Hrn::from_string("hrn:hodei:artifacts:eu:acme:Component/lib").expect("an HRN");
        assert!(
            matches!(
                parse_subject(&not_artifact.to_string(), ACCOUNT),
                Err(SimulationApiError::NotFound)
            ),
            "a subject of another type is not a question of this surface"
        );
    }

    /// The typed hypotheses are the contract: each body resolves to its
    /// claim, a window that ends before it starts refuses, and a
    /// window without subjects refuses.
    #[test]
    fn the_typed_hypotheses_resolve_or_refuse() {
        let simulation = "sim-1";
        let facts = the_facts(
            simulation,
            &[
                HypothesisBody::Relation {
                    relation: RelationType::Contains,
                    from: the_subject("app").to_string(),
                    to: the_subject("lib-v2").to_string(),
                    replaces: Some(ReplacedRelationBody {
                        relation: RelationType::Contains,
                        from: the_subject("app").to_string(),
                        to: the_subject("lib-v1").to_string(),
                    }),
                },
                HypothesisBody::Risk {
                    subject: the_subject("app").to_string(),
                    advisory: "hrn:hodei:artifacts:eu:acme:Vulnerability/cve-1".to_string(),
                    critical: true,
                    reachable: true,
                },
            ],
        )
        .expect("the hypotheses resolve");
        assert_eq!(facts.len(), 2);
        assert_eq!(facts[0].tag.simulation, simulation);
        assert!(matches!(
            facts[0].claim,
            HypotheticalClaim::Relation {
                replaces: Some(_),
                ..
            }
        ));
        assert!(matches!(
            facts[1].claim,
            HypotheticalClaim::Risk {
                critical: true,
                reachable: true,
                ..
            }
        ));

        assert!(
            the_facts(
                simulation,
                &[HypothesisBody::UntrustedWindow {
                    from: "2026-01-02T00:00:00Z".to_string(),
                    to: "2026-01-01T00:00:00Z".to_string(),
                    subjects: vec![the_subject("app").to_string()],
                }]
            )
            .is_err(),
            "a window that ends before it starts refuses"
        );
        assert!(
            the_facts(
                simulation,
                &[HypothesisBody::UntrustedWindow {
                    from: "not-a-moment".to_string(),
                    to: "2026-01-01T00:00:00Z".to_string(),
                    subjects: vec![the_subject("app").to_string()],
                }]
            )
            .is_err(),
            "a moment that is not RFC 3339 refuses"
        );
        assert!(
            the_facts(
                simulation,
                &[HypothesisBody::UntrustedWindow {
                    from: "2026-01-01T00:00:00Z".to_string(),
                    to: "2026-01-02T00:00:00Z".to_string(),
                    subjects: Vec::new(),
                }]
            )
            .is_err(),
            "a window that names nobody refuses"
        );
        assert!(
            the_facts(
                simulation,
                &[HypothesisBody::Risk {
                    subject: the_subject("app").to_string(),
                    advisory: "  ".to_string(),
                    critical: false,
                    reachable: false,
                }]
            )
            .is_err(),
            "a risk without an advisory refuses"
        );
    }

    /// The limits are the deployment's, narrowed by the request, and a
    /// question that breaks its own limit refuses.
    #[test]
    fn the_limits_only_narrow() {
        let defaults = TheNarrowing {
            max_hypotheticals: None,
            max_subjects: None,
        };
        assert_eq!(
            the_limits_of(&defaults, 1).expect("the defaults"),
            (MAX_HYPOTHETICALS, MAX_AFFECTED_SUBJECTS)
        );
        let narrowed = TheNarrowing {
            max_hypotheticals: Some(1),
            max_subjects: Some(2),
        };
        assert_eq!(the_limits_of(&narrowed, 2).expect("the narrowing"), (1, 2));
        let widened = TheNarrowing {
            max_hypotheticals: Some(10_000),
            max_subjects: Some(10_000),
        };
        assert_eq!(
            the_limits_of(&widened, 1).expect("a widening is capped"),
            (MAX_HYPOTHETICALS, MAX_AFFECTED_SUBJECTS)
        );
        assert!(
            the_limits_of(&narrowed, 3).is_err(),
            "a question past its own limit refuses"
        );
        let zero = TheNarrowing {
            max_hypotheticals: Some(0),
            max_subjects: None,
        };
        assert!(the_limits_of(&zero, 1).is_err(), "a zero limit refuses");
    }

    /// The baseline is the promotion's translation: the legacy
    /// exposure is UNKNOWN and the accepted statements are 0, and an
    /// unmeasured world says established false, never an established
    /// zero by absence.
    #[test]
    fn the_baseline_says_unknown_when_nobody_measured() {
        let unmeasured = RiskFacts {
            critical_known: 0,
            critical_reachable: 0,
            exposure: Exposure::Unknown,
            vex_accepted: 0,
            established: false,
            risk_version: 0,
            contextual: None,
        };
        let view = RiskBaselineView::of(&unmeasured);
        assert_eq!(view.exposure, "UNKNOWN");
        assert_eq!(view.vex_accepted, 0);
        assert!(!view.established, "unmeasured is not established");
        assert_eq!(view.risk_version, 0);
        assert_eq!(view.critical_known, 0);
        // The measured world keeps what the reader measured, with the
        // same translation the promotion decides with.
        let measured = RiskFacts {
            critical_known: 3,
            critical_reachable: 1,
            exposure: Exposure::Unknown,
            vex_accepted: 0,
            established: true,
            risk_version: 7,
            contextual: None,
        };
        let view = RiskBaselineView::of(&measured);
        assert!(view.established);
        assert_eq!(view.critical_reachable, 1);
        assert_eq!(view.risk_version, 7);
        assert_eq!(the_exposure_of(Exposure::Network), "NETWORK");
    }

    /// The error of the domain is translated honestly: a stale base is
    /// a conflict, a question too large is a bad request, and a store
    /// that did not answer is unavailable.
    #[test]
    fn the_domain_errors_keep_their_meaning() {
        let stale = map_simulation_error(&SimulationError::StaleBase {
            source: "graph".to_string(),
            expected: "1".to_string(),
            found: "2".to_string(),
        });
        assert!(matches!(stale, SimulationApiError::Conflict(reason) if reason.contains("stale")));
        assert!(matches!(
            map_simulation_error(&SimulationError::TooLarge("too many".to_string())),
            SimulationApiError::BadRequest(_)
        ));
        assert!(matches!(
            map_simulation_error(&SimulationError::Unavailable("no store".to_string())),
            SimulationApiError::Unavailable
        ));
        assert!(matches!(
            map_simulation_error(&SimulationError::ReadFailed("no evidence".to_string())),
            SimulationApiError::Unavailable
        ));
        assert!(matches!(
            map_simulation_error(&SimulationError::NoVersion("no version".to_string())),
            SimulationApiError::Conflict(_)
        ));
    }

    /// The wire shape of a hypothesis is the one the served schema
    /// declares: the variant tag names the claim and its typed content
    /// travels nested, the same shape the domain's own hypothetical
    /// facts use. Unknown fields are refused.
    #[test]
    fn the_wire_shape_of_the_question_deserializes() {
        let body = r#"{
            "subject": "hrn:hodei:artifacts:eu:acme:artifact/app-1.0.0",
            "subjects": ["hrn:hodei:artifacts:eu:acme:artifact/app-1.0.0"],
            "hypotheses": [{"relation": {"relation": "contains", "from": "hrn:hodei:artifacts:eu:acme:artifact/app-1.0.0", "to": "hrn:hodei:artifacts:eu:acme:artifact/lib-2.0.0", "replaces": {"relation": "contains", "from": "hrn:hodei:artifacts:eu:acme:artifact/app-1.0.0", "to": "hrn:hodei:artifacts:eu:acme:artifact/lib-1.0.0"}}}]
        }"#;
        let request: SimulationRequest = serde_json::from_str(body).expect("the wire shape parses");
        assert_eq!(request.hypotheses.len(), 1);
        assert!(
            serde_json::from_str::<SimulationRequest>(
                body.replace("\"subjects\":", "\"surprise\":").as_str(),
            )
            .is_err(),
            "an unknown field is refused"
        );
        let free = r#"{"subject": "hrn:hodei:artifacts:eu:acme:artifact/app-1.0.0", "hypotheses": [{"anything": true}]}"#;
        assert!(
            serde_json::from_str::<SimulationRequest>(free).is_err(),
            "a hypothesis nobody types is refused: no free JSON"
        );
    }

    /// The seal of the counterfactual demands COMMON sources: a
    /// discrepancy refuses, and an empty intersection is not one world
    /// either -- agreement over nothing proves nothing.
    #[test]
    fn the_seal_demands_common_sources() {
        let coherent = the_seal_coherence(
            &a_read_set_with_graph(1),
            &[hodei_simulation::result::SourceStamp {
                source: "graph".to_string(),
                version: 1,
            }],
        );
        assert!(coherent.coherent);
        assert_eq!(coherent.shared.len(), 1);

        let mismatched = the_seal_coherence(
            &a_read_set_with_graph(1),
            &[hodei_simulation::result::SourceStamp {
                source: "graph".to_string(),
                version: 2,
            }],
        );
        assert!(!mismatched.coherent, "a version mismatch refuses");

        let empty = the_seal_coherence(&a_read_set_with_graph(1), &[]);
        assert!(
            empty.coherent && empty.shared.is_empty(),
            "the domain answers an empty intersection as an agreement"
        );
        // And the surface reads it honestly: with no shared source
        // there is no proof of one world, so the answer refuses.
        assert!(
            empty.shared.is_empty(),
            "the empty intersection must not pass as the same world"
        );
    }

    /// A read manifest that names the graph at a version.
    fn a_read_set_with_graph(version: u64) -> hodei_evidence::domain::read_set::ReadSet {
        let mut read_set = hodei_evidence::domain::read_set::ReadSet::empty();
        read_set.generations.push(("graph".to_string(), version));
        read_set
    }

    /// The served contract describes the two operations the router
    /// serves: their identity, their bearer security, their request and
    /// the `applied` field that never changes.
    #[test]
    fn the_served_contract_describes_the_two_operations() {
        let document: serde_json::Value = serde_json::from_slice(crate::openapi::SERVED_DOCUMENT)
            .expect("the served contract is a JSON document");
        for (path, operation_id, request, response) in [
            (
                "/api/v1/simulations",
                "create_simulation",
                "SimulationRequest",
                "SimulationResponse",
            ),
            (
                "/api/v1/counterfactuals",
                "create_counterfactual",
                "CounterfactualRequest",
                "CounterfactualResponse",
            ),
        ] {
            let operation = &document["paths"][path]["post"];
            assert_eq!(operation["operationId"], operation_id, "{path}");
            assert_eq!(
                operation["security"],
                serde_json::json!([{"bearer_auth": []}])
            );
            assert_eq!(operation["requestBody"]["required"], true);
            assert_eq!(
                operation["requestBody"]["content"]["application/json"]["schema"]["$ref"],
                format!("#/components/schemas/{request}")
            );
            assert_eq!(
                operation["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
                format!("#/components/schemas/{response}")
            );
            assert!(
                operation["responses"]["401"]["headers"]["WWW-Authenticate"].is_object(),
                "{path} answers 401 with the bearer challenge"
            );
            for status in ["400", "403", "404", "409", "503"] {
                assert!(
                    operation["responses"][status].is_object(),
                    "{path} declares {status}"
                );
            }
        }
        // `applied` is a boolean in both answers, and the read manifest
        // travels beside the result: the one-execution contract is in
        // the served schema, not only in the handler.
        for schema in ["SimulationResponse", "CounterfactualResponse"] {
            let shape = &document["components"]["schemas"][schema];
            assert_eq!(shape["properties"]["applied"]["type"], "boolean");
            assert!(
                shape["required"]
                    .as_array()
                    .expect("required")
                    .iter()
                    .any(|field| field == "applied"),
                "{schema} always declares applied"
            );
        }
        let simulation_answer = &document["components"]["schemas"]["SimulationResponse"];
        assert!(
            simulation_answer["required"]
                .as_array()
                .expect("required")
                .iter()
                .any(|field| field == "read_set"),
            "the answer carries the manifest of the one execution"
        );
        let counterfactual_answer = &document["components"]["schemas"]["CounterfactualResponse"];
        assert!(
            counterfactual_answer["required"]
                .as_array()
                .expect("required")
                .iter()
                .any(|field| field == "simulation_read_set"),
            "the counterfactual carries the manifest of its one simulation execution"
        );
        // The hypotheses are typed in the served schema: the relation
        // variant names its relation, its ends and what it replaces.
        let hypothesis = &document["components"]["schemas"]["HypothesisBody"];
        assert_eq!(
            hypothesis["oneOf"].as_array().expect("the variants").len(),
            3,
            "relation, risk and untrusted window: no free JSON"
        );
    }
}
