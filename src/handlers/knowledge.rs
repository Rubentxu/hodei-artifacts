//! The knowledge surface: the original evidence with its traceability,
//! the bounded query over the projected graph, and the admission of
//! already-stored content through a producer profile.
//!
//! The three routes of this surface are one vertical: a producer
//! profile admits evidence about an artifact that is already stored,
//! the projection carries its accredited relation into the graph, the
//! bounded query walks that graph and answers with the five separated
//! dimensions of what it knows, and every edge it returns names the
//! evidence a detail read resolves to the record that was admitted.
//!
//! # The order of the gates
//!
//! 1. The **principal** is verified. A request without a credential
//!    does not get to look at what it asks for.
//! 2. The **tenant** is the account of the verified principal, fixed by
//!    the server on every read and every admission. A subject of
//!    another account is hidden behind the same `404` as a subject that
//!    does not exist.
//! 3. **Cedar** decides on the subject before anything is read, and it
//!    decides again on every edge before that edge is returned:
//!    authorizing the question was never authorizing the answer.
//! 4. Only then does anything get **read**, under the limits the
//!    deployment fixes and the request can only narrow.
//!
//! The knowledge reads above always decide through Cedar (the
//! `Investigate` action on the subject) in every profile: the surface
//! is only mounted when the bundle declares that action. The four
//! tenant observability reads beside it — audit history, artifact
//! usage, contextual risk and runtime observations — keep their
//! authentication and account scoping in every profile and add this
//! same decide-before-reading step in the least-privilege profile,
//! through [`authorize_observability_read`] (usage resolves the
//! catalog repository and decides on its real HRN and trusted scope,
//! through [`authorize_repository_usage_read`]): without a wired Cedar
//! bundle they keep the tenant contract (every verified identity of
//! the account reads), which is their declared default, and with one
//! only a permit reads. Cross-account isolation is unchanged in both
//! profiles; the gate distinguishes identities *within* an account,
//! which the tenant contract deliberately never could.
//!
//! # What the client never declares
//!
//! On the admission the client names the repository, the path of the
//! already-stored content and the kind of evidence it offers. The
//! server fixes everything else: the tenant (the verified account), how
//! far the verification goes (the producer profile's grant), the
//! normalization (the server's own reading) and the relation the graph
//! accredits (the profile's grant). A principal without a profile
//! admits nothing: the refusal is the deployment's word about its
//! producers, and it fails closed.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use hodei_authz::{ActionId, VerifiedContext};
use hodei_evidence::application::admission_profile::ProfileDecision;
use hodei_evidence::application::ingestion::{
    EvidenceIngestion, IngestionRequest, evidence_identity,
};
use hodei_evidence::application::knowledge::{
    self, CursorError, DimensionState, EdgeAuthorization, KnowledgeCoverage, KnowledgeEdge,
    QueryPage, SupportReads,
};
use hodei_evidence::application::projector::evidence_hrn;
use hodei_evidence::domain::content::ContentDigest;
use hodei_evidence::domain::evidence::{
    EvidenceId, EvidenceRecord, EvidenceType, EvidenceVerification, Normalization, Producer,
    SourceRef,
};
use hodei_evidence::domain::graph::{NodeKind, RelationClaim};
use hodei_evidence::domain::ingestion::IngestionEnvelope;
use hodei_evidence::ports::graph::{BoundedGraphQuery, GraphQuery, GraphReadLimits};
use hodei_evidence::ports::{ContentStore, EvidenceStore, StoreError};
use hodei_evidence_storage::{
    DgraphEventLedger, DgraphEvidenceStore, DgraphGraphStore, DgraphProjectionFrontier,
    HmacEnvelopeAuthenticator, ProducerCredentials,
};
use hodei_graph_client::GraphClient;
use hodei_hub::blob::{BlobError, BlobStore};
use kernel::Hrn;
use serde::{Deserialize, Serialize};

use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::{Authentication, error_body, the_context};
use crate::trust::hrn::artifact_hrn;

/// The deployment defaults of a bounded knowledge read. A request can
/// only narrow them: a client that asks for less gets less, and a
/// client that asks for more gets the deployment's.
const DEFAULT_LIMITS: GraphReadLimits = GraphReadLimits {
    max_depth: 6,
    max_nodes: 500,
    max_edges: 2_000,
    max_round_trips: 64,
};

/// The deployment page of a knowledge answer, in edges.
const DEFAULT_PAGE_SIZE: usize = 100;

/// The largest page a request may ask for.
const MAX_PAGE_SIZE: usize = 500;

/// The wall-clock budget of the in-process part of a query: the reads
/// of the supporting evidence. The walk itself runs at the store under
/// its own budget; when this budget is spent, the supports that were
/// not read are declared unread and every dimension they feed answers
/// partial, never whole.
const SUPPORT_BUDGET: Duration = Duration::from_secs(5);

/// The largest evidence identifier a detail read accepts.
const MAX_EVIDENCE_ID_BYTES: usize = 512;

/// The normalizer of an admission through a producer profile: the
/// server's own reading of already-stored content, whose canonical
/// form is the content itself.
const ADMISSION_NORMALIZER: &str = "hodei-admission";
const ADMISSION_NORMALIZER_VERSION: &str = "1.0.0";

/// The kind of the producer of an admitted evidence: the profile says
/// which principal may admit, and the principal is who the record
/// names.
const ADMISSION_PRODUCER_KIND: &str = "principal";

/// What the knowledge routes read and admit through.
pub struct KnowledgeStores {
    /// The store of the accepted evidence.
    pub evidence: Arc<DgraphEvidenceStore>,
    /// The projected graph: its bounded walks and its relations.
    pub graph: Arc<DgraphGraphStore>,
    /// The client the admission's ledger opens over.
    pub client: Arc<GraphClient>,
    /// The store of content the admission reads already-stored bytes
    /// from.
    pub blob: Arc<dyn BlobStore>,
    /// The producer profiles of the deployment. Fail-closed: a
    /// principal the registry does not know admits nothing.
    pub profiles: hodei_evidence::application::admission_profile::AdmissionProfileRegistry,
    /// The deployment inventory scope, when the collector is
    /// configured (HSP-475): what the absence of a `DeployedAs` edge
    /// is allowed to mean. Absent: no collector is configured, and
    /// the query says so instead of reading absence as not-deployed.
    pub deployment_inventory: Option<DeploymentInventoryScope>,
    /// The streams the evidence projector (HSP-589) projects. An
    /// admission and a query register their verified account here;
    /// the projector loop, spawned by the graph composition, carries
    /// each named stream from its ledger into the graph.
    pub projection_streams: Arc<crate::evidence_dgraph::ProjectionStreams>,
    /// The projection frontier: the durable checkpoint the query
    /// reads back to declare its lag against the ledger head
    /// (HSP-589 AC2). The same frontier the projector commits
    /// through, so the position it reports is the committed one.
    pub projection_frontier: Arc<DgraphProjectionFrontier>,
    /// The renewable deployment presence (HSP-590): the collector
    /// heartbeat store, shared with the runtime-observations API.
    /// Support records are extended by it before the freshness
    /// dimension judges them, so the graph view presents the same
    /// validity the API view does.
    pub presence: Arc<crate::deployment_collector::DeploymentPresence>,
}

/// The scope of the configured deployment inventory (HSP-475): the
/// cluster and namespaces the collector actually observes, and how
/// long an observation is asserted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeploymentInventoryScope {
    /// The cluster the observations are attributed to.
    pub cluster: String,
    /// The namespace allowlist the collector polls.
    pub namespaces: Vec<String>,
    /// How long an observation is asserted, in seconds.
    pub ttl_secs: u64,
}

/// What can fail in the knowledge surface.
#[derive(Debug, PartialEq, Eq)]
pub enum KnowledgeApiError {
    /// The request could not be authenticated.
    Unauthorized,
    /// The request was not coherent.
    BadRequest(String),
    /// The request was authenticated and not allowed.
    Forbidden,
    /// There is no such evidence, subject or content, or it is not the
    /// caller's.
    NotFound,
    /// The deployment does not wire this surface.
    NotEnabled,
    /// The stores could not answer.
    Unavailable,
    /// The stored content does not hold the digest it is named by:
    /// a verification failure of what is there, never treated as an
    /// availability problem.
    Corrupted,
    /// The result the cursor pins is not the result of this answer.
    Moved,
    /// The acceptance is recorded but not yet confirmed: the same
    /// delivery retried reconciles it. Never a success, never a refusal.
    Pending,
}

