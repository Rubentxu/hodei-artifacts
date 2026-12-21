//! OpenAPI Documentation for Hodei Artifacts API
//!
//! This module derives the served contract: the one and only authority of the
//! API documentation. The code annotations are its source, the exported
//! document is embedded and served byte-identically, and no other document
//! competes with it. Every administrative JSON route the router serves is
//! announced here; what stays outside is excluded by its own nature and not
//! by pending work: raw content bytes and protocol dialects are not JSON
//! operations of this catalog, and the route catalog contract keeps each
//! exclusion visible with its written justification.

use utoipa::OpenApi;

/// Derives the catalog of the administrative JSON plane, not the excluded
/// data planes of raw bytes and protocol dialects.
#[derive(OpenApi)]
#[openapi(
    modifiers(&MetricsSecurity),
    info(
        title = "Hodei Artifacts API",
        version = "2.1.0",
        description = "REST API for Hodei Artifacts - A secure, policy-driven artifact management system with IAM integration\n\n## Features\n- **IAM Policy Management**: Full CRUD operations for IAM policies\n- **Policy Playground**: Test policies ad-hoc without persistence\n- **Schema Management**: Cedar schema registration and validation\n- **Authorization**: Cedar policy engine integration\n- **Policy Validation**: Validate Cedar policies against schemas\n- **Policy Evaluation**: Evaluate policies against authorization requests\n\n## Architecture\n- Clean Architecture + Vertical Slice Architecture (VSA)\n- Event-driven design\n- SurrealDB backend\n- Axum web framework\n- Cedar policy engine\n\n## Security\n- The /api/v1 administrative surface is disabled by default. Setting security.admin_api_enabled is not sufficient: the application must inject an authenticator and authorizer, and each request needs a bearer credential and a Cedar permit.",
        contact(
            name = "Hodei Team",
            email = "support@hodei.io"
        ),
        license(
            name = "MIT",
            url = "https://opensource.org/licenses/MIT"
        )
    ),
    servers(
        (url = "http://localhost:3000", description = "Local development server"),
        (url = "http://localhost:8080", description = "Alternative local server"),
        (url = "https://api.hodei.io", description = "Production server")
    ),
    tags(
        (name = "health", description = "Health check endpoints"),
        (name = "schemas", description = "Cedar schema management"),
        (name = "policies", description = "Policy validation and evaluation"),
        (name = "iam", description = "IAM policy management (CRUD)"),
        (name = "iam-admin", description = "Administración IAM condicional (14 operaciones): solo montadas cuando la autoridad está cableada (`security.iam_admin_enabled` con bootstrap); sin cablear responden 404 y no existe superficie que autorizar. Las 13 mutaciones exigen `Idempotency-Key` y `X-Expected-Revision`; la consulta de auditoría es de solo lectura"),
        (name = "catalog-repositories", description = "Account-scoped catalog repository discovery and the declared configuration of one of them"),
        (name = "mcp-mirror-review", description = "La cola administrativa de revisión del espejo MCP: los descriptores pendientes y su detalle completo para la inspección previa a la decisión"),
        (name = "mcp-tools", description = "El endpoint JSON-RPC 2.0 de las herramientas MCP: tools/list deriva el catálogo de lectura, investigación y simulación del contrato servido, y tools/call ejecuta la operación delegada con la credencial de quien llama; las anotaciones orientan y la autorización la decide el gate del handler al que se delega"),
        (name = "capabilities", description = "Authenticated deployment discovery, not resource authorization"),
        (name = "account-usage", description = "Observaciones autenticadas de la cuenta del solicitante"),
        (name = "metrics", description = "Approximate process-local data-plane observations"),
        (name = "promotions", description = "Promoción y revocación de grants de confianza del repositorio autenticado"),
        (name = "playground", description = "Policy playground for ad-hoc testing"),
        (name = "garbage-collection", description = "Recolección del almacén de contenido: plan, barrido y retenciones"),
        (name = "scrub", description = "Verificación de integridad de solo lectura entre el catálogo y el almacén"),
        (name = "freezes", description = "Vistas inmutables de un repositorio y sus retenciones"),
        (name = "policy-studio", description = "Edición, validación, simulación y activación de la política de confianza sobre su ciclo de vida durable"),
        (name = "migrations", description = "Migración de contenido desde Nexus o Artifactory: informe previo y ejecución del plan, de solo lectura sobre el origen"),
        (name = "storage", description = "Migración verificada, reubicación de lecturas, consejo de niveles, planes fijados por el operador y colocaciones confirmadas del almacén de contenido: el destino lo configura el deployment, el origen nunca se borra y una colocación jamás implica retire"),
        (name = "search", description = "Búsqueda paginada del catálogo, acotada a los repositorios que el principal verificado puede leer"),
        (name = "packages", description = "El detalle JSON de un paquete del catálogo: metadatos, linaje, cápsula y confianza viva; el transporte de bytes va por las superficies de contenido, nunca por este detalle"),
        (name = "evidence", description = "La evidencia original con su trazabilidad y la admisión de contenido ya almacenado mediante el perfil de productor del principal verificado"),
        (name = "knowledge", description = "La consulta acotada sobre el grafo proyectado: aristas autorizadas una a una y las cinco dimensiones separadas de lo que la consulta sabe"),
        (name = "simulation", description = "La simulación y el contrafactual: qué cambiaría y por qué, con hipótesis tipadas, el read_set de una sola ejecución y `applied` siempre false; la simulación nunca muta el mundo real"),
        (name = "reactions", description = "Los efectos del ciclo reactivo y las operaciones reanudables: su estado consultable por identidad durable, la reevaluación selectiva de la confianza con su selección explicada"),
        (name = "audit", description = "El historial durable de auditoría de la cuenta del solicitante: lo que el catálogo asentó en el outbox dentro de su transacción, con su estado de entrega real y su cursor; el rastro diagnóstico best-effort no es historial"),
        (name = "observability", description = "El estado de las fuentes: la cola real del outbox de auditoría (espera y lag) y heartbeat/checkpoint declarados desconocidos cuando ningún productor los estampa; y el uso de transferencias ya registrado en proceso por cuenta, repositorio y digest, con su cobertura parcial declarada"),
        (name = "risk", description = "La valoración contextual de riesgo por lectura: las tres dimensiones separadas de lo medido sobre un sujeto de la cuenta del solicitante, con lo no medido siempre desconocido declarado y los contadores solo cuando el estado los sostiene; esta lectura no decide ninguna promoción ni toca la traducción heredada"),
        (name = "runtime", description = "Las observaciones de despliegue ya admitidas por el inventario (HSP-475) de un artefacto de la cuenta del solicitante y aún asertadas en el grafo: digest efectivo, instantes, despliegue, TTL con la expiración declarada como expiración — nunca como retirada — y el productor acreditado; sin inventario configurado la respuesta es parcial, nunca un completo vacío")
    ),
    paths(
        // Health endpoints
        crate::handlers::health::health_check,
        crate::handlers::health::liveness,
        crate::handlers::health::readiness,

        crate::handlers::catalog_repositories::list_repositories,
        crate::handlers::catalog_repositories::create_repository,
        crate::handlers::catalog_repositories::get_configuration,
        crate::handlers::catalog_repositories::patch_configuration,
        crate::handlers::catalog_repositories::put_freeze,
        crate::handlers::catalog_repositories::delete_freeze,
        crate::handlers::capabilities::get_capabilities,
        crate::handlers::quota::get_usage,
        crate::handlers::metrics::snapshot,
        crate::handlers::promotions::promote,
        crate::handlers::promotions::revoke,
        crate::handlers::investigation::resolve_citation,
        crate::handlers::investigation::investigate,
        crate::handlers::investigation::freshness,
        crate::handlers::audit_events::list_audit_events,
        crate::handlers::audit_events::list_audit_sources,
        crate::handlers::artifact_usage::get_artifact_usage,
        crate::handlers::risk_assessments::get_risk_assessment,
        crate::handlers::runtime_observations::get_runtime_observations,

        // The knowledge surface: the original evidence with its
        // traceability, the bounded query over the projected graph and
        // the admission of already-stored content through a producer
        // profile
        crate::handlers::knowledge::evidence_detail,
        crate::handlers::knowledge::knowledge_query,
        crate::handlers::knowledge::admit_content,

        // The simulation and the counterfactual: the typed hypothesis
        // question and the same question joined with its cause
        crate::handlers::simulation::simulate,
        crate::handlers::simulation::counterfactual,
        crate::handlers::capsules::get_capsule,
        // Garbage collection of the store of content
        crate::handlers::gc::plan,
        crate::handlers::gc::sweep,
        crate::handlers::gc::list_holds,
        crate::handlers::gc::place_hold,
        crate::handlers::gc::release_hold,

        // Integrity scrub of the registry
        crate::handlers::scrub::report,

        // Dependency freezes
        crate::handlers::freezes::create,
        crate::handlers::freezes::manifest,
        crate::handlers::freezes::unpin,

        // Comparison of two freezes over the time machine
        crate::handlers::time_machine::diff,

        // Policy studio over the durable trust-policy lifecycle
        crate::handlers::policy_studio::load_revision,
        crate::handlers::policy_studio::save,
        crate::handlers::policy_studio::head,
        crate::handlers::policy_studio::validate,
        crate::handlers::policy_studio::simulate,
        crate::handlers::policy_studio::activate,
        crate::handlers::policy_studio::rollback,
        crate::handlers::policy_studio::history,

        // Migration from Nexus and Artifactory
        crate::handlers::migration::inventory,
        crate::handlers::migration::import,

        // Verified storage migration, relocation and tiering advice
        crate::handlers::storage_migration::migrate,
        crate::handlers::storage_relocation::relocate,
        crate::handlers::storage_tiering::advice,

        // The tiering plans the operator fixes and the placements that
        // confirm them: the operator decides, the client confirms plan
        // and version, and a placement never retires the origin
        crate::handlers::storage_tiering::plan,
        crate::handlers::storage_tiering::plans,
        crate::handlers::storage_tiering::placements,

        // The operations the surface starts and consults: the selective
        // reevaluation of a repository's trust with its explained
        // selection, and the read of any operation by its durable
        // identity
        crate::handlers::reactions::reevaluations,
        crate::handlers::reactions::operations_show,

        // The trust plane: the reactive CVE cycle, its status and the
        // provenance of what a proxy brought from upstream
        crate::handlers::advisories::accept,
        crate::handlers::reactions::list_intents,
        crate::handlers::raw::provenance,

        // Trusted publishers: the OIDC exchange and its registry management
        crate::handlers::publishers::exchange,
        crate::handlers::publishers::list,
        crate::handlers::publishers::put_publisher,
        crate::handlers::publishers::delete_publisher,

        // Execution receipts, self-healing, passport verification and the
        // mirror metadata of the signed index
        crate::handlers::execution_receipts::ingest,
        crate::handlers::repair::repair,
        crate::handlers::passports::verify,
        crate::handlers::mirror_metadata::show,
        crate::handlers::mirror_metadata::reset,

        // The catalog search
        crate::handlers::search::get_search,

        // The JSON detail of one package: metadata only, never the bytes
        crate::handlers::packages::get_package,

        // The JSON-RPC 2.0 endpoint of the MCP tools: one operation that
        // lists and calls the read, investigation and simulation
        // operations of this same contract, delegated to their own
        // handlers behind the caller's credential
        crate::handlers::mcp_tools::tools,

        // The review queue of the mirror of the upstream MCP registry
        crate::handlers::mcp_mirror::list_descriptors,

        // Schema management endpoints
        crate::handlers::schemas::build_schema,
        crate::handlers::schemas::load_schema,
        crate::handlers::schemas::register_iam_schema,

        // Policy validation endpoints
        crate::handlers::policies::validate_policy,
        crate::handlers::policies::evaluate_policies,

        // IAM policy management endpoints
        crate::handlers::iam::create_policy,
        crate::handlers::iam::get_policy,
        crate::handlers::iam::list_policies,
        crate::handlers::iam::update_policy,
        crate::handlers::iam::delete_policy,
        crate::handlers::iam::evaluate_iam_policies,

        // Playground endpoints
        crate::handlers::playground::playground_evaluate,

        // IAM administration (HSP-572/HSP-579): the conditional surface
        // the router mounts only when the IAM authority is wired
        // (`security.iam_admin_enabled` with bootstrap), behind the
        // administrative gate. Declared here so the generated client
        // knows the contract a wired deployment serves; an unwired
        // deployment answers 404 on every one of them. The 13 mutations
        // declare their required Idempotency-Key and
        // X-Expected-Revision headers; the audit read declares none.
        crate::handlers::iam_admin::create_identity,
        crate::handlers::iam_admin::link_identity,
        crate::handlers::iam_admin::suspend_identity,
        crate::handlers::iam_admin::reinstate_identity,
        crate::handlers::iam_admin::create_group,
        crate::handlers::iam_admin::add_membership,
        crate::handlers::iam_admin::remove_membership,
        crate::handlers::iam_admin::assign_policy,
        crate::handlers::iam_admin::unassign_policy,
        crate::handlers::iam_admin::define_role,
        crate::handlers::iam_admin::assign_role,
        crate::handlers::iam_admin::unassign_role,
        crate::handlers::iam_admin::deactivate_role,
        crate::handlers::iam_admin::audit_trail,
    ),
    components(
        schemas(
            // The trust plane: the reactive cycle, its status and the
            // provenance view (the provenance answer is free JSON built
            // in the handler and is said by `Object` at the operation)
            crate::trust::reaction::AdvisoryAdmission,
            crate::handlers::advisories::AcceptAdvisoryRequest,
            crate::handlers::advisories::AdvisoryErrorBody,
            crate::handlers::reactions::StatusView,
            crate::handlers::reactions::EffectView,
            crate::handlers::reactions::FailureView,
            crate::handlers::reactions::ReactionsErrorBody,

            // Trusted publishers, execution receipts, repair, passports
            // and the mirror metadata: the repair verdict is said by the
            // typed enum of the recovery crate beside the digest the
            // handler adds; the passport verdict and the mirror answers
            // are free JSON built in the handlers
            crate::handlers::publishers::ExchangeRequest,
            crate::handlers::publishers::ExchangeResponse,
            crate::handlers::publishers::ExchangeScope,
            crate::publishers::TrustedPublisher,
            crate::publishers::PublisherSpec,
            crate::handlers::execution_receipts::IngestBody,
            crate::handlers::execution_receipts::IngestResponse,
            crate::handlers::execution_receipts::ReceiptErrorBody,
            crate::execution_receipt::ExecutionReceiptV1,
            crate::execution_receipt::ReceiptProducer,
            crate::handlers::repair::RepairBody,
            crate::handlers::repair::RepairAnswer,
            crate::handlers::repair::RepairErrorBody,
            crate::recovery::RepairOutcome,
            crate::recovery::Was,
            crate::passport_verify::PassportDocument,
            crate::passport_verify::DocumentBlob,
            crate::handlers::mirror_metadata::ResetBody,

            crate::investigation::CitationRequest,
            crate::investigation::CitationView,
            crate::investigation::CitationSupportState,
            crate::investigation::CitationProvenance,
            crate::investigation::CitationSources,

            // The investigation report and its freshness, over the domain
            // types of the investigator and the shared read-set primitive
            crate::handlers::investigation::InvestigationRequest,
            crate::handlers::investigation::FreshnessRequest,
            crate::handlers::investigation::FreshnessView,
            crate::handlers::audit_events::AuditEventView,
            crate::handlers::audit_events::AuditEventsPage,
            crate::handlers::audit_events::AuditSourceView,
            crate::handlers::audit_events::AuditSourcesView,
            crate::handlers::artifact_usage::ArtifactUsageView,
            crate::handlers::artifact_usage::ArtifactUsageWindowView,
            crate::handlers::artifact_usage::ArtifactUsageTotalsView,
            crate::handlers::risk_assessments::RiskAssessmentView,
            crate::handlers::runtime_observations::RuntimeObservationsView,
            crate::handlers::runtime_observations::RuntimeObservationView,
            crate::handlers::runtime_observations::RuntimeObservationOwnerView,
            crate::handlers::runtime_observations::RuntimeInventoryScopeView,
            crate::handlers::risk_assessments::DependencyDimensionView,
            crate::handlers::risk_assessments::CodeReachabilityDimensionView,
            crate::handlers::risk_assessments::ExposureDimensionView,
            crate::handlers::risk_assessments::RiskReasonView,
            hodei_investigator::report::InvestigationReport,
            hodei_investigator::report::Finding,
            hodei_investigator::report::FindingKind,
            hodei_investigator::report::VerificationStatus,
            hodei_investigator::scope::Coverage,
            hodei_evidence::domain::read_set::ReadSet,
            hodei_evidence::domain::read_set::ReadStamp,
            hodei_evidence::domain::read_set::ReadKind,
            hodei_investigator::freshness::ChangedReference,
            hodei_investigator::freshness::ChangeKind,

            // The knowledge surface: the detail of the original
            // evidence, the bounded query and its five separated
            // dimensions, and the admission through a producer profile
            crate::handlers::knowledge::EvidenceDetailView,
            crate::handlers::knowledge::ProducerView,
            crate::handlers::knowledge::NormalizationView,
            crate::handlers::knowledge::KnowledgeQueryRequest,
            crate::handlers::knowledge::KnowledgeQueryResponse,
            crate::handlers::knowledge::NodeView,
            crate::handlers::knowledge::AdmissionRequest,
            crate::handlers::knowledge::AdmissionResponse,
            hodei_evidence::application::knowledge::CoverageDimension,
            hodei_evidence::application::knowledge::AuthenticityDimension,
            hodei_evidence::application::knowledge::ContradictionDimension,
            hodei_evidence::application::knowledge::EvidenceContradiction,
            hodei_evidence::application::knowledge::FreshnessDimension,
            hodei_evidence::application::knowledge::ReadSetDimension,
            hodei_evidence::application::knowledge::DimensionState,
            hodei_evidence::application::knowledge::KnowledgeCoverage,
            hodei_evidence::application::knowledge::KnowledgeSource,
            hodei_evidence::application::knowledge::KnowledgeEdge,
            hodei_evidence::domain::graph::RelationType,

            // The simulation and the counterfactual: the typed
            // hypotheses, the versioned result of the one execution and
            // the report that joins it with the cause
            crate::handlers::simulation::SimulationRequest,
            crate::handlers::simulation::CounterfactualRequest,
            crate::handlers::simulation::HypothesisBody,
            crate::handlers::simulation::ReplacedRelationBody,
            crate::handlers::simulation::SimulationResponse,
            crate::handlers::simulation::CounterfactualResponse,
            crate::handlers::simulation::RiskBaselineView,
            hodei_simulation::result::SimulationResult,
            hodei_simulation::result::BaseStamp,
            hodei_simulation::result::SourceStamp,
            hodei_simulation::result::ObservedState,
            hodei_simulation::result::PolicyStamp,
            hodei_simulation::result::EvidenceStamp,
            hodei_simulation::result::Hypothesis,
            hodei_simulation::result::HypothesisKind,
            hodei_simulation::result::Coverage,
            hodei_simulation::result::Omission,
            hodei_simulation::result::Conflict,
            hodei_simulation::result::ConflictKind,
            hodei_simulation::diff::StructuralDiff,
            hodei_simulation::diff::DecisionChange,
            hodei_simulation::hypothetical::RelationFact,
            hodei_counterfactual::report::CounterfactualReport,
            hodei_counterfactual::report::Statement,
            hodei_counterfactual::report::EpistemicLabel,
            hodei_counterfactual::report::SealCoherence,

            // The trust capsule of a release, over the domain types of the
            // evidence crate; the resource name inside the profile is said
            // by its documentation-only mirror of the real wire shape
            crate::handlers::capsules::CapsuleView,
            hodei_evidence::domain::capsule::TrustProfile,
            hodei_evidence::domain::capsule::HrnSchema,
            hodei_evidence::domain::capsule::Dimension,
            hodei_evidence::domain::capsule::DimensionName,
            hodei_evidence::domain::capsule::DimensionState,
            hodei_evidence::domain::capsule::EvidenceLink,
            hodei_evidence::domain::evidence::EvidenceId,
            hodei_evidence::domain::evidence::EvidenceType,
            hodei_evidence::domain::evidence::EvidenceVerification,
            hodei_evidence::domain::evidence::VerificationStatus,
            hodei_evidence::domain::evidence::SourceRef,
            hodei_evidence::domain::evidence::InventoryScope,
            hodei_evidence::domain::standards::sbom::InventoryComposition,
            // Health schemas
            crate::handlers::health::HealthResponse,
            crate::handlers::health::LivenessResponse,
            crate::handlers::health::ReadinessResponse,
            crate::handlers::health::DependencyStatus,

            crate::handlers::catalog_repositories::RepositoryList,
            crate::handlers::catalog_repositories::RepositorySummary,
            crate::handlers::catalog_repositories::CreateRepositoryBody,
            crate::handlers::catalog_repositories::FreezeView,
            crate::handlers::catalog_repositories::ConfigurationView,
            crate::handlers::catalog_repositories::ConfigurationActionsView,
            crate::handlers::catalog_repositories::ConfigurationActionView,
            crate::handlers::catalog_repositories::PatchConfigurationBody,
            crate::handlers::catalog_repositories::AdmissionChange,
            crate::handlers::catalog_repositories::AdmissionProviderChange,
            crate::handlers::catalog_repositories::FreezeChange,

            crate::handlers::promotions::PromoteRequestBody,
            crate::handlers::promotions::PromoteResponse,
            crate::handlers::promotions::PromotionRefusalContract,
            crate::handlers::promotions::RevokeRequestBody,
            crate::handlers::promotions::RevokeResponse,
            crate::handlers::quota::AccountUsage,
            crate::handlers::quota::AccountUsageLimits,
            crate::handlers::quota::AccountUsageAccounting,
            crate::handlers::quota::AccountStoredUsage,
            crate::handlers::quota::AccountInFlightUsage,
            crate::handlers::quota::AccountSessionUsage,

            crate::handlers::capabilities::Capabilities,
            crate::handlers::capabilities::FormatCapability,
            crate::handlers::capabilities::ModeCapability,
            crate::handlers::capabilities::ProfileCapability,
            crate::handlers::capabilities::DeploymentCapabilities,
            crate::handlers::capabilities::DeploymentFeatureCapability,
            crate::handlers::capabilities::CellConformance,
            crate::handlers::capabilities::CaseConformance,
            crate::handlers::capabilities::OperationAction,
            crate::handlers::capabilities::ActionConditions,
            crate::handlers::capabilities::ActionSchemas,
            crate::handlers::capabilities::ActionLimits,


            // Schema management schemas
            crate::handlers::schemas::BuildSchemaRequest,
            crate::handlers::schemas::BuildSchemaResponse,
            crate::handlers::schemas::RegisterIamSchemaRequest,
            crate::handlers::schemas::RegisterIamSchemaResponse,

            // Policy validation schemas
            crate::handlers::policies::ValidatePolicyRequest,
            crate::handlers::policies::ValidatePolicyResponse,
            crate::handlers::policies::EvaluatePoliciesRequest,
            crate::handlers::policies::EvaluatePoliciesResponse,

            // IAM policy management schemas
            crate::handlers::iam::IamErrorBody,
            crate::handlers::iam::CreatePolicyRequest,
            crate::handlers::iam::CreatePolicyResponse,
            crate::handlers::iam::GetPolicyRequest,
            crate::handlers::iam::GetPolicyResponse,
            crate::handlers::iam::ListPoliciesQueryParams,
            crate::handlers::iam::ListPoliciesResponse,
            crate::handlers::iam::PolicySummary,
            crate::handlers::iam::PageInfo,
            crate::handlers::iam::UpdatePolicyRequest,
            crate::handlers::iam::UpdatePolicyResponse,
            crate::handlers::iam::DeletePolicyRequest,
            crate::handlers::iam::DeletePolicyResponse,
            crate::handlers::iam::EvaluateIamPoliciesRequest,
            crate::handlers::iam::EvaluateIamPoliciesResponse,

            // IAM administration schemas: the bodies of the conditional
            // iam-admin surface and its mutation/audit answers
            crate::handlers::iam_admin::MutationResponse,
            crate::handlers::iam_admin::CreateIdentityRequest,
            crate::handlers::iam_admin::LinkIdentityRequest,
            crate::handlers::iam_admin::SetIdentityStatusRequest,
            crate::handlers::iam_admin::CreateGroupRequest,
            crate::handlers::iam_admin::MembershipRequest,
            crate::handlers::iam_admin::AssignmentRequest,
            crate::handlers::iam_admin::DefineRoleRequest,
            crate::handlers::iam_admin::RoleAssignmentRequest,
            crate::handlers::iam_admin::DeactivateRoleRequest,
            crate::handlers::iam_admin::AuditTrailResponse,
            crate::handlers::iam_admin::AuditEventResponse,

            // Playground schemas
            crate::handlers::playground::PlaygroundEvaluateRequest,
            crate::handlers::playground::PlaygroundEvaluateResponse,
            crate::handlers::playground::PlaygroundAuthorizationRequestDto,
            crate::handlers::playground::AttributeValueDto,
            crate::handlers::playground::DeterminingPolicyDto,
            crate::handlers::playground::EvaluationDiagnosticsDto,

            // Garbage collection schemas
            crate::gc::Plan,
            crate::gc::plan::Summary,
            crate::gc::plan::Entry,
            crate::gc::plan::Verdict,
            crate::gc::plan::Reason,
            crate::gc::SweepReport,
            crate::handlers::gc::SweepRequest,
            crate::handlers::gc::DryRunResponse,
            crate::handlers::gc::ExecutedResponse,
            crate::handlers::gc::SweepResponseContract,
            crate::handlers::gc::GcErrorBody,
            crate::handlers::gc::ScopeView,
            crate::handlers::gc::HoldView,
            crate::handlers::gc::PlaceHoldRequest,
            crate::handlers::gc::ReleaseHoldRequest,
            crate::handlers::gc::ReleaseHoldResponse,
            crate::handlers::gc::HoldsResponse,

            // Scrub schemas
            crate::recovery::ScrubReport,
            crate::recovery::scrub::ScrubSummary,
            crate::recovery::scrub::Finding,
            crate::recovery::scrub::RootRef,
            crate::recovery::scrub::RepairAction,
            crate::handlers::scrub::ScrubErrorBody,

            // Freeze schemas
            crate::freeze::FreezeManifest,
            crate::freeze::FreezeEntry,
            crate::handlers::freezes::FreezeErrorBody,
            crate::handlers::freezes::CreateBody,
            crate::handlers::freezes::CreateResponse,
            crate::handlers::freezes::UnpinBody,
            crate::handlers::freezes::UnpinResponse,

            // Freeze comparison schemas
            crate::handlers::time_machine::DiffResponse,
            crate::handlers::time_machine::Side,
            crate::handlers::time_machine::DigestState,
            crate::time_machine::Change,
            crate::time_machine::ChangeKind,
            crate::time_machine::Availability,

            // Policy studio schemas
            crate::handlers::policy_studio::RevisionResponse,
            crate::handlers::policy_studio::HeadResponse,
            crate::handlers::policy_studio::ValidateRequest,
            crate::handlers::policy_studio::ValidateResponse,
            crate::handlers::policy_studio::SaveRequest,
            crate::handlers::policy_studio::SaveResponse,
            crate::handlers::policy_studio::SimulateRequest,
            crate::handlers::policy_studio::SimulateResponse,
            crate::handlers::policy_studio::ActivateRequest,
            crate::handlers::policy_studio::RollbackRequest,
            crate::handlers::policy_studio::ActivationResponse,
            crate::handlers::policy_studio::HistoryResponse,
            crate::handlers::policy_studio::StudioErrorBody,

            // Migration schemas
            crate::handlers::migration::MigrationRequest,
            crate::migration::SourceConfig,
            crate::migration::SourceKind,

            // Storage migration schemas
            crate::handlers::storage_migration::MigrateBody,
            crate::handlers::storage_migration::MigrationRefusal,
            crate::recovery::MigrationReport,
            crate::recovery::Moved,
            crate::recovery::migrate::Entry,

            // Storage relocation schemas
            crate::handlers::storage_relocation::RelocateBody,
            crate::handlers::storage_relocation::RelocationRefusal,
            crate::recovery::RelocationReport,
            crate::recovery::Relocated,
            crate::recovery::RelocateOperation,
            crate::recovery::relocate::Entry,

            // Storage tiering schemas
            crate::handlers::storage_tiering::TieringRefusal,

            // The tiering plans the operator fixes and the placements
            // that confirm them: the bodies, the refusals and the typed
            // results of the operations resource
            crate::handlers::storage_tiering::PlanBody,
            crate::handlers::storage_tiering::PlanDecisionBody,
            crate::handlers::storage_tiering::PlanRefusal,
            crate::handlers::storage_tiering::PlansView,
            crate::handlers::storage_tiering::PlacementBody,
            crate::handlers::storage_tiering::PlacementRefusal,
            crate::operations::OperationView,
            crate::operations::OperationResultView,
            crate::operations::PlanResultView,
            crate::operations::PlanEntryView,
            crate::operations::PlacementResultView,
            crate::operations::PlacementEntryView,
            crate::handlers::reactions::ReevaluationBody,
            crate::handlers::reactions::ReevaluationRefusal,
            crate::operations::ReevaluationResultView,
            crate::operations::AffectedSubjectView,
            crate::operations::ReevaluationEffectView,

            // The JSON detail of a package and the views it composes; the
            // digest is the wire shape of the evidence crate, declared once
            crate::handlers::packages::PackageView,
            crate::handlers::packages::DownloadView,
            crate::handlers::packages::PromoteView,
            crate::handlers::packages::BlobView,
            crate::handlers::packages::PublishedView,
            crate::handlers::packages::LineageView,
            crate::handlers::packages::ReferrerView,
            crate::handlers::packages::TrustView,
            crate::handlers::packages::DecisionView,
            crate::handlers::packages::PackageDigestScope,
            crate::handlers::packages::PackageTrustState,
            hodei_evidence::ContentDigest,
            hodei_evidence::DigestAlgorithm,

            // Catalog search schemas
            crate::handlers::search::SearchView,
            crate::handlers::search::SearchHitView,
            crate::handlers::search::SearchHitDigest,
        )
    )
)]
pub struct ApiDoc;

