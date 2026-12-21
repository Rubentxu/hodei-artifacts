//! The runtime observations of an artifact, read by its owner.
//!
//! The producer already exists: the deployment collector (HSP-475)
//! admits one `DeploymentObservation` evidence per (Deployment,
//! container) whose effective digest a running pod's `imageID`
//! resolved, and the projector carries its accredited relation into
//! the graph as an asserted `DeployedAs` edge from the artifact to
//! the deployment. This surface only publishes what was admitted:
//! it admits nothing, withdraws nothing and touches neither the
//! collector nor the projector.
//!
//! # Whose observations, and whose they are not
//!
//! The account is the verified principal's, always, exactly like
//! artifact usage and the contextual risk assessment beside this
//! route: there is no parameter to name another account. The
//! selector is `artifact_hrn` — the canonical HRN of the artifact —
//! the same selector the risk assessment reads and the same subject
//! shape the bounded knowledge query walks. It is chosen over the
//! (repository, digest) pair artifact usage reads because an
//! artifact's identity in the graph is its HRN, region included:
//! the pair alone does not name one graph subject, while the HRN
//! does, and the evidence of a subject is read under the account
//! the HRN carries. A well-formed HRN of another account is never
//! read through its own tenant: it answers the same honest empty
//! as an artifact of the caller with no admitted observation, so
//! foreign, missing and unobserved artifacts are indistinguishable
//! here. There is no existence oracle beyond what the caller's own
//! query already reveals.
//!
//! # Authorization within the account (HSP-498)
//!
//! Tenant scoping is not the whole contract. For an artifact of the
//! caller's own account, the least-privilege profile — a Cedar
//! bundle wired — also requires a permit for the `Investigate`
//! action on the artifact subject itself (the same question the
//! bounded knowledge query asks about a subject, whose
//! `DeployedAs` edges this surface lists), decided before the
//! graph or the evidence store is consulted, so two identities of
//! the same account can receive different answers; a deny and an
//! indeterminate evaluation both refuse with 403. Without a wired
//! bundle the read keeps the tenant contract above — every
//! verified identity of the account reads its own artifacts —
//! which is the declared default of that profile, not a silent
//! fallback (see `knowledge::authorize_observability_read`):
//! wiring a bundle is the transition for existing deployments, and
//! the permit above is the grant to add to it. An artifact of
//! another account never reaches the Cedar question: the tenant
//! gate answers the honest empty first, without consulting a
//! store, because deciding on a foreign HRN could only leak
//! through its refusal. This gate was never about leakage between
//! accounts: the tenant gate already prevents that, in both
//! profiles.
//!
//! # What is listed, and what expiry means
//!
//! Only asserted supports count as observed: an entry appears only
//! when a `DeployedAs` edge of the projected graph still asserts
//! the artifact deployed as that deployment and the evidence
//! sustaining it is, in its current admitted content, an
//! `observed` deployment observation. The withdrawn history is not
//! listed: a withdrawal removes the support, and with it the entry.
//!
//! An observation that merely expired (`expires_at` in the past)
//! is declared expired — `expired: true`, state still `observed` —
//! never withdrawn and never hidden: in this version expiry does
//! not withdraw the edge it supports, so the edge outlives its
//! freshness and says so. Expiry is not withdrawal.
//!
//! The admitted observation is the immutable fact; the collector's
//! renewable presence (HSP-590) is extended over it here — last
//! confirmation and expiry move to the kept heartbeat — and expiry
//! is judged by the one shared rule
//! (`hodei_evidence::application::knowledge::validity_expired`, the
//! same predicate the graph freshness dimension applies to the
//! record), so a stable deployment stays current past its first
//! TTL and both views expire at the same instant when
//! confirmations stop. Presence is process-local: after a restart
//! the view falls back to the fact's own expiry until the
//! collector re-confirms, and says so in the limitations.
//!
//! # Coverage, declared with the inventory's own limits
//!
//! The configured deployment inventory (cluster, namespaces, TTL)
//! bounds what an absence may mean. With no inventory configured
//! the answer is always partial and says the inventory is not
//! configured — never a complete empty. With one configured, a
//! non-empty asserted set with every support resolved is complete
//! within that scope; an empty answer is always partial and says
//! the absence is unknown, not observed-absent — never a complete
//! empty either. Completeness never extends to deployments
//! the collector does not poll.

use std::collections::{BTreeMap, BTreeSet};

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use hodei_evidence::domain::evidence::{EvidenceRecord, EvidenceType, EvidenceVerification};
use hodei_evidence::domain::graph::{GraphRelation, RelationType};
use hodei_evidence::application::knowledge::validity_expired;
use hodei_evidence::domain::standards::deployment_observation::{
    DeploymentObservation, DeploymentObservationState,
};
use hodei_evidence::ports::EvidenceStore;
use hodei_evidence::ports::graph::GraphQuery;
use kernel::Hrn;

use crate::app_state::AppState;
use crate::deployment_collector::DeploymentPresence;
use crate::handlers::knowledge::{
    DeploymentInventoryScope, ObservabilityReadAuthorization, ProducerView,
    authorize_observability_read,
};
use crate::handlers::{Authentication, error_body, the_context};