impl IntoResponse for KnowledgeApiError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                error_body("unauthenticated", "unauthorized"),
            ),
            Self::BadRequest(reason) => (StatusCode::BAD_REQUEST, error_body("invalid", &reason)),
            Self::Forbidden => (
                StatusCode::FORBIDDEN,
                error_body("permission", "the principal may not use this knowledge"),
            ),
            Self::NotFound => (
                StatusCode::NOT_FOUND,
                error_body("absence", "there is no such evidence or subject"),
            ),
            Self::NotEnabled => (
                StatusCode::NOT_IMPLEMENTED,
                error_body(
                    "not_served",
                    "the knowledge surface needs the evidence context wired",
                ),
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                error_body("unavailable", "the knowledge surface is not available"),
            ),
            Self::Corrupted => (
                StatusCode::INTERNAL_SERVER_ERROR,
                error_body(
                    "corruption",
                    "the stored content does not match the digest it is named by",
                ),
            ),
            Self::Moved => (
                StatusCode::CONFLICT,
                error_body(
                    "conflict",
                    "the paged result moved since the page the cursor continues; query again",
                ),
            ),
            Self::Pending => (
                StatusCode::ACCEPTED,
                error_body(
                    "pending",
                    "the acceptance is not yet confirmed; retry the same delivery",
                ),
            ),
        };
        let mut response = (status, body).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, header::HeaderValue::from_static("Bearer"));
        }
        response
    }
}

impl From<CursorError> for KnowledgeApiError {
    fn from(error: CursorError) -> Self {
        match error {
            CursorError::Moved => Self::Moved,
            CursorError::Malformed => {
                Self::BadRequest("the continuation is not well formed".to_string())
            }
        }
    }
}

impl From<crate::resolution::ResolutionError> for KnowledgeApiError {
    fn from(error: crate::resolution::ResolutionError) -> Self {
        match error {
            crate::resolution::ResolutionError::Forbidden => Self::Forbidden,
            crate::resolution::ResolutionError::NotFound => Self::NotFound,
            crate::resolution::ResolutionError::BadRequest(reason) => {
                Self::BadRequest(reason.to_string())
            }
            crate::resolution::ResolutionError::NotImplemented(_) => Self::NotEnabled,
            _ => Self::Unavailable,
        }
    }
}

/// The view of the producer of an admitted evidence.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ProducerView {
    /// The kind of the producer: `principal` on this surface.
    pub kind: String,
    /// The identity of the producer: the principal the profile is
    /// bound to.
    pub id: String,
    /// The version of the producer, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// The view of how an admitted evidence was normalized.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct NormalizationView {
    /// The normalizer that did it.
    pub normalizer: String,
    /// The version of the normalizer.
    pub version: String,
    /// The digest of the canonical result, when the reading produced
    /// one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_digest: Option<String>,
}

/// The detail of one piece of evidence: the ORIGINAL record, with the
/// traceability of who admitted it, when, with what verification, and
/// the accredited relations that sustain it.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct EvidenceDetailView {
    /// The identity of the evidence record.
    pub evidence_id: String,
    /// The subject the evidence speaks about, with the tenant the
    /// server fixed at admission.
    pub subject: String,
    /// The other subjects the evidence names, when it names more.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subjects: Vec<String>,
    /// The kind of evidence.
    pub evidence_type: EvidenceType,
    /// The schema the evidence follows, when it follows one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_uri: Option<String>,
    /// The version of that schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<String>,
    /// Who produced the evidence.
    pub producer: ProducerView,
    /// Where the evidence came from. The locator travels through the
    /// redactor of the house: the key is there, and a secret that rode
    /// in a value never is.
    pub source: SourceRef,
    /// The digest of the content the record references. The record
    /// carries the digest, never the bytes.
    pub content_digest: String,
    /// When Hodei learned about it.
    pub observed_at: String,
    /// When the source says it became true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_from: Option<String>,
    /// When the source says it stopped being true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_to: Option<String>,
    /// When it was admitted.
    pub recorded_at: String,
    /// How far the verification of the evidence goes.
    pub verification: EvidenceVerification,
    /// How the evidence was normalized.
    pub normalization: NormalizationView,
    /// The correlation of the request that brought it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation_id: Option<String>,
    /// The accredited relations the graph holds that this evidence
    /// sustains: the type of the relation, its two ends, and the
    /// moment it was observed.
    #[serde(default)]
    pub relations_accredited: Vec<KnowledgeEdge>,
}

/// `GET /api/v1/evidence/{id}`
///
/// The original evidence with its traceability. The account comes from
/// the verified principal, Cedar decides on the subject the evidence
/// speaks about, and the accredited relations are read from the
/// projected graph: the edges this evidence sustains, each of which a
/// query answer may have carried as a citation.
#[utoipa::path(
    get,
    path = "/api/v1/evidence/{id}",
    tag = "evidence",
    params(("id" = String, Path, description = "El identificador del registro de evidencia admitida.")),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "La evidencia original con su trazabilidad: quién la admitió, cuándo, con qué verificación, y las relaciones acreditadas que la sostienen en el grafo; el contenido viaja por su digest, nunca en bytes.", body = EvidenceDetailView, content_type = "application/json"),
        (status = 400, description = "El identificador excede el límite del deployment; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Cedar deniega leer la evidencia sobre su sujeto; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "No hay evidencia con ese identificador, o pertenece a otra cuenta: la ausencia responde igual en todos los casos; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "Este deployment no sirve la superficie de conocimiento (falta el contexto de evidencia); texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El almacén de evidencia o el grafo no respondieron; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn evidence_detail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(evidence_id): Path<String>,
) -> Result<Json<EvidenceDetailView>, KnowledgeApiError> {
    let context = the_context(&state, &headers)
        .await
        .map_err(|failure| match failure {
            Authentication::Unauthorized => KnowledgeApiError::Unauthorized,
            Authentication::Unavailable => KnowledgeApiError::Unavailable,
        })?;
    if evidence_id.is_empty() || evidence_id.len() > MAX_EVIDENCE_ID_BYTES {
        return Err(KnowledgeApiError::BadRequest(
            "the evidence identifier is not within the bounds of the deployment".to_string(),
        ));
    }
    let stores = state.knowledge.as_ref().ok_or(KnowledgeApiError::NotEnabled)?;
    let correlation = crate::handlers::correlation_id(&headers, &state.identity);
    let view = evidence_view(
        stores,
        context.account().as_str(),
        &state,
        &context,
        &evidence_id,
        &correlation,
    )
    .await?;
    Ok(Json(view))
}