struct MetricsSecurity;

impl utoipa::Modify for MetricsSecurity {
    fn modify(&self, document: &mut utoipa::openapi::OpenApi) {
        use utoipa::openapi::security::{Http, HttpAuthScheme, SecurityScheme};
        document
            .components
            .get_or_insert_with(Default::default)
            .add_security_scheme(
                "bearer_auth",
                SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)),
            );
    }
}

/// Version of the served contract, independent of the binary and dialect.
pub const CONTRACT_VERSION: &str = "1.0.0";

/// Stable URL retained for existing documentation consumers.
pub const DOCUMENT_URL: &str = "/api-docs/openapi.json";

/// Validated derived bytes embedded at compilation; responses never rebuild them.
pub const SERVED_DOCUMENT: &[u8] = include_bytes!("../../docs/openapi/served.json");

/// Returns the SHA-256 of the exact embedded bytes, outside the document itself.
pub fn served_document_sha256() -> &'static str {
    use sha2::{Digest, Sha256};
    use std::sync::OnceLock;
    static DIGEST: OnceLock<String> = OnceLock::new();
    DIGEST.get_or_init(|| format!("{:x}", Sha256::digest(SERVED_DOCUMENT)))
}

/// Derives the served catalog for export, not for HTTP responses.
pub fn create_api_doc() -> utoipa::openapi::OpenApi {
    let mut document = ApiDoc::openapi();
    document.info.version = CONTRACT_VERSION.to_owned();
    let operations = documented_operation_count(&document);
    let description = document.info.description.get_or_insert_default();
    description.insert_str(0, &format!("Complete catalog of the administrative JSON plane: the {operations} operations this build serves as JSON. Raw content bytes and protocol dialects are excluded by their own nature, not by pending work. Derived from the annotated handlers; the annotations are the only contract authority.\n\n"));
    document
}