/// What can fail in a runtime-observations read.
#[derive(Debug)]
pub enum RuntimeObservationsApiError {
    /// The request could not be authenticated.
    Unauthorized,
    /// The request was not coherent: the artifact selector missing,
    /// empty or malformed.
    BadRequest(String),
    /// The principal is authenticated and the artifact is of its
    /// own account, but Cedar did not permit this read (deny, or a
    /// decision that could not be taken): in the least-privilege
    /// profile only a permit reads. In tenant mode, and for an
    /// artifact of another account, this answer is unreachable.
    Forbidden,
    /// The evidence context or a store could not answer.
    Unavailable,
}

impl IntoResponse for RuntimeObservationsApiError {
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
                    "the principal may not read the runtime observations",
                ),
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                error_body("unavailable", "the runtime observations are not available"),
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

impl From<Authentication> for RuntimeObservationsApiError {
    fn from(error: Authentication) -> Self {
        match error {
            Authentication::Unauthorized => Self::Unauthorized,
            Authentication::Unavailable => Self::Unavailable,
        }
    }
}

/// How the observations are asked for. The account is deliberately
/// absent: it comes from the verified principal, and a query naming
/// another one cannot redirect the read.
#[derive(Debug, serde::Deserialize, utoipa::IntoParams)]
pub struct RuntimeObservationsQuery {
    /// The artifact to read the admitted runtime observations of, as
    /// a canonical HRN. Required: absent, empty or malformed is a
    /// 400. A well-formed HRN of another account reads as the same
    /// honest empty as an unobserved artifact of the caller.
    #[serde(default)]
    pub artifact_hrn: Option<String>,
}

/// The owner of a deployment, in the words of its labels and
/// annotations. Absent is unknown (`null`), never invented.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct RuntimeObservationOwnerView {
    /// `app.kubernetes.io/name`.
    #[schema(required = true)]
    pub app_name: Option<String>,
    /// `app.kubernetes.io/instance`.
    #[schema(required = true)]
    pub instance: Option<String>,
    /// `app.kubernetes.io/managed-by`.
    #[schema(required = true)]
    pub managed_by: Option<String>,
    /// The Helm release (`meta.helm.sh/release-name` annotation).
    #[schema(required = true)]
    pub helm_release: Option<String>,
    /// The Helm release namespace (`meta.helm.sh/release-namespace`).
    #[schema(required = true)]
    pub helm_namespace: Option<String>,
}

/// One admitted deployment observation still asserted in the graph.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct RuntimeObservationView {
    /// The deployment the artifact is deployed as: the deployment
    /// node the asserted `DeployedAs` edge reaches.
    pub deployment_hrn: String,
    /// The cluster the deployment runs in, in the deployment's own
    /// name, from the admitted observation.
    pub cluster: String,
    /// The namespace of the deployment.
    pub namespace: String,
    /// The name of the deployment.
    pub deployment_name: String,
    /// The container this observation is about.
    pub container: String,
    /// The Kubernetes UID of the deployment.
    pub uid: String,
    /// The effective digest, `sha256:<64 hex>`, accredited only
    /// from a running pod's `imageID`.
    pub effective_digest: String,
    /// `spec` image verbatim. It accredits nothing by itself; it
    /// travels so the distance to the effective digest stays
    /// visible.
    pub desired_image: String,
    /// How the effective digest was provenanced:
    /// `pinned-in-spec` or `resolved-by-running-pod`.
    pub digest_provenance: String,
    /// The `imageID` of the running pod, verbatim.
    pub effective_image_id: String,
    /// The pods that resolved the digest, sorted.
    pub pod_names: Vec<String>,
    /// `metadata.generation` of the deployment, when the API said
    /// it.
    #[schema(required = true)]
    pub generation: Option<u64>,
    /// `deployment.kubernetes.io/revision`, when annotated.
    #[schema(required = true)]
    pub deployment_revision: Option<String>,
    /// When this (deployment, container, digest) was first seen.
    pub first_seen_at: String,
    /// When it was last seen: the instant of the observation.
    pub last_seen_at: String,
    /// When this observation stops being asserted (its TTL). Past
    /// this instant the observation is expired — declared in
    /// `expired` — and expiry does not withdraw its edge.
    pub expires_at: String,
    /// Whether the observation's TTL has run out at answer time.
    /// An expired observation is stated, never presented as
    /// withdrawn or current.
    pub expired: bool,
    /// The state of the observation in the evidence currently
    /// admitted: `observed` for every listed entry. Withdrawn
    /// observations are not listed; their history is out of this
    /// answer, declared in the limitations.
    pub state: String,
    /// Who owns the deployment, in its own labels and annotations.
    pub owner: RuntimeObservationOwnerView,
    /// Who admitted the evidence: the producer the record names,
    /// with the verification the admission carried. Accredited from
    /// the admitted record, never invented here.
    pub producer: ProducerView,
    /// How far the verification of the admitted evidence goes.
    pub verification: EvidenceVerification,
    /// The identity of the admitted evidence record sustaining
    /// this observation.
    pub evidence_id: String,
}

/// The configured deployment inventory bounding this answer.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct RuntimeInventoryScopeView {
    /// The cluster the observations are attributed to.
    pub cluster: String,
    /// The namespace allowlist the collector polls.
    pub namespaces: Vec<String>,
    /// How long an observation is asserted, in seconds.
    pub ttl_secs: u64,
}