/// The detail of one piece of evidence, over the stores, after the
/// gates. The subject the evidence speaks about is the resource Cedar
/// decides on: a record of another account is the same absence as a
/// record that is not there.
pub(crate) async fn evidence_view(
    stores: &KnowledgeStores,
    account: &str,
    state: &AppState,
    context: &VerifiedContext,
    evidence_id: &str,
    correlation: &str,
) -> Result<EvidenceDetailView, KnowledgeApiError> {
    let record = stores
        .evidence
        .get(&EvidenceId::new(evidence_id.to_string()))
        .await
        .map_err(|_| KnowledgeApiError::Unavailable)?
        .ok_or(KnowledgeApiError::NotFound)?;
    if record.tenant_hrn().account_id() != account {
        return Err(KnowledgeApiError::NotFound);
    }
    // The subject the evidence speaks about is what Cedar decides on:
    // reading the evidence of a subject asks the same question as
    // investigating it.
    if let Err(error) = authorize_subject(state, context, record.tenant_hrn()) {
        audit_read(state, context, record.tenant_hrn(), &error, correlation);
        return Err(error);
    }

    // The accredited relations: the edges of the projected graph that
    // name this record as their support. A historical support names
    // only the content digest: it accredits this record only when it
    // is the sole holder of that digest over the subject of the
    // relation, never every record that shares the bytes. The count
    // is per subject -- another subject may hold the same bytes under
    // more records -- and a subject that cannot be read answers exact
    // identity only, so its digest-named relations stay unattributed.
    let mut relations = Vec::new();
    for subject in record.subject_refs() {
        let digest_holders = match stores.evidence.evidence_of_subject(account, subject).await {
            Ok(holders) => digest_holders_of(&holders, &record.content().digest),
            Err(_) => 0,
        };
        let from = stores
            .graph
            .relations_from(record.tenant_hrn(), subject)
            .await
            .map_err(|_| KnowledgeApiError::Unavailable)?;
        let to = stores
            .graph
            .relations_to(record.tenant_hrn(), subject)
            .await
            .map_err(|_| KnowledgeApiError::Unavailable)?;
        for relation in from.into_iter().chain(to) {
            let named =
                support_names_record(relation.evidence_id.as_str(), &record, digest_holders);
            let edge = KnowledgeEdge::of(&relation);
            if named
                && !relations
                    .iter()
                    .any(|held: &KnowledgeEdge| held.key() == edge.key())
            {
                relations.push(edge);
            }
        }
    }
    relations.sort_by(|left, right| left.key().cmp(&right.key()));

    Ok(EvidenceDetailView {
        evidence_id: record.id().to_string(),
        subject: record.tenant_hrn().to_string(),
        subjects: record
            .subject_refs()
            .iter()
            .map(|subject| subject.to_string())
            .collect(),
        evidence_type: record.evidence_type().clone(),
        schema_uri: record.schema_uri().map(|uri| uri.to_string()),
        schema_version: record.schema_version().map(|version| version.to_string()),
        producer: ProducerView {
            kind: record.producer().kind.clone(),
            id: record.producer().id.clone(),
            version: record.producer().version.clone(),
        },
        source: SourceRef {
            external_id: record
                .source()
                .external_id
                .as_ref()
                .map(|external| crate::config::redact_secrets(external)),
            uri: record
                .source()
                .uri
                .as_ref()
                .map(|uri| crate::config::redact_secrets(uri)),
        },
        content_digest: record.content().digest.to_string(),
        observed_at: record.observed_at().to_rfc3339(),
        valid_from: record.valid_from().map(|moment| moment.to_rfc3339()),
        valid_to: record.valid_to().map(|moment| moment.to_rfc3339()),
        recorded_at: record.recorded_at().to_rfc3339(),
        verification: record.verification().clone(),
        normalization: NormalizationView {
            normalizer: record.normalization().normalizer.clone(),
            version: record.normalization().version.clone(),
            result_digest: record
                .normalization()
                .result_digest
                .as_ref()
                .map(|digest| digest.to_string()),
        },
        correlation_id: record.correlation_id().map(|id| id.to_string()),
        relations_accredited: relations,
    })
}

/// The request of a bounded knowledge query.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct KnowledgeQueryRequest {
    /// The subject the query starts from: a canonical HRN of an
    /// artifact of the caller's account.
    pub subject: String,
    /// How many nodes the answer may carry. It can only narrow the
    /// deployment's limit.
    #[serde(default)]
    pub max_nodes: Option<usize>,
    /// How many edges the answer may carry. It can only narrow.
    #[serde(default)]
    pub max_edges: Option<usize>,
    /// How many edges one page of the answer carries. It can only
    /// narrow.
    #[serde(default)]
    pub page_size: Option<usize>,
    /// The continuation a previous page handed back. Without it the
    /// answer starts at the first page.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// One node of a knowledge answer.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct NodeView {
    /// The identity of the node.
    pub id: String,
    /// The kind of the node.
    pub kind: String,
    /// When the graph learned about it.
    pub observed_at: String,
}

/// One page of a bounded knowledge answer.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct KnowledgeQueryResponse {
    /// The subject the query was about.
    pub subject: String,
    /// What the walk covered.
    pub coverage: hodei_evidence::application::knowledge::CoverageDimension,
    /// Whether the returned edges' supports hold.
    pub authenticity: hodei_evidence::application::knowledge::AuthenticityDimension,
    /// What the verified supports contradict.
    pub contradiction: hodei_evidence::application::knowledge::ContradictionDimension,
    /// When the supports were observed and whose validity ended.
    pub freshness: hodei_evidence::application::knowledge::FreshnessDimension,
    /// The manifest of what the query read.
    pub read_set: hodei_evidence::application::knowledge::ReadSetDimension,
    /// The nodes the walk reached, the subject not included.
    pub nodes: Vec<NodeView>,
    /// The edges of THIS page. Every one of them passed its own
    /// authorization.
    pub edges: Vec<KnowledgeEdge>,
    /// How many edges the walk returned that the authorization held
    /// back. The count is declared; the edges are not.
    pub withheld_edges: usize,
    /// The edges of the whole answer, before the page cut them.
    pub total_edges: usize,
    /// The continuation of the answer, when edges are left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Where the evidence projector (HSP-589) stands for this
    /// account: the next ledger position it has yet to project, or
    /// absent when it has not started. `null` is not zero.
    pub projection_checkpoint: Option<u64>,
    /// The head of the account's ledger: the last delivered
    /// position, or absent when nothing was delivered or the head
    /// could not be read.
    pub projection_head: Option<u64>,
    /// How many delivered events the graph has not absorbed yet:
    /// the delivered end (head + 1) minus the checkpoint. Zero says
    /// the graph holds every delivery; a positive lag says the
    /// answer may miss the latest relations and the coverage says so.
    /// Absent when the position could not be read.
    pub projection_lag: Option<u64>,
}

/// `POST /api/v1/knowledge/query`
///
/// The bounded query over the projected graph. The answer carries the
/// five separated dimensions of what the query knows — coverage,
/// authenticity, contradiction, freshness and the manifest of its own
/// reads — and every edge it returns passed its own authorization after
/// the question's. The absence of an edge in a partial answer proves
/// nothing: a walk that stopped at a limit says partial, and the
/// dimensions it feeds say so with it.
#[utoipa::path(
    post,
    path = "/api/v1/knowledge/query",
    tag = "knowledge",
    request_body = KnowledgeQueryRequest,
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "La respuesta acotada: los nodos alcanzados, las aristas autorizadas de esta página con su evidencia de apoyo, las cinco dimensiones separadas de lo que la consulta sabe (cobertura, autenticidad, contradicción, frescura y read_set), y la continuación coherente cuando quedan aristas.", body = KnowledgeQueryResponse, content_type = "application/json"),
        (status = 400, description = "El sujeto no es un HRN canónico de artefacto, el límite pedido no es coherente o la continuación no está bien formada; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Cedar deniega la consulta sobre el sujeto o la lectura de una arista; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El sujeto no existe, es ajeno a la cuenta o no es un artefacto de este servicio; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 409, description = "El resultado que el cursor continúa ya no es el resultado de esta respuesta: se pidió de nuevo desde la primera página; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "Este deployment no sirve la superficie de conocimiento (falta el contexto de evidencia); texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El grafo o el almacén de evidencia no respondieron; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn knowledge_query(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<KnowledgeQueryRequest>,
) -> Result<Json<KnowledgeQueryResponse>, KnowledgeApiError> {
    let context = the_context(&state, &headers)
        .await
        .map_err(|failure| match failure {
            Authentication::Unauthorized => KnowledgeApiError::Unauthorized,
            Authentication::Unavailable => KnowledgeApiError::Unavailable,
        })?;
    let stores = state.knowledge.as_ref().ok_or(KnowledgeApiError::NotEnabled)?;
    let correlation = crate::handlers::correlation_id(&headers, &state.identity);
    let response = run_query(
        stores,
        &state,
        &context,
        context.account().as_str(),
        &request,
        &correlation,
    )
    .await?;
    Ok(Json(response))
}

/// How a support a relation names resolves against the records of
/// its subject.
enum SupportResolution<'a> {
    /// The one record the citation resolves to.
    Record(&'a EvidenceRecord),
    /// A historical citation naming only the content digest, held by
    /// several records: read, but attributable to none of them.
    Indeterminate,
    /// No record of the subject holds what the citation names.
    Absent,
}

/// Resolves the support a relation names: exactly, by record identity,
/// when the support names one; by content digest only when a single
/// record holds that content -- the historical shape, unambiguous
/// while one record held it. Several holders make the citation
/// indeterminate; the most recent is never chosen by default.
fn resolve_support<'a>(
    named: &str,
    by_identity: &'a std::collections::BTreeMap<String, EvidenceRecord>,
    by_digest: &'a std::collections::BTreeMap<String, Vec<EvidenceRecord>>,
) -> SupportResolution<'a> {
    if let Some(record) = by_identity.get(named) {
        return SupportResolution::Record(record);
    }
    match by_digest.get(named).map(Vec::as_slice) {
        Some([record]) => SupportResolution::Record(record),
        Some([_, ..]) => SupportResolution::Indeterminate,
        _ => SupportResolution::Absent,
    }
}