fn documented_operation_count(document: &utoipa::openapi::OpenApi) -> usize {
    document
        .paths
        .paths
        .values()
        .map(|path| {
            [
                &path.get,
                &path.post,
                &path.put,
                &path.delete,
                &path.patch,
                &path.head,
                &path.options,
                &path.trace,
            ]
            .into_iter()
            .flatten()
            .count()
        })
        .sum()
}

/// Exports deterministic JSON bytes from the same existing derive catalog.
///
/// Object keys are sorted by serde_json's value map and a final newline is part
/// of the artifact. Serialization errors are returned without writing files.
pub fn export_api_doc() -> Result<Vec<u8>, serde_json::Error> {
    let mut document = serde_json::to_value(create_api_doc())?;
    document.sort_all_objects();
    let mut bytes = serde_json::to_vec_pretty(&document)?;
    bytes.push(b'\n');
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_openapi_generation() {
        let openapi = create_api_doc();

        // Verify basic structure
        assert_eq!(openapi.info.title, "Hodei Artifacts API");
        assert_eq!(openapi.info.version, CONTRACT_VERSION);

        // Verify servers are configured
        assert!(openapi.servers.is_some());
        let servers = openapi.servers.as_ref().unwrap();
        assert!(!servers.is_empty());

        // Verify tags are present
        assert!(openapi.tags.is_some());
        let tags = openapi.tags.as_ref().unwrap();
        assert!(tags.iter().any(|t| t.name == "health"));
        assert!(tags.iter().any(|t| t.name == "iam"));
        assert!(tags.iter().any(|t| t.name == "playground"));
        assert!(tags.iter().any(|t| t.name == "schemas"));
        assert!(tags.iter().any(|t| t.name == "policies"));
    }

    #[test]
    fn served_derivative_preserves_existing_operation_contracts() {
        let original = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let derived = serde_json::to_value(create_api_doc()).unwrap();
        for field in [
            "openapi",
            "paths",
            "components",
            "servers",
            "security",
            "tags",
        ] {
            assert_eq!(derived[field], original[field], "changed {field}");
        }
        let parameters = derived["paths"]["/api/v1/iam/policies"]["get"]["parameters"]
            .as_array()
            .expect("IAM policy list query parameters");
        let properties = derived["components"]["schemas"]["ListPoliciesQueryParams"]["properties"]
            .as_object()
            .expect("runtime query DTO schema properties");
        for name in ["limit", "offset"] {
            let parameter = parameters
                .iter()
                .find(|parameter| parameter["name"] == name && parameter["in"] == "query")
                .expect("documented pagination parameter");
            let property = properties.get(name).expect("runtime pagination property");
            assert!(property["type"].is_string(), "missing DTO type for {name}");
            for field in ["type", "format", "minimum"] {
                assert_eq!(
                    parameter["schema"][field], property[field],
                    "pagination {name} {field} differs from the runtime DTO"
                );
            }
        }
        let expected = [
            ("/health", "get"),
            ("/health/live", "get"),
            ("/health/ready", "get"),
            ("/api/v1/catalog/repositories", "get"),
            ("/api/v1/schemas/build", "post"),
            ("/api/v1/schemas/load", "get"),
            ("/api/v1/schemas/register-iam", "post"),
            ("/api/v1/policies/validate", "post"),
            ("/api/v1/policies/evaluate", "post"),
            ("/api/v1/iam/policies", "post"),
            ("/api/v1/iam/policies", "get"),
            ("/api/v1/iam/policies/get", "post"),
            ("/api/v1/iam/policies/update", "put"),
            ("/api/v1/iam/policies/delete", "delete"),
            ("/api/v1/iam/evaluate", "post"),
            ("/api/v1/playground/evaluate", "post"),
        ];
        for (path, method) in expected {
            assert!(
                derived["paths"][path][method].is_object(),
                "missing {method} {path}"
            );
        }
    }

    #[test]
    fn embedded_contract_matches_export() {
        assert_eq!(export_api_doc().unwrap(), SERVED_DOCUMENT);
        assert_eq!(export_api_doc().unwrap(), export_api_doc().unwrap());
        let document: serde_json::Value = serde_json::from_slice(SERVED_DOCUMENT).unwrap();
        assert_eq!(document["info"]["version"], CONTRACT_VERSION);
        assert_ne!(CONTRACT_VERSION, env!("CARGO_PKG_VERSION"));
        assert!(
            document["info"]["description"]
                .as_str()
                .unwrap()
                .starts_with("Complete catalog of the administrative JSON plane")
        );
        assert!(document.get("sha256").is_none());
        let methods = [
            "get", "post", "put", "delete", "patch", "head", "options", "trace",
        ];
        let mut ids = std::collections::BTreeSet::new();
        let operations: Vec<_> = document["paths"]
            .as_object()
            .unwrap()
            .values()
            .flat_map(|path| path.as_object().unwrap().iter())
            .filter(|(method, _)| methods.contains(&method.as_str()))
            .collect();
        assert_eq!(
            operations.len(),
            documented_operation_count(&create_api_doc())
        );
        for (_, operation) in operations {
            let id = operation["operationId"].as_str().expect("operation ID");
            assert!(ids.insert(id), "duplicate operation ID: {id}");
        }
        fn check_refs(value: &serde_json::Value, document: &serde_json::Value) {
            match value {
                serde_json::Value::Object(object) => {
                    if let Some(reference) = object.get("$ref") {
                        let reference = reference.as_str().unwrap();
                        assert!(
                            reference.starts_with("#/"),
                            "nonlocal reference: {reference}"
                        );
                        assert!(
                            document.pointer(&reference[1..]).is_some(),
                            "unresolved: {reference}"
                        );
                    }
                    for value in object.values() {
                        check_refs(value, document);
                    }
                }
                serde_json::Value::Array(values) => {
                    for value in values {
                        check_refs(value, document);
                    }
                }
                _ => {}
            }
        }
        check_refs(&document, &document);
    }

    #[test]
    fn test_openapi_json_serialization() {
        let openapi = create_api_doc();
        let json = serde_json::to_string(&openapi);
        assert!(json.is_ok());

        let json_str = json.unwrap();
        assert!(json_str.contains("Hodei Artifacts API"));
        assert!(json_str.contains("openapi"));
        assert!(json_str.contains("paths"));
        assert!(json_str.contains("components"));
    }

    /// The schema flag of the validate operation is declared with its real
    /// semantics: accepted, optional, defaulting to the configured schema
    /// policy, and with `false` meaning a syntax-only check that never
    /// reads the schema storage. A caller that omits it and a caller that
    /// sends `false` both get what the contract says, so the declaration
    /// is the compatibility promise for the flag.
    #[test]
    fn the_validate_operation_declares_the_schema_flag_with_its_semantics() {
        let document = serde_json::to_value(create_api_doc()).unwrap();
        let request = &document["components"]["schemas"]["ValidatePolicyRequest"];
        let flag = &request["properties"]["use_schema"];
        assert_eq!(flag["type"], "boolean", "the flag is declared as a boolean");
        let required: Vec<&str> = request["required"]
            .as_array()
            .map(|values| values.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        assert!(
            !required.contains(&"use_schema"),
            "the flag is optional: a caller that omits it keeps the default"
        );
        let description = flag["description"]
            .as_str()
            .expect("the flag declares its semantics");
        assert!(
            description.contains("default: true"),
            "the declaration states the default: {description}"
        );
        assert!(
            description.contains("syntax only"),
            "the declaration states what false means: {description}"
        );
        assert!(
            description.contains("without reading schema storage"),
            "the declaration states the false mode never touches the storage: {description}"
        );
        let operation = &document["paths"]["/api/v1/policies/validate"]["post"];
        assert_eq!(
            operation["requestBody"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/ValidatePolicyRequest",
            "the operation announces the declared request schema"
        );
    }
}