/// The admitted runtime observations of one artifact of the
/// caller's account, with the inventory scope and the coverage
/// declared beside them.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct RuntimeObservationsView {
    /// The account taken from the verified principal, never from
    /// request parameters.
    pub account: String,
    /// The artifact the observations were read for, as asked.
    pub artifact_hrn: String,
    /// The observations still asserted in the projected graph for
    /// this artifact, only ever `observed`: expired ones are
    /// declared in their own `expired` flag, withdrawn ones are
    /// not listed.
    pub observations: Vec<RuntimeObservationView>,
    /// How many observations the answer carries.
    pub observation_count: usize,
    /// The configured deployment inventory, when one is: the
    /// cluster and namespaces the collector actually observes and
    /// how long an observation is asserted. `null` when no
    /// inventory is configured.
    #[schema(required = true)]
    pub inventory_scope: Option<RuntimeInventoryScopeView>,
    /// Whether a deployment inventory is configured at all. An
    /// unconfigured inventory never answers complete.
    pub inventory_configured: bool,
    /// The coverage of the answer: `complete` within the configured
    /// inventory only for a non-empty answer with every asserted
    /// support resolved, `partial` with the reasons in
    /// `coverage_missing` otherwise — always partial when no
    /// inventory is configured or no observation is listed.
    pub coverage: &'static str,
    /// Why the answer is partial, one reason per cause. Empty only
    /// when the coverage is complete.
    pub coverage_missing: Vec<String>,
    /// The limits of this read, declared one by one.
    pub limitations: Vec<String>,
}

/// One asserted edge resolved to its admitted record and content.
struct ResolvedRuntimeObservation {
    /// The deployment node the relation reaches.
    deployment: Hrn,
    /// The admitted evidence sustaining the relation.
    record: EvidenceRecord,
    /// The observation the admitted content carries.
    observation: DeploymentObservation,
}

/// The declared limits of this read.
fn runtime_limitations() -> Vec<String> {
    vec![
        "only asserted supports are listed as observed: a withdrawn observation removes its support and is not listed; the withdrawn history is out of this answer".to_string(),
        "an expired observation (expires_at in the past) is declared expired and does not withdraw its DeployedAs edge in this version: expiry is not withdrawal".to_string(),
        "presence is renewed by the collector heartbeat before expiry and judged with the graph freshness view by the same rule, so both views expire at the same instant; presence is process-local: after a restart this view falls back to the admitted fact expiry until the collector re-confirms".to_string(),
        "absence of a listed observation is unknown, not observed-absent: no observation is listed for this artifact within the configured inventory scope, and that is not proof the artifact is not running, inside or outside that scope".to_string(),
        "the effective digest is accredited only from a running pod's imageID; the desired image never accredits it".to_string(),
        "the producer and verification are those the admitted evidence record names; nothing is accredited beyond them".to_string(),
    ]
}

/// The inventory reason every partial answer without a configured
/// inventory carries.
fn inventory_not_configured_reason() -> String {
    "deployment inventory not configured: no collector scope (cluster, namespaces, ttl) is \
     configured for this deployment; the absence of observations is unknown, not \
     observed-absent"
        .to_string()
}

/// The reason an empty answer within a configured inventory is
/// partial: the graph was measured, the deployments were not —
/// absence stays unknown, never observed-absent. This is the
/// bounded knowledge query's deployment-inventory reason, carried
/// here so an own, foreign or missing artifact answers the same
/// honest partial empty.
fn inventory_absence_reason(scope: &DeploymentInventoryScope) -> String {
    format!(
        "deployment inventory (cluster {}, namespaces [{}], ttl {}s): no runtime observation \
         is listed for this artifact within the configured inventory scope; absence is \
         unknown, not observed-absent",
        scope.cluster,
        scope.namespaces.join(", "),
        scope.ttl_secs
    )
}