/// How many of `records` hold `digest`: the holder count a digest
/// citation over one subject is weighed against. It is per subject --
/// the records of another subject holding the same bytes say nothing
/// about this subject's citation.
fn digest_holders_of(records: &[EvidenceRecord], digest: &ContentDigest) -> usize {
    records
        .iter()
        .filter(|held| held.content().digest == *digest)
        .count()
}

/// Whether a support recorded on a relation names `record`: by its
/// identity, always; by its content digest only when it is the only
/// record holding that digest, so a historical digest citation is not
/// credited to every record that shares the bytes.
fn support_names_record(support: &str, record: &EvidenceRecord, digest_holders: usize) -> bool {
    support == record.id().as_str()
        || (digest_holders == 1 && support == record.content().digest.to_string())
}

/// How far the evidence projection trails the ledger (HSP-589 AC2),
/// from the two positions a query managed to read: the projector's
/// checkpoint -- the next position it has yet to project, absent when
/// it never started -- and the ledger head -- the last delivered
/// position, absent when the stream is empty.
///
/// The lag is the delivered end (`head + 1`) minus the checkpoint.
/// A checkpoint past the delivered end claims events that were never
/// delivered: the two stores disagree, and saturating that to zero
/// would answer "caught up" on contradictory evidence -- the answer
/// degrades to unread (`None`, partial coverage) exactly like a read
/// that failed, never to a clean zero.
fn projection_lag_of(checkpoint: Option<u64>, head: Option<u64>) -> Option<u64> {
    let delivered_end = head.map(|head| head + 1).unwrap_or(0);
    let done = checkpoint.unwrap_or(0);
    (done <= delivered_end).then(|| delivered_end - done)
}

/// The bounded query, over the stores, after the gates.
pub(crate) async fn run_query(
    stores: &KnowledgeStores,
    state: &AppState,
    context: &VerifiedContext,
    account: &str,
    request: &KnowledgeQueryRequest,
    correlation: &str,
) -> Result<KnowledgeQueryResponse, KnowledgeApiError> {
    // The subject is a canonical artifact of the caller's account. A
    // foreign subject is the same absence as a missing one.
    let subject = Hrn::from_string(request.subject.trim()).ok_or_else(|| {
        KnowledgeApiError::BadRequest("the subject is not a canonical HRN".into())
    })?;
    if subject.partition() != "hodei"
        || subject.service() != "artifacts"
        || subject.resource_type() != "artifact"
    {
        return Err(KnowledgeApiError::NotFound);
    }
    if subject.account_id() != account {
        return Err(KnowledgeApiError::NotFound);
    }
    if let Err(error) = authorize_subject(state, context, &subject) {
        audit_read(state, context, &subject, &error, correlation);
        return Err(error);
    }

    // The limits: the deployment's, narrowed by the request.
    let limits = GraphReadLimits {
        max_depth: DEFAULT_LIMITS.max_depth,
        max_nodes: request
            .max_nodes
            .unwrap_or(DEFAULT_LIMITS.max_nodes)
            .min(DEFAULT_LIMITS.max_nodes),
        max_edges: request
            .max_edges
            .unwrap_or(DEFAULT_LIMITS.max_edges)
            .min(DEFAULT_LIMITS.max_edges),
        max_round_trips: DEFAULT_LIMITS.max_round_trips,
    };
    if limits.max_nodes == 0 || limits.max_edges == 0 {
        return Err(KnowledgeApiError::BadRequest(
            "the limits of a query must be above zero".to_string(),
        ));
    }

    // The walk runs at the store, under its own budget. Its receipt
    // says how it resolved, and the coverage dimension repeats it.
    let walk = stores
        .graph
        .bounded_dependencies(&subject, &subject, &limits)
        .await
        .map_err(|_| KnowledgeApiError::Unavailable)?;
    let trace_detail = if walk.trace.incomplete {
        Some(walk.trace.reasons.join(", "))
    } else {
        None
    };
    let subject_projected = walk.root.is_some();

    // The authorization: every edge is decided BEFORE anything is
    // returned, on the node the edge reaches — the walk itself knows
    // no gate, so its visit is not a permission. Every node the
    // answer carries is decided as well, on its own identity, and it
    // travels only when the walk reached it through an edge that was
    // allowed: a node whose every edge was held back does not
    // travel, whatever the walk saw.
    let candidates: Vec<KnowledgeEdge> = walk.edges.iter().map(KnowledgeEdge::of).collect();
    let EdgeAuthorization { admitted, withheld } =
        knowledge::authorize_edges(candidates, |edge| match Hrn::from_string(&edge.to) {
            Some(reached) => authorize_subject(state, context, &reached).is_ok(),
            None => false,
        });
    let reached_by_allowed: std::collections::BTreeSet<String> = admitted
        .iter()
        .map(|edge| edge.to.clone())
        .collect();
    let mut nodes = Vec::new();
    for node in &walk.nodes {
        let identity = node.id.to_string();
        if !reached_by_allowed.contains(&identity) {
            continue;
        }
        let Some(reached) = Hrn::from_string(&identity) else {
            continue;
        };
        if authorize_subject(state, context, &reached).is_err() {
            continue;
        }
        nodes.push(NodeView {
            id: identity,
            kind: node.kind.as_str().to_string(),
            observed_at: node.observed_at.to_rfc3339(),
        });
    }

    // The evidence of the subject, read once: it is the map that
    // resolves the support a relation names to the record the citation
    // resolves to. A support recorded under a record identity resolves
    // to that record. A historical support recorded under the content
    // digest resolves only when exactly one record holds that digest;
    // when several do, the citation stays indeterminate and no record
    // is credited with it -- never the most recent one by default. A
    // support no record holds stays the claim it is: the edge still
    // travels, and the authenticity dimension says so.
    let mut by_digest: std::collections::BTreeMap<String, Vec<EvidenceRecord>> =
        std::collections::BTreeMap::new();
    let mut by_identity: std::collections::BTreeMap<String, EvidenceRecord> =
        std::collections::BTreeMap::new();
    let subject_evidence_readable =
        match stores.evidence.evidence_of_subject(account, &subject).await {
            Ok(records) => {
                for record in records {
                    by_digest
                        .entry(record.content().digest.to_string())
                        .or_default()
                        .push(record.clone());
                    by_identity.insert(record.id().to_string(), record);
                }
                true
            }
            Err(_) => false,
        };

    // The supports of the admitted edges, resolved through the map,
    // under the wall-clock budget. What the budget leaves behind is
    // declared unread, and the dimensions it feeds answer partial
    // because of it. A subject read that failed answers unknown for
    // every dimension it feeds, never a clean bill.
    let deadline = Instant::now() + SUPPORT_BUDGET;
    let mut supports = SupportReads::default();
    let mut edges = Vec::with_capacity(admitted.len());
    for edge in admitted {
        let mut edge = edge;
        if !subject_evidence_readable || Instant::now() >= deadline {
            supports.unread.push(edge.evidence_id.clone());
            edges.push(edge);
            continue;
        }
        match resolve_support(&edge.evidence_id, &by_identity, &by_digest) {
            SupportResolution::Record(record) => {
                // Renewable presence (HSP-590): the freshness
                // dimension judges the record as the kept heartbeat
                // presents it — the same extension, and by
                // `validity_expired` the same expiry instant, as
                // the runtime-observations API. The admitted
                // record itself is never modified.
                let record = stores.presence.extend_record(&record);
                supports
                    .records
                    .push((record.id().to_string(), record.clone()));
                edge.evidence_id = record.id().to_string();
            }
            SupportResolution::Indeterminate => {
                supports.indeterminate.push(edge.evidence_id.clone())
            }
            SupportResolution::Absent => supports.absent.push(edge.evidence_id.clone()),
        }
        edges.push(edge);
    }

    let read_set = knowledge::read_set_of(&edges, &supports);
    let mut report = knowledge::knowledge_report(
        trace_detail,
        walk.edges.len(),
        walk.nodes.len(),
        subject_projected,
        walk.trace.incomplete,
        false,
        &edges,
        &supports,
        read_set,
        chrono::Utc::now(),
    );

    // The deployment inventory (HSP-475): a complete walk that found
    // no admitted `DeployedAs` edge out of the subject has measured
    // the graph, not the deployments. The absence stays unknown —
    // never observed-absent — and says whether a collector was even
    // configured to look. An expired observation does not withdraw
    // its edge in this version, so a present-but-expired edge still
    // travels and the freshness dimension declares it — judged, as
    // in the runtime-observations API, on the record extended by
    // the collector's renewable presence (HSP-590), expiring at the
    // same instant in both views by the shared rule.
    let deployed_somewhere = edges
        .iter()
        .any(|edge| edge.relation == "deployed_as" && edge.from == subject.to_string());
    if !deployed_somewhere {
        let missing = match &stores.deployment_inventory {
            Some(scope) => format!(
                "deployment inventory (cluster {}, namespaces [{}], ttl {}s): no DeployedAs \
                 edge admitted for this subject; absence is unknown, not observed-absent; \
                 an expired observation (valid_to) does not withdraw an edge in this version",
                scope.cluster,
                scope.namespaces.join(", "),
                scope.ttl_secs
            ),
            None => "deployment inventory not configured: no DeployedAs edge admitted for \
                     this subject; absence is unknown, not observed-absent; an expired \
                     observation (valid_to) does not withdraw an edge in this version"
                .to_string(),
        };
        match &mut report.coverage.coverage {
            KnowledgeCoverage::Partial { missing: reasons } => reasons.push(missing),
            KnowledgeCoverage::Complete => {
                report.coverage.coverage = KnowledgeCoverage::Partial { missing: vec![missing] };
            }
            KnowledgeCoverage::Unmeasured => {}
        }
        if matches!(report.coverage.coverage, KnowledgeCoverage::Partial { .. }) {
            report.coverage.state = DimensionState::Partial;
        }
    }

    // The projection position (HSP-589 AC2): an empty answer may be a
    // projector that has not caught up, not an absence in the ledger.
    // The checkpoint is where the projector stands -- the next
    // position it has yet to project -- and the head is where the
    // deliveries reached. While the checkpoint trails the delivered
    // end, the coverage declares the lag in the same words the answer
    // carries, so no reader has to choose between "not admitted" and
    // "not yet projected" on faith. A position that cannot be read
    // declares itself unread instead of answering zero.
    stores.projection_streams.register(account);
    let stream_id = format!("tenant-{account}");
    let checkpoint_read = stores
        .projection_frontier
        .checkpoint_position(crate::evidence_dgraph::EVIDENCE_PROJECTOR_CONSUMER, &stream_id)
        .await;
    let head_read = match DgraphEventLedger::open(stores.client.clone(), account).await {
        Ok(ledger) => {
            use hodei_evidence::ports::EventLedger as _;
            ledger.position(&stream_id).await.map_err(|error| error.to_string())
        }
        Err(error) => Err(error.to_string()),
    };
    let projection_checkpoint = checkpoint_read.as_ref().ok().copied().flatten();
    let projection_head = head_read.as_ref().ok().copied().flatten();
    // An empty stream is caught up, not unread: only a failed read --
    // or a checkpoint that claims more than was ever delivered --
    // leaves the lag unknown (see `projection_lag_of`).
    let projection_lag = if checkpoint_read.is_err() || head_read.is_err() {
        None
    } else {
        projection_lag_of(projection_checkpoint, projection_head)
    };
    match projection_lag {
        Some(lag) if lag > 0 => {
            let done = projection_checkpoint.unwrap_or(0);
            let delivered = projection_head.map(|head| head + 1).unwrap_or(done);
            let reason = format!(
                "evidence projection behind the ledger: checkpoint {done} of {delivered} \
                 delivered events projected for this account; relations from the latest \
                 admissions may be missing until the projector catches up"
            );
            match &mut report.coverage.coverage {
                KnowledgeCoverage::Partial { missing: reasons } => reasons.push(reason),
                KnowledgeCoverage::Complete => {
                    report.coverage.coverage = KnowledgeCoverage::Partial { missing: vec![reason] };
                }
                KnowledgeCoverage::Unmeasured => {}
            }
            if matches!(report.coverage.coverage, KnowledgeCoverage::Partial { .. }) {
                report.coverage.state = DimensionState::Partial;
            }
        }
        None => {
            let reason = "evidence projection position unreadable: the checkpoint and the \
                          ledger head could not be reconciled (a read failed, or the \
                          checkpoint claims more than was delivered); this answer cannot \
                          say whether the graph holds every delivery"
                .to_string();
            match &mut report.coverage.coverage {
                KnowledgeCoverage::Partial { missing: reasons } => reasons.push(reason),
                KnowledgeCoverage::Complete => {
                    report.coverage.coverage = KnowledgeCoverage::Partial { missing: vec![reason] };
                }
                KnowledgeCoverage::Unmeasured => {}
            }
            if matches!(report.coverage.coverage, KnowledgeCoverage::Partial { .. }) {
                report.coverage.state = DimensionState::Partial;
            }
        }
        _ => {}
    }

    // The page: the same ordered answer, continued coherently. A page
    // of a moved result refuses instead of skipping or repeating.
    let page_size = request
        .page_size
        .unwrap_or(DEFAULT_PAGE_SIZE)
        .clamp(1, MAX_PAGE_SIZE);
    let QueryPage { edges: page, next_cursor } =
        knowledge::page_of(&edges, request.cursor.as_deref(), page_size)?;

    Ok(KnowledgeQueryResponse {
        subject: subject.to_string(),
        coverage: report.coverage,
        authenticity: report.authenticity,
        contradiction: report.contradiction,
        freshness: report.freshness,
        read_set: report.read_set,
        nodes,
        edges: page,
        withheld_edges: withheld,
        total_edges: edges.len(),
        next_cursor,
        projection_checkpoint,
        projection_head,
        projection_lag,
    })
}

/// The request of an admission through a producer profile.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AdmissionRequest {
    /// The hosted repository that holds the already-stored content.
    pub repository: String,
    /// The path of the content within the repository.
    pub path: String,
    /// The kind of evidence the principal offers. The profile decides
    /// whether this principal admits the kind; the client cannot
    /// declare anything else about the admission.
    pub evidence_type: EvidenceType,
}

/// The answer of an admission.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AdmissionResponse {
    /// `created` or `already_accepted`.
    #[schema(value_type = String)]
    pub result: &'static str,
    /// The identity of the evidence record.
    pub evidence_id: String,
    /// The exact identity of the subject the evidence speaks about.
    pub subject: String,
    /// The digest of the already-stored content that was admitted.
    pub digest: String,
    /// How far the verification of the admission goes, as the server
    /// fixed it.
    pub verification: EvidenceVerification,
    /// The relation the server accredited, when the profile grants
    /// one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accredited_relation: Option<String>,
}

/// `POST /api/v1/evidence/admissions`
///
/// The admission of content that is already stored, through the
/// producer profile of the verified principal. The profile decides
/// whether this principal admits the kind it offers and with what
/// verification; the server fixes the tenant, the verification, the
/// normalization and the accredited relation. A principal without a
/// profile admits nothing, and the same delivery twice is the
/// acceptance that already exists.
#[utoipa::path(
    post,
    path = "/api/v1/evidence/admissions",
    tag = "evidence",
    request_body = AdmissionRequest,
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "El contenido ya estaba admitido con esta identidad (`already_accepted`): se devuelve la aceptación que ya existe.", body = AdmissionResponse, content_type = "application/json"),
        (status = 201, description = "El contenido queda admitido como evidencia sobre el sujeto: el servidor fijó el tenant, la verificación, la normalización y la relación acreditada del perfil; la aceptación es idempotente.", body = AdmissionResponse, content_type = "application/json"),
        (status = 400, description = "El cuerpo no es un pedido de admisión válido; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Cedar deniega la admisión sobre el repositorio, o el principal verificado no tiene un perfil que admita esa clase de evidencia: falla cerrado; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El repositorio o el contenido con esa ruta no está en la cuenta; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "Este deployment no sirve la admisión (falta el contexto de evidencia); texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 500, description = "Los bytes almacenados no sostienen el digest con el que se nombran: la verificación del contenido ya almacenado falló y no hay admisión; objeto JSON de la superficie compartida con error `corruption`.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El catálogo, el almacén o el pipeline de evidencia no respondieron; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn admit_content(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<AdmissionRequest>,
) -> Result<(StatusCode, Json<AdmissionResponse>), KnowledgeApiError> {
    let context = the_context(&state, &headers)
        .await
        .map_err(|failure| match failure {
            Authentication::Unauthorized => KnowledgeApiError::Unauthorized,
            Authentication::Unavailable => KnowledgeApiError::Unavailable,
        })?;
    let stores = state.knowledge.as_ref().ok_or(KnowledgeApiError::NotEnabled)?;
    let correlation = crate::handlers::correlation_id(&headers, &state.identity);
    let response = run_admission(
        &state,
        stores,
        &context,
        context.account().as_str(),
        &request,
        &correlation,
    )
    .await?;
    let status = if response.result == "created" {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(response)))
}