/// Projects the resolved observations of one artifact into the
/// answer, after the tenant gate.
///
/// The gate is inside the projection, not only in the handler: an
/// artifact of another account projects the same honest empty as
/// an unobserved artifact of the caller, whatever was resolved for
/// it, and the configured scope is still declared beside the
/// empty. Expired entries keep state `observed` with `expired`
/// set; withdrawn entries never list.
///
/// `presence`, when given, is extended over each admitted fact
/// (HSP-590) before judging it, and expiry is the shared rule the
/// graph freshness dimension uses (`validity_expired`): the view
/// and the graph expire at the same instant.
fn project_runtime_observations(
    account: &str,
    subject: &Hrn,
    resolved: Vec<ResolvedRuntimeObservation>,
    missing: Vec<String>,
    scope: Option<&DeploymentInventoryScope>,
    now: DateTime<Utc>,
    presence: Option<&DeploymentPresence>,
) -> RuntimeObservationsView {
    let foreign = subject.account_id() != account;
    let mut observations: Vec<RuntimeObservationView> = Vec::new();
    if !foreign {
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        for entry in resolved {
            if entry.observation.state != DeploymentObservationState::Observed {
                continue;
            }
            if !seen.insert((entry.record.id().to_string(), entry.deployment.to_string())) {
                continue;
            }
            let extended;
            let observation = match presence {
                Some(presence) => {
                    extended = presence.extend_observation(
                        &entry.observation,
                        entry.record.id().as_str(),
                    );
                    &extended
                }
                None => &entry.observation,
            };
            let record = &entry.record;
            observations.push(RuntimeObservationView {
                deployment_hrn: entry.deployment.to_string(),
                cluster: observation.cluster.clone(),
                namespace: observation.namespace.clone(),
                deployment_name: observation.name.clone(),
                container: observation.container.clone(),
                uid: observation.uid.clone(),
                effective_digest: observation.effective_digest.clone(),
                desired_image: observation.desired_image.clone(),
                digest_provenance: observation.digest_provenance.as_str().to_string(),
                effective_image_id: observation.effective_image_id.clone(),
                pod_names: observation.pod_names.clone(),
                generation: observation.generation,
                deployment_revision: observation.deployment_revision.clone(),
                first_seen_at: observation.first_seen_at.to_rfc3339(),
                last_seen_at: observation.last_seen_at.to_rfc3339(),
                expires_at: observation.expires_at.to_rfc3339(),
                expired: validity_expired(observation.expires_at, now),
                state: observation.state.as_str().to_string(),
                owner: RuntimeObservationOwnerView {
                    app_name: observation.owner.app_name.clone(),
                    instance: observation.owner.instance.clone(),
                    managed_by: observation.owner.managed_by.clone(),
                    helm_release: observation.owner.helm_release.clone(),
                    helm_namespace: observation.owner.helm_namespace.clone(),
                },
                producer: ProducerView {
                    kind: record.producer().kind.clone(),
                    id: record.producer().id.clone(),
                    version: record.producer().version.clone(),
                },
                verification: record.verification().clone(),
                evidence_id: record.id().to_string(),
            });
        }
        observations.sort_by(|left, right| {
            (
                &left.deployment_hrn,
                &left.container,
                &left.effective_digest,
            )
                .cmp(&(
                    &right.deployment_hrn,
                    &right.container,
                    &right.effective_digest,
                ))
        });
    }

    let mut coverage_missing: Vec<String> = Vec::new();
    if scope.is_none() {
        coverage_missing.push(inventory_not_configured_reason());
    } else if observations.is_empty() {
        // Never complete in an empty answer: with a configured
        // inventory and zero listed observations the absence is
        // unknown, not observed-absent — for an own unobserved
        // artifact exactly as for a foreign or missing one, so
        // the empty carries no existence oracle.
        coverage_missing.push(inventory_absence_reason(scope.unwrap()));
    }
    if !foreign {
        coverage_missing.extend(missing);
    }

    RuntimeObservationsView {
        account: account.to_string(),
        artifact_hrn: subject.to_string(),
        observation_count: observations.len(),
        observations,
        inventory_scope: scope.map(|scope| RuntimeInventoryScopeView {
            cluster: scope.cluster.clone(),
            namespaces: scope.namespaces.clone(),
            ttl_secs: scope.ttl_secs,
        }),
        inventory_configured: scope.is_some(),
        coverage: if coverage_missing.is_empty() {
            "complete"
        } else {
            "partial"
        },
        coverage_missing,
        limitations: runtime_limitations(),
    }
}