/// The admission, over the stores, after the gates. The pipeline is
/// the one the receipts use: the service vouches for the delivery with
/// a secret that exists only for this one admission.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_admission(
    state: &AppState,
    stores: &KnowledgeStores,
    context: &VerifiedContext,
    account: &str,
    request: &AdmissionRequest,
    correlation: &str,
) -> Result<AdmissionResponse, KnowledgeApiError> {
    let action = crate::actions::ingest_execution_receipt();
    // The profile decides BEFORE anything is read: a principal the
    // deployment did not name as a producer admits nothing, and a
    // principal whose profile does not admit this kind offers nothing
    // the server will take. Both refusals are history.
    let principal = context.principal().subject().as_str().to_string();
    if let ProfileDecision::Unconfigured | ProfileDecision::NotAllowed =
        stores.profiles.decide(&principal, &request.evidence_type)
    {
        audit_admission(state, context, &action, "unprofiled admission", AuditResult::Denied, correlation);
        return Err(KnowledgeApiError::Forbidden);
    }

    // The content is already stored: the current asset of the path,
    // in a hosted repository the caller may admit evidence for.
    let origin = crate::resolution::the_repository_in(
        state,
        context,
        &request.repository,
        &[hodei_catalog::RepositoryFormat::Raw],
    )
    .await?;
    if origin.mode != hodei_catalog::RepositoryMode::Hosted {
        return Err(KnowledgeApiError::NotFound);
    }
    if let Err(error) =
        crate::resolution::authorize_repository(&state.authorize_resource, context, action.clone(), &origin)
    {
        let outcome = if matches!(error, crate::resolution::ResolutionError::Forbidden) {
            AuditResult::Denied
        } else {
            AuditResult::Failed
        };
        audit_admission(state, context, &action, &origin.repo_key, outcome, correlation);
        return Err(error.into());
    }
    let asset = crate::resolution::the_current_asset(state, context, &request.repository, &request.path)
        .await?
        .ok_or(KnowledgeApiError::NotFound)?;
    let digest = asset.digest.clone();
    let bytes = stores
        .blob
        .get(&digest)
        .await
        .map_err(|error| match error {
            BlobError::NotFound => KnowledgeApiError::NotFound,
            _ => KnowledgeApiError::Unavailable,
        })?;
    if ContentDigest::of_bytes(&bytes) != digest {
        return Err(KnowledgeApiError::Corrupted);
    }

    // The server fixes the envelope: the tenant is the subject of the
    // already-stored content, the verification is the profile's grant,
    // the normalization is the server's own reading, and the
    // accredited relation is the profile's. The client named none of
    // them.
    let ProfileDecision::Allowed(allowance) =
        stores.profiles.decide(&principal, &request.evidence_type)
    else {
        return Err(KnowledgeApiError::Forbidden);
    };
    let subject = artifact_hrn(origin.hrn.region(), account, &origin.repo_key, &digest);
    let producer = Producer::new(ADMISSION_PRODUCER_KIND, principal.clone());
    let mut envelope = IngestionEnvelope {
        producer: producer.clone(),
        tenant_hrn: subject.clone(),
        subject_refs: vec![subject.clone()],
        evidence_type: request.evidence_type.clone(),
        schema_uri: None,
        schema_version: None,
        // The external identity names the repository too: the same
        // path and bytes in another repository are another subject,
        // and a new attestation must not be answered as the repetition
        // of the one the other repository already holds.
        source: SourceRef::by_external_id(format!(
            "{account}/{}/{}/{digest}/{}",
            origin.repo_key, request.path, request.evidence_type
        )),
        content_digest: digest.clone(),
        observed_at: chrono::Utc::now(),
        valid_from: None,
        valid_to: None,
        verification: allowance.verification.clone(),
        normalization: Normalization::new(ADMISSION_NORMALIZER, ADMISSION_NORMALIZER_VERSION),
        correlation_id: None,
        relation_claim: None,
        signature: String::new(),
    };
    // The accredited relation: the subject is described by the
    // evidence this very delivery carries. The identity of the record
    // is derived, so the edge's end is known before the pipeline
    // writes either of them.
    if let Some(relation) = &allowance.accredited_relation {
        let evidence_node =
            evidence_hrn(&subject, &EvidenceId::new(evidence_identity(&envelope)));
        envelope.relation_claim = Some(RelationClaim {
            relation: relation.clone(),
            from: subject.clone(),
            to: evidence_node,
            from_kind: NodeKind::Artifact,
            to_kind: NodeKind::Evidence,
        });
    }

    // The delivery is vouched for with a secret that exists only for
    // this one admission and only for this account.
    let authenticator = Arc::new(HmacEnvelopeAuthenticator::new());
    let secret: [u8; 32] = rand::random();
    authenticator.register(
        producer.id.clone(),
        ProducerCredentials {
            secret: secret.to_vec(),
            accounts: vec![account.to_string()],
        },
    );
    let ledger = DgraphEventLedger::open(stores.client.clone(), account)
        .await
        .map_err(|_| KnowledgeApiError::Unavailable)?;
    let ledger_port: Arc<dyn hodei_evidence::ports::EventLedger> = Arc::new(ledger);
    let ingestion = EvidenceIngestion::new(
        Arc::new(BlobContent::new(stores.blob.clone())),
        stores.evidence.clone(),
        ledger_port.clone(),
        authenticator.clone(),
    );
    envelope.signature = authenticator
        .sign(&envelope)
        .ok_or(KnowledgeApiError::Unavailable)?;
    let outcome = ingestion
        .ingest(IngestionRequest {
            envelope: envelope.clone(),
            content: bytes,
        })
        .await
        .map_err(|error| match error {
            hodei_evidence::IngestionError::Pending(_) => KnowledgeApiError::Pending,
            _ => KnowledgeApiError::Unavailable,
        })?;
    use hodei_evidence::IngestionOutcome;
    let (result, evidence_id) = match outcome {
        IngestionOutcome::Accepted { evidence_id, .. } => ("created", evidence_id.clone()),
        IngestionOutcome::AlreadyAccepted { evidence_id } => {
            ("already_accepted", evidence_id.clone())
        }
        IngestionOutcome::Revised { evidence_id, .. } => ("created", evidence_id.clone()),
        IngestionOutcome::Rejected { .. } => {
            audit_admission(
                state,
                context,
                &action,
                &subject.to_string(),
                AuditResult::Failed,
                correlation,
            );
            return Err(KnowledgeApiError::Unavailable);
        }
    };
    // The delivery is durable in the ledger; naming the account's
    // stream is what lets the projector (HSP-589) carry it into the
    // graph. The admission answers the acceptance, not the
    // projection: the query declares the lag until the projector
    // catches up, and a repetition registers the same stream again
    // without projecting twice -- the frontier deduplicates by
    // delivery.
    stores.projection_streams.register(account);
    audit_admission(state, context, &action, &subject.to_string(), AuditResult::Allowed, correlation);
    // The answer is built from the confirmed record, never from the
    // incoming payload or the profile grant: a repetition answers with
    // what was persisted the first time, verification included. A
    // record that cannot be read back is not an admission to report.
    let record = stores
        .evidence
        .get(&evidence_id)
        .await
        .map_err(|_| KnowledgeApiError::Unavailable)?
        .ok_or(KnowledgeApiError::Unavailable)?;
    // The accredited relation is read from the confirmed acceptance
    // event -- the claim that was persisted with this delivery -- not
    // from the profile's current grant, which may have moved since.
    // An acceptance whose event cannot be read back is not reported.
    let accredited_relation =
        persisted_accredited_relation(&ledger_port, account, &envelope).await?;
    Ok(admission_response(result, &record, accredited_relation))
}

/// The accredited relation the confirmed acceptance event persisted
/// for this delivery, when it persisted one.
///
/// The envelope is the one this admission delivered (its signature is
/// the only difference the ingest copy carries), so its stable key
/// finds the acceptance event the ledger confirmed. A profile that
/// grants no relation persists no claim, and the answer carries none.
async fn persisted_accredited_relation(
    ledger: &Arc<dyn hodei_evidence::ports::EventLedger>,
    account: &str,
    envelope: &IngestionEnvelope,
) -> Result<Option<String>, KnowledgeApiError> {
    use hodei_evidence::domain::event::{EventType, EvidencePayload};
    use hodei_evidence::domain::idempotency::IdempotencyKey;
    use hodei_evidence::ports::EventLedger as _;
    let key = IdempotencyKey::derive_claim(envelope);
    let stream = format!("tenant-{account}");
    let stored = ledger
        .find_by_idempotency_key(&stream, &key, &EventType::EvidenceAccepted)
        .await
        .map_err(|_| KnowledgeApiError::Unavailable)?
        .ok_or(KnowledgeApiError::Unavailable)?;
    let payload: EvidencePayload = stored
        .payload_as()
        .map_err(|_| KnowledgeApiError::Unavailable)?;
    Ok(accredited_relation_of(&payload))
}

/// The accredited relation a persisted acceptance payload carries.
fn accredited_relation_of(
    payload: &hodei_evidence::domain::event::EvidencePayload,
) -> Option<String> {
    payload
        .relation_claim
        .as_ref()
        .map(|claim| claim.relation.as_str().to_string())
}

/// The answer of an admission, from the confirmed record: its subject,
/// its digest and its persisted verification. The accredited relation
/// is the one the confirmed acceptance event persisted, which the
/// caller reads from the ledger and passes in.
fn admission_response(
    result: &'static str,
    record: &EvidenceRecord,
    accredited_relation: Option<String>,
) -> AdmissionResponse {
    AdmissionResponse {
        result,
        evidence_id: record.id().to_string(),
        subject: record
            .subject_refs()
            .first()
            .unwrap_or_else(|| record.tenant_hrn())
            .to_string(),
        digest: record.content().digest.to_string(),
        verification: record.verification().clone(),
        accredited_relation,
    }
}

/// The content store of an admission, over the store of the
/// deployment: the bytes are already there, and the pipeline verifies
/// the digest against them.
struct BlobContent(Arc<dyn BlobStore>);

impl BlobContent {
    fn new(store: Arc<dyn BlobStore>) -> Self {
        Self(store)
    }
}

#[async_trait::async_trait]
impl ContentStore for BlobContent {
    async fn put(&self, content: Vec<u8>) -> Result<ContentDigest, StoreError> {
        self.0
            .put(&content)
            .await
            .map_err(|error| StoreError::Unavailable(error.to_string()))
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Option<Vec<u8>>, StoreError> {
        match self.0.get(digest).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(BlobError::NotFound) => Ok(None),
            Err(error) => Err(StoreError::Unavailable(error.to_string())),
        }
    }

    async fn size(&self, digest: &ContentDigest) -> Result<Option<u64>, StoreError> {
        match self.0.length(digest).await {
            Ok(length) => Ok(Some(length)),
            Err(BlobError::NotFound) => Ok(None),
            Err(error) => Err(StoreError::Unavailable(error.to_string())),
        }
    }
}

/// Cedar decides on a subject. A decision that could not be taken is
/// not a permission, and neither is a denial.
pub(crate) fn authorize_subject(
    state: &AppState,
    context: &VerifiedContext,
    subject: &Hrn,
) -> Result<(), KnowledgeApiError> {
    let outcome = state
        .authorize_resource
        .execute_canonical(context.clone(), crate::actions::investigate(), subject)
        .map_err(|_| KnowledgeApiError::BadRequest("the subject is not a valid resource".into()))?;
    if outcome.allows_access() {
        Ok(())
    } else {
        Err(KnowledgeApiError::Forbidden)
    }
}

/// How an observability read was authorized (HSP-498).
///
/// The four tenant observability reads beside the knowledge surface
/// — audit history, artifact usage, contextual risk and runtime
/// observations — authenticate and scope by account in every
/// profile, exactly as they did before this contract. What they did
/// not do was ask Cedar, so two identities of one account could not
/// receive different decisions about them. This outcome is the small
/// shared seam those reads now decide through, before any store is
/// consulted; it reuses the one authorization circuit
/// ([`crate::authorization::AuthorizeResourceUseCase::execute_canonical`])
/// every other resource already decides through:
///
/// - [`ObservabilityReadAuthorization::Permitted`] — a Cedar bundle
///   is wired (the least-privilege profile) and it permits `action`
///   on `resource` for this principal.
/// - [`ObservabilityReadAuthorization::Refused`] — a bundle is wired
///   and the decision is a deny, an indeterminate evaluation, or a
///   resource the evaluator cannot model. All three refuse: only an
///   explicit permit reads, and the caller answers the same 403 for
///   each, so the refusal does not say which one it was.
/// - [`ObservabilityReadAuthorization::TenantMode`] — no non-default
///   authorizer is wired, so there is no bundle to decide with. The
///   read keeps its pre-HSP-498 tenant contract: authentication and
///   account scoping only, and every verified identity of the
///   account reads. That is the declared default of a deployment
///   composed without a Cedar bundle, not a silent fallback: it is
///   logged on every such read, and wiring a bundle — which flips
///   the same readiness bit the administrative gate reads — moves
///   the read to the least-privilege profile with no other change;
///   identities the bundle does not permit then receive 403.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObservabilityReadAuthorization {
    /// No authorizer is wired: the tenant contract applies (see the
    /// type documentation). Not a Cedar permit.
    TenantMode,
    /// A wired bundle permits the read.
    Permitted,
    /// A wired bundle denies it, or could not decide.
    Refused,
}

/// Decides an observability read before its store is consulted.
///
/// Tenant mode is read from the same readiness bit the administrative
/// gate uses to know a non-default authorizer was wired
/// ([`AppState::admin_surface_ready`]): a deployment that wired an
/// authenticator but no authorizer has no bundle to consult, and
/// pretending otherwise would turn every read into a refusal without
/// saying so. A hand-built state declares both ports at construction
/// and is therefore always in the least-privilege profile.
pub(crate) fn authorize_observability_read(
    state: &AppState,
    context: &VerifiedContext,
    action: ActionId,
    resource: &Hrn,
) -> ObservabilityReadAuthorization {
    if !state.admin_surface_ready() {
        tracing::warn!(
            "observability read served in tenant mode: no authorizer is wired, so no Cedar \
             decision is consulted; wire a bundle to enforce per-principal capabilities"
        );
        return ObservabilityReadAuthorization::TenantMode;
    }
    match state
        .authorize_resource
        .execute_canonical(context.clone(), action, resource)
    {
        Ok(outcome) if outcome.allows_access() => ObservabilityReadAuthorization::Permitted,
        _ => ObservabilityReadAuthorization::Refused,
    }
}

/// Decides the artifact-usage read before the registry is read (HSP-508).
///
/// The usage registry is keyed by (account, repository key, digest) with
/// no region, but the decision is taken on the catalog repository: the
/// descriptor resolved for the caller's account carries the real HRN —
/// region included — and its trusted scope (`namespace`, `tags`), exactly
/// the identity every other repository decision sees through
/// [`crate::authorization::AuthorizeResourceUseCase::execute_repository`].
/// A grant by HRN and a policy by namespace or tags therefore decide this
/// read the same way they decide the rest of the catalog. The synthetic
/// region-less identity this read decided on before HSP-508 is gone: a
/// grant written against it no longer permits here, and a migrating
/// deployment re-grants on the repository HRN or on its scope.
///
/// Fail closed: with a bundle wired, a repository the catalog cannot
/// resolve for this account, a missing catalog, or a scope that cannot
/// be built all refuse — there is no trusted identity to permit on.
/// Tenant mode consults no catalog and keeps the tenant contract, as
/// [`authorize_observability_read`] does.
pub(crate) async fn authorize_repository_usage_read(
    state: &AppState,
    context: &VerifiedContext,
    repository_key: &str,
) -> ObservabilityReadAuthorization {
    if !state.admin_surface_ready() {
        tracing::warn!(
            "observability read served in tenant mode: no authorizer is wired, so no Cedar \
             decision is consulted; wire a bundle to enforce per-principal capabilities"
        );
        return ObservabilityReadAuthorization::TenantMode;
    }
    let Some(reader) = state.catalog_reader.as_ref() else {
        tracing::warn!(
            "artifact usage refused: no catalog is wired, so no trusted repository identity \
             exists to decide on"
        );
        return ObservabilityReadAuthorization::Refused;
    };
    let descriptor = match reader
        .repository(context.account().as_str(), repository_key)
        .await
    {
        Ok(descriptor) => descriptor,
        Err(error) => {
            tracing::warn!(
                %error,
                "artifact usage refused: the repository could not be resolved for this account"
            );
            return ObservabilityReadAuthorization::Refused;
        }
    };
    match state.authorize_resource.execute_repository(
        context.clone(),
        crate::actions::read_repository(),
        &descriptor,
    ) {
        Ok(outcome) if outcome.allows_access() => ObservabilityReadAuthorization::Permitted,
        _ => ObservabilityReadAuthorization::Refused,
    }
}