/// `GET /api/v1/runtime/observations`
///
/// The deployment observations admitted for one artifact of the
/// caller's own account and still asserted in the projected graph:
/// effective digest, instants, deployment, TTL and expiry, owner,
/// and the producer and verification the admitted evidence names,
/// with the configured inventory scope and the coverage declared
/// beside them. The account comes from the verified credential
/// and there is no parameter to name another one.
#[utoipa::path(
    get,
    path = "/api/v1/runtime/observations",
    tag = "runtime",
    summary = "Consultar las observaciones de despliegue admitidas y aún asertadas de un artefacto de la cuenta del solicitante",
    description = "Requiere una credencial Bearer verificada; la cuenta procede del principal verificado y no hay parámetro para nombrar otra. `artifact_hrn` es obligatorio y debe ser un HRN canónico de artefacto de este servicio (`hodei/artifacts/artifact/...`): sin él, vacío, mal formado o de otro tipo responde 400 con la forma de la casa. Un HRN bien formado de otra cuenta nunca se lee con su tenant: responde el mismo vacío honesto que un artefacto propio sin observaciones admitidas, sin oráculo de existencia. Cada observación listada procede de una arista `DeployedAs` aún asertada en el grafo proyectado cuyo soporte admitido es, en su contenido vigente, una observación `observed` del inventario de despliegues: digest efectivo acreditado solo desde el `imageID` de un pod en ejecución (la imagen deseada viaja literal y no acredita nada), `first_seen_at`, `last_seen_at`, `expires_at` con su marca `expired` cuando el TTL ya venció — expirada se declara expirada, nunca retirada, y la expiración no retira la arista en esta versión —, despliegue (cluster, namespace, nombre, contenedor), dueño según etiquetas y anotaciones, y el productor con la verificación que el registro admitido nombra. La retirada no se lista: retirar elimina el soporte y con él la entrada; el historial de retirada queda fuera de esta respuesta y se declara en las limitaciones. Cobertura honesta: con inventario configurado (cluster, namespaces y TTL declarados en `inventory_scope`), una respuesta no vacía con todos los soportes resueltos es completa dentro de ese alcance; una respuesta vacía es siempre parcial —también con inventario configurado— y declara en `coverage_missing` que la ausencia es desconocida y no ausencia observada, nunca un completo vacío; sin inventario configurado es siempre parcial y lo declara; un soporte asertado que no resuelve a su evidencia o a su contenido deja la respuesta parcial con la razón en `coverage_missing`. La ausencia de observaciones listadas es desconocida, no ausencia observada: que ninguna observación esté listada no prueba que el artefacto no corra, ni dentro ni fuera del alcance configurado. Autorización dentro de la cuenta: para un artefacto de la propia cuenta, con un bundle Cedar cableado (perfil de mínimo privilegio) exige además el permiso `Investigate` del servicio Artifacts sobre el artefacto mismo, resuelto antes de consultar el grafo, el almacén de evidencia o siquiera el contexto de evidencia —denegación o decisión indeterminada: 403, y dos identidades de la misma cuenta pueden recibir respuestas distintas—; sin bundle cableado rige el modo tenant (solo autenticación y alcance de cuenta: cualquier identidad verificada de la cuenta lee sus propios artefactos), que es el comportamiento por defecto declarado de ese perfil: cablear un bundle es la transición, y ese permiso es el grant que hay que añadir. Un artefacto de otra cuenta ni siquiera llega a la pregunta Cedar: la puerta tenant responde el vacío honesto sin consultar ningún almacén, para que una denegación no se convierta en oráculo, y con el contexto sin cablear la respuesta sigue siendo el mismo 503 para el artefacto propio permitido y para el ajeno.",
    security(("bearer_auth" = [])),
    params(RuntimeObservationsQuery),
    responses(
        (status = 200, description = "Las observaciones de despliegue admitidas y aún asertadas del artefacto de la cuenta del solicitante — digest efectivo, instantes, despliegue, TTL y expiración declarada, dueño, productor y verificación acreditados — con el alcance del inventario configurado y la cobertura declaradas; vacío honesto con cobertura para un artefacto sin observaciones, inexistente o ajeno.", body = RuntimeObservationsView, content_type = "application/json"),
        (status = 400, description = "Falta `artifact_hrn`, viene vacío, no es un HRN canónico o no nombra un artefacto de este servicio; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Con bundle Cedar cableado y un artefacto de la propia cuenta, el permiso `Investigate` sobre el artefacto no fue concedido (denegación o decisión indeterminada), resuelto antes de consultar el contexto de evidencia; en modo tenant sin bundle, y para un artefacto de otra cuenta, esta respuesta no se produce; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El contexto de evidencia no está cableado en este deployment, o el grafo o el almacén de evidencia no respondieron; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn get_runtime_observations(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<RuntimeObservationsQuery>,
) -> Result<Json<RuntimeObservationsView>, RuntimeObservationsApiError> {
    let context = the_context(&state, &headers).await?;
    let asked = query
        .artifact_hrn
        .filter(|hrn| !hrn.trim().is_empty())
        .ok_or_else(|| {
            RuntimeObservationsApiError::BadRequest("the artifact_hrn is required".to_string())
        })?;
    let subject = Hrn::from_string(asked.trim()).ok_or_else(|| {
        RuntimeObservationsApiError::BadRequest(
            "the artifact_hrn is not a canonical HRN".to_string(),
        )
    })?;
    if subject.partition() != "hodei"
        || subject.service() != "artifacts"
        || subject.resource_type() != "artifact"
    {
        return Err(RuntimeObservationsApiError::BadRequest(
            "the artifact_hrn does not name an artifact of this service".to_string(),
        ));
    }
    let account = context.account().as_str().to_owned();
    // Authorization within the account (HSP-498): for an artifact of
    // the caller's own account, the Cedar decision on the artifact
    // itself is taken before the evidence context is even looked
    // at — in the least-privilege profile only a permit for
    // `Investigate` reads; tenant mode keeps the contract above. An
    // artifact of another account never reaches this question: the
    // tenant gate below answers the honest empty without consulting
    // a store or the authorizer, so its refusal cannot become an
    // oracle, and an unwired context still answers the same 503 for
    // the permitted own artifact and the foreign one.
    if subject.account_id() == account.as_str()
        && authorize_observability_read(
            &state,
            &context,
            crate::actions::investigate(),
            &subject,
        ) == ObservabilityReadAuthorization::Refused
    {
        return Err(RuntimeObservationsApiError::Forbidden);
    }
    let stores = state
        .knowledge
        .as_ref()
        .ok_or(RuntimeObservationsApiError::Unavailable)?;
    let scope = stores.deployment_inventory.as_ref();
    let now = state.identity.now();

    // A subject of another account is never read through its own
    // tenant: the projection answers the same honest empty, with
    // the scope declared, and no store is asked about it.
    if subject.account_id() != account.as_str() {
        return Ok(Json(project_runtime_observations(
            &account,
            &subject,
            Vec::new(),
            Vec::new(),
            scope,
            now,
            Some(&stores.presence),
        )));
    }

    let relations = stores
        .graph
        .relations_from(&subject, &subject)
        .await
        .map_err(|_| RuntimeObservationsApiError::Unavailable)?;
    let asserted: Vec<&GraphRelation> = relations
        .iter()
        .filter(|relation| {
            relation.relation == RelationType::DeployedAs && relation.from == subject
        })
        .collect();
    if asserted.is_empty() {
        return Ok(Json(project_runtime_observations(
            &account,
            &subject,
            Vec::new(),
            Vec::new(),
            scope,
            now,
            Some(&stores.presence),
        )));
    }

    // The evidence of the subject, read once: the map that
    // resolves the support a relation names — the graph keeps the
    // support under the content digest of the evidence that said
    // it — to the record that was admitted, exactly as the bounded
    // knowledge query resolves it.
    let records = stores
        .evidence
        .evidence_of_subject(&account, &subject)
        .await
        .map_err(|_| RuntimeObservationsApiError::Unavailable)?;
    let mut by_digest: BTreeMap<String, EvidenceRecord> = BTreeMap::new();
    let mut by_identity: BTreeMap<String, EvidenceRecord> = BTreeMap::new();
    for record in records {
        by_digest
            .entry(record.content().digest.to_string())
            .and_modify(|held| {
                if (record.recorded_at(), record.id().as_str())
                    > (held.recorded_at(), held.id().as_str())
                {
                    *held = record.clone();
                }
            })
            .or_insert(record.clone());
        by_identity.insert(record.id().to_string(), record);
    }

    let mut resolved: Vec<ResolvedRuntimeObservation> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for relation in asserted {
        let support = relation.evidence_id.to_string();
        let record = by_identity
            .get(&support)
            .or_else(|| by_digest.get(&support));
        let Some(record) = record else {
            missing.push(format!(
                "asserted DeployedAs support for {} could not be resolved to its admitted evidence record",
                relation.to
            ));
            continue;
        };
        if record.evidence_type() != &EvidenceType::DeploymentObservation {
            missing.push(format!(
                "asserted DeployedAs support for {} is not a deployment observation evidence",
                relation.to
            ));
            continue;
        }
        let bytes = match stores.blob.get(&record.content().digest).await {
            Ok(bytes) => bytes,
            Err(_) => {
                missing.push(format!(
                    "the admitted content sustaining {} could not be read",
                    relation.to
                ));
                continue;
            }
        };
        let observation: DeploymentObservation = match serde_json::from_slice(&bytes) {
            Ok(observation) => observation,
            Err(_) => {
                missing.push(format!(
                    "the admitted content sustaining {} is not a deployment observation",
                    relation.to
                ));
                continue;
            }
        };
        if observation.validate().is_err() {
            missing.push(format!(
                "the admitted observation sustaining {} does not satisfy its contract",
                relation.to
            ));
            continue;
        }
        resolved.push(ResolvedRuntimeObservation {
            deployment: relation.to.clone(),
            record: record.clone(),
            observation,
        });
    }

    Ok(Json(project_runtime_observations(
        &account, &subject, resolved, missing, scope, now, Some(&stores.presence),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trust::hrn::artifact_hrn;
    use chrono::TimeZone;
    use hodei_evidence::ContentDigest;
    use hodei_evidence::domain::content::ContentRef;
    use hodei_evidence::domain::evidence::{EvidenceId, EvidenceVerification, Producer};
    use hodei_evidence::domain::standards::deployment_observation::{
        DEPLOYMENT_OBSERVATION_SCHEMA, DeploymentOwner, DigestProvenance,
    };

    const ACCOUNT: &str = "acme";

    fn moment(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_767_322_800 + secs, 0)
            .single()
            .expect("a moment")
    }

    fn hex64(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn subject() -> Hrn {
        artifact_hrn("eu", ACCOUNT, "widgets", &ContentDigest::sha256(hex64('a')))
    }

    fn deployment_hrn() -> Hrn {
        Hrn::with_region(
            "hodei".to_string(),
            "artifacts".to_string(),
            "eu".to_string(),
            ACCOUNT.to_string(),
            "deployment".to_string(),
            "hodei-lab/fabric-dev/Deployment/controller".to_string(),
        )
    }

    fn observation(
        state: DeploymentObservationState,
        expires_at_secs: i64,
    ) -> DeploymentObservation {
        DeploymentObservation {
            schema: DEPLOYMENT_OBSERVATION_SCHEMA.to_string(),
            cluster: "hodei-lab".to_string(),
            namespace: "fabric-dev".to_string(),
            kind: "Deployment".to_string(),
            name: "controller".to_string(),
            uid: "uid-1".to_string(),
            container: "controller".to_string(),
            desired_image: format!(
                "127.0.0.1:32000/fabric-dev/controller@sha256:{}",
                hex64('a')
            ),
            effective_digest: format!("sha256:{}", hex64('a')),
            effective_image_id: format!(
                "127.0.0.1:32000/fabric-dev/controller@sha256:{}",
                hex64('a')
            ),
            digest_provenance: DigestProvenance::PinnedInSpec,
            pod_names: vec!["controller-abc".to_string()],
            generation: Some(3),
            resource_version: Some("991".to_string()),
            list_resource_version: Some("990".to_string()),
            deployment_revision: Some("7".to_string()),
            first_seen_at: moment(0),
            last_seen_at: moment(10),
            expires_at: moment(expires_at_secs),
            owner: DeploymentOwner {
                app_name: Some("controller".to_string()),
                ..DeploymentOwner::default()
            },
            state,
        }
    }

    fn record_for(subject: &Hrn, deployment: &Hrn) -> EvidenceRecord {
        EvidenceRecord::builder(EvidenceId::new("evd-1".to_string()), subject.clone())
            .subjects(vec![subject.clone(), deployment.clone()])
            .evidence_type(EvidenceType::DeploymentObservation)
            .producer(Producer::new("connector", "k8s-deployment-collector").with_version("9.9"))
            .content(ContentRef::by_digest(ContentDigest::of_bytes(
                b"carried observation bytes",
            )))
            .observed_at(moment(10))
            .valid_from(moment(0))
            .verification(EvidenceVerification::unverified())
            .build()
    }

    fn resolved(
        subject: &Hrn,
        state: DeploymentObservationState,
        expires_at_secs: i64,
    ) -> ResolvedRuntimeObservation {
        let deployment = deployment_hrn();
        ResolvedRuntimeObservation {
            deployment: deployment.clone(),
            record: record_for(subject, &deployment),
            observation: observation(state, expires_at_secs),
        }
    }

    fn scope() -> DeploymentInventoryScope {
        DeploymentInventoryScope {
            cluster: "hodei-lab".to_string(),
            namespaces: vec!["fabric-dev".to_string()],
            ttl_secs: 600,
        }
    }

    #[test]
    fn an_observed_entry_projects_digest_instant_deployment_ttl_and_producer() {
        let subject = subject();
        let view = project_runtime_observations(
            ACCOUNT,
            &subject,
            vec![resolved(
                &subject,
                DeploymentObservationState::Observed,
                600,
            )],
            Vec::new(),
            Some(&scope()),
            moment(100),
            None,
        );
        assert_eq!(view.coverage, "complete");
        assert!(view.coverage_missing.is_empty());
        assert!(view.inventory_configured);
        assert_eq!(view.observation_count, 1);
        let entry = &view.observations[0];
        assert_eq!(entry.effective_digest, format!("sha256:{}", hex64('a')));
        assert_eq!(entry.first_seen_at, moment(0).to_rfc3339());
        assert_eq!(entry.last_seen_at, moment(10).to_rfc3339());
        assert_eq!(entry.expires_at, moment(600).to_rfc3339());
        assert!(!entry.expired);
        assert_eq!(entry.state, "observed");
        assert_eq!(entry.cluster, "hodei-lab");
        assert_eq!(entry.namespace, "fabric-dev");
        assert_eq!(entry.deployment_name, "controller");
        assert_eq!(entry.container, "controller");
        assert_eq!(entry.deployment_hrn, deployment_hrn().to_string());
        assert_eq!(entry.producer.kind, "connector");
        assert_eq!(entry.producer.id, "k8s-deployment-collector");
        assert_eq!(entry.producer.version.as_deref(), Some("9.9"));
        assert_eq!(entry.evidence_id, "evd-1");
        assert_eq!(entry.owner.app_name.as_deref(), Some("controller"));
    }

    #[test]
    fn an_expired_entry_is_declared_expired_never_withdrawn() {
        let subject = subject();
        let view = project_runtime_observations(
            ACCOUNT,
            &subject,
            vec![resolved(&subject, DeploymentObservationState::Observed, 50)],
            Vec::new(),
            Some(&scope()),
            moment(100),
            None,
        );
        assert_eq!(view.observation_count, 1);
        let entry = &view.observations[0];
        assert!(entry.expired, "the TTL ran out before the answer instant");
        assert_eq!(
            entry.state, "observed",
            "expiry is declared in expired, never relabelled withdrawn"
        );
    }

    #[test]
    fn a_withdrawn_entry_is_not_listed_as_observed() {
        let subject = subject();
        let view = project_runtime_observations(
            ACCOUNT,
            &subject,
            vec![resolved(
                &subject,
                DeploymentObservationState::Withdrawn,
                600,
            )],
            Vec::new(),
            Some(&scope()),
            moment(100),
            None,
        );
        assert_eq!(view.observation_count, 0);
        assert!(view.observations.is_empty());
        assert_eq!(
            view.coverage, "partial",
            "never complete in an empty answer, even when the only support was withdrawn"
        );
        assert!(
            view.coverage_missing
                .iter()
                .any(|reason| reason.contains("absence is unknown, not observed-absent")),
            "the empty answer declares the unknown absence: {:?}",
            view.coverage_missing
        );
    }

    #[test]
    fn without_a_configured_inventory_the_answer_is_never_complete() {
        let subject = subject();
        let empty = project_runtime_observations(
            ACCOUNT,
            &subject,
            Vec::new(),
            Vec::new(),
            None,
            moment(100),
            None,
        );
        assert_eq!(empty.coverage, "partial");
        assert!(!empty.inventory_configured);
        assert!(empty.inventory_scope.is_none());
        assert!(
            empty
                .coverage_missing
                .iter()
                .any(|reason| reason.contains("deployment inventory not configured")),
            "the empty answer declares the missing inventory: {:?}",
            empty.coverage_missing
        );

        let observed = project_runtime_observations(
            ACCOUNT,
            &subject,
            vec![resolved(
                &subject,
                DeploymentObservationState::Observed,
                600,
            )],
            Vec::new(),
            None,
            moment(100),
            None,
        );
        assert_eq!(observed.observation_count, 1);
        assert_eq!(observed.coverage, "partial");
    }

    #[test]
    fn a_foreign_subject_projects_the_honest_empty() {
        let foreign = artifact_hrn(
            "eu",
            "globex",
            "widgets",
            &ContentDigest::sha256(hex64('a')),
        );
        let view = project_runtime_observations(
            ACCOUNT,
            &foreign,
            vec![resolved(
                &foreign,
                DeploymentObservationState::Observed,
                600,
            )],
            Vec::new(),
            Some(&scope()),
            moment(100),
            None,
        );
        assert_eq!(view.account, ACCOUNT);
        assert_eq!(view.observation_count, 0);
        assert!(view.observations.is_empty());
        assert_eq!(view.coverage, "partial");
        assert!(
            view.coverage_missing
                .iter()
                .any(|reason| reason.contains("absence is unknown, not observed-absent")),
            "the foreign empty declares the unknown absence: {:?}",
            view.coverage_missing
        );
        // Indistinguishable from an own artifact with no
        // observations: same coverage, same reasons, same scope.
        let own_empty = project_runtime_observations(
            ACCOUNT,
            &subject(),
            Vec::new(),
            Vec::new(),
            Some(&scope()),
            moment(100),
            None,
        );
        assert_eq!(view.coverage, own_empty.coverage);
        assert_eq!(view.coverage_missing, own_empty.coverage_missing);
        assert!(view.inventory_configured);
        assert_eq!(
            view.inventory_scope
                .as_ref()
                .map(|scope| scope.cluster.as_str()),
            Some("hodei-lab")
        );
    }

    #[test]
    fn an_empty_answer_within_a_configured_inventory_is_partial_never_complete() {
        let subject = subject();
        let view = project_runtime_observations(
            ACCOUNT,
            &subject,
            Vec::new(),
            Vec::new(),
            Some(&scope()),
            moment(100),
            None,
        );
        assert_eq!(view.observation_count, 0);
        assert!(view.observations.is_empty());
        assert_eq!(view.coverage, "partial");
        assert!(view.inventory_configured);
        assert_eq!(
            view.inventory_scope
                .as_ref()
                .map(|scope| scope.cluster.as_str()),
            Some("hodei-lab")
        );
        assert!(
            view.coverage_missing.iter().any(|reason| {
                reason.contains("absence is unknown, not observed-absent")
                    && reason.contains("cluster hodei-lab")
                    && reason.contains("ttl 600s")
            }),
            "the empty answer within scope declares the unknown absence with its scope: {:?}",
            view.coverage_missing
        );
        assert!(
            view.limitations.iter().any(|limitation| {
                limitation.contains("absence of a listed observation is unknown")
            }),
            "the limits never promise observed-absent: {:?}",
            view.limitations
        );
    }

    #[test]
    fn an_unresolved_support_keeps_the_answer_partial() {
        let subject = subject();
        let view = project_runtime_observations(
            ACCOUNT,
            &subject,
            Vec::new(),
            vec!["asserted DeployedAs support could not be resolved".to_string()],
            Some(&scope()),
            moment(100),
            None,
        );
        assert_eq!(view.coverage, "partial");
        assert_eq!(
            view.coverage_missing.len(),
            2,
            "the unresolved support and the unknown absence of a listed observation: {:?}",
            view.coverage_missing
        );
        assert!(
            view.coverage_missing
                .iter()
                .any(|reason| reason.contains("could not be resolved")),
            "the unresolved support is declared: {:?}",
            view.coverage_missing
        );
        assert!(
            view.coverage_missing
                .iter()
                .any(|reason| reason.contains("absence is unknown, not observed-absent")),
            "the empty answer declares the unknown absence: {:?}",
            view.coverage_missing
        );
    }

    fn presence_heartbeating(confirmed_secs: i64, expires_secs: i64) -> DeploymentPresence {
        let presence = DeploymentPresence::new();
        let fact = observation(DeploymentObservationState::Observed, 300);
        presence.heartbeat(
            "evd-1",
            &fact.source_external_id(),
            moment(confirmed_secs),
            moment(expires_secs),
        );
        presence
    }

    #[test]
    fn a_heartbeat_keeps_a_stable_observation_valid_at_360() {
        // AC1 at the API level (HSP-590): the admitted fact expires
        // at t=300, the heartbeat confirmed at t=240 extends the
        // view to t=540, and at t=360 the entry is current with
        // first_seen conserved from the fact.
        let subject = subject();
        let presence = presence_heartbeating(240, 540);
        let view = project_runtime_observations(
            ACCOUNT,
            &subject,
            vec![resolved(
                &subject,
                DeploymentObservationState::Observed,
                300,
            )],
            Vec::new(),
            Some(&scope()),
            moment(360),
            Some(&presence),
        );
        assert_eq!(view.observation_count, 1);
        let entry = &view.observations[0];
        assert!(!entry.expired, "the heartbeat keeps the stable deployment current");
        assert_eq!(entry.first_seen_at, moment(0).to_rfc3339());
        assert_eq!(entry.last_seen_at, moment(240).to_rfc3339());
        assert_eq!(entry.expires_at, moment(540).to_rfc3339());
        assert_eq!(entry.state, "observed");
    }

    #[test]
    fn expiry_at_the_exact_instant_is_expired_by_the_shared_rule() {
        // AC2 boundary (HSP-590): at `expires_at` itself the API
        // view already declares expired — the same instant the
        // graph freshness dimension counts the support expired
        // (`validity_expired`), with or without presence.
        let subject = subject();
        let presence = presence_heartbeating(0, 100);
        for view_presence in [None, Some(&presence)] {
            let view = project_runtime_observations(
                ACCOUNT,
                &subject,
                vec![resolved(
                    &subject,
                    DeploymentObservationState::Observed,
                    100,
                )],
                Vec::new(),
                Some(&scope()),
                moment(100),
                view_presence,
            );
            assert_eq!(view.observation_count, 1);
            assert!(
                view.observations[0].expired,
                "expires_at == now is expired in the API view"
            );
        }
    }

    #[test]
    fn without_presence_the_fact_expiry_governs_after_a_restart() {
        // AC2 restart at the API level (HSP-590): an empty registry
        // (a restarted process) presents the admitted fact as-is,
        // expired past its own TTL — the same fallback the graph
        // freshness view applies to the record.
        let subject = subject();
        let presence = DeploymentPresence::new();
        let view = project_runtime_observations(
            ACCOUNT,
            &subject,
            vec![resolved(
                &subject,
                DeploymentObservationState::Observed,
                300,
            )],
            Vec::new(),
            Some(&scope()),
            moment(360),
            Some(&presence),
        );
        assert_eq!(view.observation_count, 1);
        let entry = &view.observations[0];
        assert!(entry.expired);
        assert_eq!(entry.expires_at, moment(300).to_rfc3339());
    }
}