/// Records the audit of a read that ended in an error.
fn audit_read(
    state: &AppState,
    context: &VerifiedContext,
    subject: &Hrn,
    error: &KnowledgeApiError,
    correlation: &str,
) {
    let outcome = match error {
        KnowledgeApiError::Forbidden => AuditResult::Denied,
        _ => AuditResult::Failed,
    };
    crate::handlers::freezes::audit(
        state,
        context,
        &crate::actions::investigate().to_string(),
        &subject.to_string(),
        outcome,
        correlation,
    );
}

/// Records the audit of an admission that ended.
fn audit_admission(
    state: &AppState,
    context: &VerifiedContext,
    action: &hodei_authz::model::ActionId,
    resource: &str,
    outcome: AuditResult,
    correlation: &str,
) {
    crate::handlers::freezes::audit(state, context, &action.to_string(), resource, outcome, correlation);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The projection lag is the delivered end minus the checkpoint,
    /// and a checkpoint past the delivered end is unread, never a
    /// saturated zero: contradictory positions degrade like a failed
    /// read (HSP-589 AC2 honesty).
    #[test]
    fn a_checkpoint_beyond_the_delivered_head_is_unread_not_zero() {
        // Nothing delivered, nothing projected: caught up.
        assert_eq!(projection_lag_of(None, None), Some(0));
        assert_eq!(projection_lag_of(Some(0), None), Some(0));
        // Caught up exactly: checkpoint is the next position to project.
        assert_eq!(projection_lag_of(Some(3), Some(2)), Some(0));
        // Behind: delivered end minus checkpoint.
        assert_eq!(projection_lag_of(Some(1), Some(2)), Some(2));
        assert_eq!(projection_lag_of(None, Some(2)), Some(3));
        // The checkpoint claims more than was ever delivered: the
        // stores disagree, so the lag is unknown -- never zero.
        assert_eq!(projection_lag_of(Some(5), Some(2)), None);
        assert_eq!(projection_lag_of(Some(1), None), None);
    }

    fn record(id: &str, content: &str) -> EvidenceRecord {
        let tenant = Hrn::from_string("hrn:hodei:artifacts:eu:acme:artifact/repo/sha256-abc")
            .expect("an hrn");
        EvidenceRecord::builder(EvidenceId::new(id.to_string()), tenant.clone())
            .subjects(vec![tenant])
            .producer(Producer::new("admission", "principal-1"))
            .evidence_type(EvidenceType::Sbom)
            .content(hodei_evidence::domain::content::ContentRef::by_digest(
                ContentDigest::sha256(content.to_string()),
            ))
            .verification(EvidenceVerification::unverified())
            .build()
    }

    /// A support recorded under a record identity resolves to that
    /// record, however many records share its content digest.
    #[test]
    fn a_record_identity_support_resolves_to_its_record() {
        let first = record("evd-first", "aa");
        let second = record("evd-second", "aa");
        let by_identity = std::collections::BTreeMap::from([
            (first.id().to_string(), first.clone()),
            (second.id().to_string(), second.clone()),
        ]);
        let by_digest = std::collections::BTreeMap::from([(
            first.content().digest.to_string(),
            vec![first.clone(), second],
        )]);
        match resolve_support("evd-second", &by_identity, &by_digest) {
            SupportResolution::Record(found) => assert_eq!(found.id().as_str(), "evd-second"),
            _ => panic!("a record identity resolves exactly"),
        }
    }

    /// A historical digest citation held by several records stays
    /// indeterminate; held by one, it resolves to that one.
    #[test]
    fn a_digest_citation_is_indeterminate_when_several_records_hold_it() {
        let first = record("evd-first", "aa");
        let second = record("evd-second", "aa");
        let digest = first.content().digest.to_string();
        let by_identity = std::collections::BTreeMap::new();
        let several = std::collections::BTreeMap::from([(
            digest.clone(),
            vec![first.clone(), second.clone()],
        )]);
        assert!(matches!(
            resolve_support(&digest, &by_identity, &several),
            SupportResolution::Indeterminate
        ));
        let one = std::collections::BTreeMap::from([(digest.clone(), vec![first.clone()])]);
        match resolve_support(&digest, &by_identity, &one) {
            SupportResolution::Record(found) => assert_eq!(found.id().as_str(), "evd-first"),
            _ => panic!("a sole holder resolves the historical citation"),
        }
        assert!(matches!(
            resolve_support("sha256:absent", &by_identity, &one),
            SupportResolution::Absent
        ));
    }

    /// C: holder counts are per subject. The same record's digest is
    /// sole-held over one subject and shared over another; each
    /// subject's relations are weighed against its own count.
    #[test]
    fn digest_holders_are_counted_per_subject() {
        let held = record("evd-held", "aa");
        let other = record("evd-other", "aa");
        let digest = held.content().digest.clone();
        let over_a = vec![held.clone()];
        let over_b = vec![held.clone(), other.clone()];
        assert_eq!(digest_holders_of(&over_a, &digest), 1);
        assert_eq!(digest_holders_of(&over_b, &digest), 2);
        let support = digest.to_string();
        assert!(support_names_record(
            &support,
            &held,
            digest_holders_of(&over_a, &digest)
        ));
        assert!(!support_names_record(
            &support,
            &held,
            digest_holders_of(&over_b, &digest)
        ));
        assert!(support_names_record(
            "evd-held",
            &held,
            digest_holders_of(&over_b, &digest)
        ));
    }

    /// D: the accredited relation read off a persisted acceptance
    /// payload is the claim it recorded, or none when it recorded
    /// none -- never a grant looked up elsewhere.
    #[test]
    fn the_accredited_relation_comes_from_the_persisted_claim() {
        use hodei_evidence::domain::event::EvidencePayload;
        use hodei_evidence::domain::graph::{NodeKind, RelationClaim, RelationType};
        let tenant = Hrn::from_string("hrn:hodei:artifacts:eu:acme:artifact/repo/sha256-abc")
            .expect("an hrn");
        let with_claim = EvidencePayload {
            evidence_id: EvidenceId::new("evd-1"),
            tenant_hrn: tenant.clone(),
            subjects: vec![tenant.clone()],
            content_digest: "sha256:aa".into(),
            record_id: None,
            supersedes: None,
            relation_claim: Some(RelationClaim {
                relation: RelationType::DescribedBy,
                from: tenant.clone(),
                to: tenant.clone(),
                from_kind: NodeKind::Artifact,
                to_kind: NodeKind::Evidence,
            }),
        };
        assert_eq!(
            accredited_relation_of(&with_claim).as_deref(),
            Some("described_by")
        );
        let without_claim = EvidencePayload {
            relation_claim: None,
            ..with_claim
        };
        assert_eq!(accredited_relation_of(&without_claim), None);
    }

    /// The detail accredits a digest-named relation only to the sole
    /// holder of the digest.
    #[test]
    fn a_digest_support_names_only_the_sole_holder() {
        let held = record("evd-held", "aa");
        let digest = held.content().digest.to_string();
        assert!(support_names_record("evd-held", &held, 2));
        assert!(support_names_record(&digest, &held, 1));
        assert!(!support_names_record(&digest, &held, 2));
        assert!(!support_names_record("evd-other", &held, 1));
    }

    /// The admission answer carries what the confirmed record holds --
    /// subject, digest and persisted verification -- nothing taken
    /// from the incoming payload or the profile grant.
    #[test]
    fn the_admission_answer_comes_from_the_confirmed_record() {
        let held = record("evd-held", "aa");
        let response = admission_response("already_accepted", &held, Some("described_by".into()));
        assert_eq!(response.evidence_id, "evd-held");
        assert_eq!(response.subject, held.tenant_hrn().to_string());
        assert_eq!(response.digest, held.content().digest.to_string());
        assert_eq!(response.verification, held.verification().clone());
        assert_eq!(response.result, "already_accepted");
    }

    /// A continuation that is not a cursor of this contract is a bad
    /// request, and a cursor of a moved result is a conflict: the two
    /// answers are different on purpose.
    #[test]
    fn cursor_refusals_map_to_their_own_answers() {
        assert_eq!(
            KnowledgeApiError::from(CursorError::Malformed),
            KnowledgeApiError::BadRequest("the continuation is not well formed".to_string())
        );
        assert_eq!(
            KnowledgeApiError::from(CursorError::Moved),
            KnowledgeApiError::Moved
        );
    }
}
