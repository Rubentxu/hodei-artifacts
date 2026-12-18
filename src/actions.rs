//! The actions the service authorizes with.
//!
//! An action has two parts: the service it belongs to and its name. The gate
//! builds the Cedar uid from them -- `Artifacts::Action::"ReadRepository"` --
//! while the persisted evaluator resolves the verb against the schema that
//! governs its requests, and the schema decides the namespace.
//!
//! Both have to name the same action, so the bundle has to declare the
//! action under the namespace the service builds. Nothing enforced that: a
//! bundle that declared the verb under another namespace would make the gate
//! unable to decide (Cedar refuses a request it cannot fit) while the
//! evaluator resolved it happily. The deployment checks it at boot and
//! refuses to start when the bundle and the service disagree.
//!
//! The actions live here so that the routes and the check name them from one
//! place: a route that invented its own action would be invisible to the
//! check.

use cedar_policy::Schema;
use hodei_authz::model::ActionId;

/// Reading a repository.
pub fn read_repository() -> ActionId {
    ActionId::new("artifacts", "ReadRepository").expect("a valid action")
}

/// Editing the declared configuration of a repository.
///
/// The edit writes the settings a repository carries (its tags, its evidence
/// admission, its publication freeze), so it is its own action: reading a
/// repository or creating one never implies it, and each section a change
/// names additionally asks for the management action of that section. A
/// policy has to grant it explicitly.
pub fn manage_repository_configuration() -> ActionId {
    ActionId::new("artifacts", "ManageRepositoryConfiguration").expect("a valid action")
}

/// Creating a repository.
pub fn create_repository() -> ActionId {
    ActionId::new("artifacts", "CreateRepository").expect("a valid action")
}

/// Managing the ABAC tags of a repository.
///
/// Tags feed tag-based policies, so whoever writes them can widen who is
/// admitted. It is its own action and no other (not `CreateRepository`, nor
/// any future update verb) implies it: a policy has to grant it explicitly.
pub fn manage_repository_tags() -> ActionId {
    ActionId::new("artifacts", "ManageRepositoryTags").expect("a valid action")
}

/// Declaring evidence admission on a repository (HSP-153).
///
/// The admission declaration names the provider the service will call out to,
/// so it is its own action: `CreateRepository` never implies it. Admission is
/// **self-declared** by whoever may manage it; it is a gate for the artifacts
/// published into that repository, not a boundary against its own owner.
pub fn manage_repository_admission() -> ActionId {
    ActionId::new("artifacts", "ManageRepositoryAdmission").expect("a valid action")
}

/// Creating and releasing a dependency freeze of a repository (HSP-161).
///
/// A freeze pins a set of digests against the garbage collection and names
/// them as an immutable, reproducible view. It is its own action: reading a
/// repository, uploading to it or administering its tags never implies it,
/// because whoever holds it decides which bytes the platform must keep.
pub fn manage_dependency_freeze() -> ActionId {
    ActionId::new("artifacts", "ManageDependencyFreeze").expect("a valid action")
}

/// Reading the history of a repository through the time machine (HSP-165).
///
/// The history lists paths, versions and digests of frozen views, and says
/// which bytes are still in the store. It is its own action: being able to
/// download an asset does not imply being able to compare what a repository
/// served at different moments.
pub fn explore_repository_history() -> ActionId {
    ActionId::new("artifacts", "ExploreRepositoryHistory").expect("a valid action")
}

/// Repairing a damaged or missing blob of a repository from the configured
/// repair source (HSP-164).
///
/// A repair writes into the content store, so it is its own action: reading
/// or uploading to a repository, freezing it or reading its history never
/// implies it. The bytes come only from the source the deployment configured,
/// and only after they hash to the digest asked for.
pub fn manage_storage_repair() -> ActionId {
    ActionId::new("artifacts", "ManageStorageRepair").expect("a valid action")
}

/// Migrating blobs of a repository to the configured destination store
/// (HSP-163).
///
/// A migration reads the content store and writes a second one, at a cost the
/// deployment bounds, so it is its own action: reading, publishing, repairing
/// or freezing never implies it. The destination is the deployment's, never the
/// request's, and the origin is never written or deleted by it.
pub fn manage_storage_migration() -> ActionId {
    ActionId::new("artifacts", "ManageStorageMigration").expect("a valid action")
}

/// Moving the reads of blobs of a repository between stores and retiring the
/// origin copy (HSP-325).
///
/// It changes where a digest is served from and can move the origin copy
/// aside, so it is its own action: migrating (which only copies), repairing or
/// freezing never implies it.
pub fn manage_storage_relocation() -> ActionId {
    ActionId::new("artifacts", "ManageStorageRelocation").expect("a valid action")
}

/// Asking the read-only tiering advisor which tier each blob of a repository
/// would belong to (HSP-326).
///
/// The advisor writes nothing and executes no placement, but it reads the
/// ledger and the store metadata of the whole repository and cites sizes and
/// costs, so it is its own action: reading or publishing never implies it, and
/// neither does `ManageStorageRelocation` (which moves bytes).
pub fn explore_storage_tiering() -> ActionId {
    ActionId::new("artifacts", "ExploreStorageTiering").expect("a valid action")
}

/// Fixing the tiering plan of a repository: which digest the operator
/// decided goes to which tier.
///
/// The plan moves no byte and switches no read, but it is the decision a
/// placement executes verbatim, so it is its own action: advising (which
/// only reads), migrating or relocating never implies it, and neither does
/// `PlaceStorageTiering` (which moves the bytes the plan names).
pub fn manage_storage_tiering_plans() -> ActionId {
    ActionId::new("artifacts", "ManageStorageTieringPlans").expect("a valid action")
}

/// Placing the digests a confirmed tiering plan names: copying them to
/// the destination the deployment configured, verifying the copy and
/// switching the reads through the journal.
///
/// It moves bytes and changes where reads are served from, so it is its
/// own action: planning, advising or migrating never implies it. A
/// placement never retires the origin and never deletes; the retirement
/// stays `ManageStorageRelocation`'s separate, hold-gated call.
pub fn place_storage_tiering() -> ActionId {
    ActionId::new("artifacts", "PlaceStorageTiering").expect("a valid action")
}

/// Asking the selective reevaluation of a repository's trust: the
/// concessions whose declared version is no longer the active one, and
/// the ones whose validity lapsed, are said again through the reactive
/// cycle.
///
/// It can revoke and re-grant concessions, so it is its own action:
/// promoting, investigating or reading the repository never implies it.
pub fn manage_trust_reevaluation() -> ActionId {
    ActionId::new("artifacts", "ManageTrustReevaluation").expect("a valid action")
}

/// Reading or re-baselining the rollback/freeze state of the signed index of
/// a proxy repository (HSP-167).
///
/// Re-baselining tells the proxy to accept the next verified `Release`
/// whatever its date, so it is its own action: downloading, publishing or
/// managing the repository never implies it, and a policy has to grant it
/// explicitly to whoever may decide that an upstream legitimately went back.
pub fn manage_mirror_metadata() -> ActionId {
    ActionId::new("artifacts", "ManageMirrorMetadata").expect("a valid action")
}

/// Declaring a publication freeze on a repository (HSP-322, from HSP-161).
///
/// A freeze blocks every publication of the repository (a denial-of-publication
/// lever), so it is its own action: `CreateRepository`, `UploadAsset` and the
/// other management actions never imply it. A policy has to grant it
/// explicitly.
pub fn manage_repository_freeze() -> ActionId {
    ActionId::new("artifacts", "ManageRepositoryFreeze").expect("a valid action")
}

/// Managing the trusted publishers of a repository (HSP-152).
///
/// A trusted publisher binds an OIDC identity to the publication into the
/// repository, so whoever writes it decides who can publish without a
/// long-lived secret. It is its own action: `CreateRepository`,
/// `UploadAsset` and the other management actions never imply it.
pub fn manage_trusted_publishers() -> ActionId {
    ActionId::new("artifacts", "ManageTrustedPublishers").expect("a valid action")
}

/// Verifying a trust passport against the roots the deployment pinned
/// (HSP-321 / HSP-160).
///
/// The verification returns a verdict and grants nothing, but it spends CPU
/// and reads the revocation ledger, and it tells the caller whether a
/// record about their repository is sound: it is its own action, and
/// reading, downloading or managing a repository never implies it.
pub fn verify_trust_passport() -> ActionId {
    ActionId::new("artifacts", "VerifyTrustPassport").expect("a valid action")
}

/// Reading the trust capsule of a release.
///
/// The capsule is a read: it is a view of the evidence that is there, and
/// reading it does not change anything. It has its own action because it
/// answers a different question than the repository does, and a deployment
/// may want to let one and not the other.
pub fn read_capsule() -> ActionId {
    ActionId::new("artifacts", "ReadCapsule").expect("a valid action")
}

/// Reaching the administrative surface.
pub fn access_admin_api() -> ActionId {
    ActionId::new("admin", "AccessAdminApi").expect("a valid action")
}

/// IAM administration actions (HSP-572, roles HSP-579): each
/// mutation of identities, links, groups, memberships,
/// assignments and role grants decides with its own `Iam` action
/// on the concrete target resource, so a bundle can grant link
/// administration without granting membership or role
/// administration. The names are the contract shared with the
/// `hodei-iam` crate.
pub fn iam_admin_actions() -> Vec<ActionId> {
    [
        "CreateIdentity",
        "LinkIdentity",
        "SuspendIdentity",
        "ReinstateIdentity",
        "CreateGroup",
        "ManageMembership",
        "AssignPolicy",
        "UnassignPolicy",
        "DefineRole",
        "AssignRole",
        "UnassignRole",
        "DeactivateRole",
    ]
    .into_iter()
    .map(|name| ActionId::new("iam", name).expect("a valid action"))
    .collect()
}

/// Require every IAM administration action to be declared by the
/// bundle's schema: enabling `security.iam_admin_enabled` against
/// a bundle that cannot decide those actions would answer 403 to
/// every administrator forever, so the deployment refuses to start
/// with the exact missing action named instead.
pub fn check_iam_admin_declared(schema: &Schema) -> Result<(), String> {
    for action in iam_admin_actions() {
        check_declared(schema, &action)?;
    }
    Ok(())
}

/// Publishing content in a repository.
///
/// Publishing and downloading are two different actions because a
/// deployment may want one without the other: a principal that only
/// publishes is a write-only principal, and a principal that only reads
/// is a mirror. With a single action, a permission cannot be said.
pub fn upload_asset() -> ActionId {
    ActionId::new("artifacts", "UploadAsset").expect("a valid action")
}

/// Downloading content from a repository.
pub fn download_asset() -> ActionId {
    ActionId::new("artifacts", "DownloadAsset").expect("a valid action")
}

/// Deleting an asset of a repository, with the history of its path (HSP-113).
///
/// A deletion is logical: the catalog stops naming the content, and the
/// garbage collector decides later whether the bytes can go (holds and other
/// references keep them). It is its own action: uploading, downloading or
/// promoting never implies it, and a policy has to grant it explicitly to
/// whoever may take content out of a repository.
pub fn delete_asset() -> ActionId {
    ActionId::new("artifacts", "DeleteAsset").expect("a valid action")
}

/// Linking an execution receipt to an artifact of a repository (HSP-37).
///
/// A receipt is a claim about which run produced an artifact, and what the
/// capsule shows about the builder is read from it. It is its own action:
/// uploading, downloading or promoting never implies it, and a policy has to
/// grant it explicitly to whoever may vouch for the origin of an artifact.
pub fn ingest_execution_receipt() -> ActionId {
    ActionId::new("artifacts", "IngestExecutionReceipt").expect("a valid action")
}

/// Promoting a digest of a repository to its trusted channel.
///
/// It is the permission of **who** may promote. Whether the software
/// qualifies is decided by the trust policy, and both have to say yes.
pub fn promote_asset() -> ActionId {
    ActionId::new("artifacts", "PromoteAsset").expect("a valid action")
}

/// Revoking the promotion of a digest, or of a whole decision.
///
/// It is its own action: whoever may promote is not thereby the one who
/// may take a promotion back, and a policy can grant either alone.
pub fn revoke_promotion() -> ActionId {
    ActionId::new("artifacts", "RevokePromotion").expect("a valid action")
}

/// Investigating a subject.
///
/// It is a **read**: the investigation explains what the service knows
/// about a subject, and it does not change anything. It has its own
/// action because it answers a different question than the download does:
/// a deployment may want to let a principal read the bytes of a package
/// without letting it ask why the package is affected.
pub fn investigate() -> ActionId {
    ActionId::new("artifacts", "Investigate").expect("a valid action")
}

/// Every action the service authorizes with.
pub fn all() -> Vec<ActionId> {
    vec![
        read_repository(),
        create_repository(),
        manage_repository_configuration(),
        manage_repository_tags(),
        manage_repository_admission(),
        manage_dependency_freeze(),
        explore_repository_history(),
        manage_storage_repair(),
        manage_storage_migration(),
        manage_storage_relocation(),
        explore_storage_tiering(),
        manage_mirror_metadata(),
        manage_repository_freeze(),
        manage_trusted_publishers(),
        verify_trust_passport(),
        read_capsule(),
        access_admin_api(),
        upload_asset(),
        download_asset(),
        delete_asset(),
        ingest_execution_receipt(),
        promote_asset(),
        revoke_promotion(),
        investigate(),
    ]
}

/// Check that the bundle declares the action of the passport verification.
///
/// Only an instance that pins passport roots has to declare it.
pub fn check_passport_declared(schema: &Schema) -> Result<(), String> {
    check_declared(schema, &verify_trust_passport())
}

/// Check that the bundle declares the action of the trusted publishers.
///
/// Only an instance that wires the publishers has to declare it.
pub fn check_publishers_declared(schema: &Schema) -> Result<(), String> {
    check_declared(schema, &manage_trusted_publishers())
}

/// Check that the bundle declares the two actions of the promotion.
///
/// It is separate from [`check_service_declared`] because it only applies
/// to an instance that wires the promotion service: an instance without
/// one never builds those actions and does not have to declare them.
pub fn check_promotion_declared(schema: &Schema) -> Result<(), String> {
    check_declared(schema, &promote_asset())?;
    check_declared(schema, &revoke_promotion())
}

/// Check that the bundle declares the action the service authorizes with.
///
/// The gate builds the Cedar uid of an action from its service and its name,
/// and the bundle has to declare exactly that action: named once, and under
/// the namespace the service builds. A bundle that declares the verb under
/// another namespace, or that declares it twice, would make the two circuits
/// of the platform decide about different actions.
///
/// The reason is returned when the bundle and the service disagree, because
/// a deployment that does not start has to say why.
pub fn check_declared(schema: &Schema, action: &ActionId) -> Result<(), String> {
    let expected = action.to_cedar_uid();
    let declared: Vec<String> = schema
        .actions()
        .filter(|uid| uid.id().unescaped() == action.name())
        .map(|uid| uid.to_string())
        .collect();

    match declared.len() {
        0 => Err(format!(
            "the authorization bundle does not declare the action {expected}"
        )),
        1 => {
            let declared = &declared[0];
            if declared == &expected {
                Ok(())
            } else {
                Err(format!(
                    "the authorization bundle declares the action {declared}, but the service \
                     authorizes with {expected}; the two have to name the same action"
                ))
            }
        }
        _ => Err(format!(
            "the authorization bundle declares the action {} more than once ({}), so the verb does \
             not identify one action",
            action.name(),
            declared.join(", ")
        )),
    }
}

/// Check that the bundle declares every action the service authorizes with.
///
/// The administrative action is only checked when the administrative surface
/// is enabled: a deployment that closes it never builds that action, so it
/// never needs to declare it. The same goes for the upload of the content:
/// an instance that does not mount a surface that writes does not build
/// that action, and does not have to declare it.
///
/// The download of the content is always required: the search of the
/// catalog and the detail of a package are always mounted, and they ask
/// for that permission, because a listing says what is inside. A bundle
/// that does not declare it would leave those two surfaces without a
/// verdict, and every request would end in a 500.
///
/// The investigation action is always required for the same reason
/// (HSP-508): the tenant observability reads — audit history,
/// contextual risk and runtime observations — are mounted on every
/// deployment and decide `Investigate` in the least-privilege profile,
/// independently of whether the knowledge surface is enabled. Gating
/// the check on that surface let a bundle start and then deny those
/// reads for every principal. The parameter is retained so existing
/// call sites keep compiling; it no longer gates the check.
pub fn check_service_declared(
    schema: &Schema,
    admin_enabled: bool,
    raw_enabled: bool,
    oci_enabled: bool,
    _investigation_enabled: bool,
) -> Result<(), String> {
    check_declared(schema, &read_repository())?;
    check_declared(schema, &read_capsule())?;
    check_declared(schema, &create_repository())?;
    check_declared(schema, &manage_repository_configuration())?;
    check_declared(schema, &manage_repository_tags())?;
    check_declared(schema, &manage_repository_admission())?;
    check_declared(schema, &manage_repository_freeze())?;
    check_scope_attributes_declared(schema)?;
    check_declared(schema, &download_asset())?;
    // The observability reads are always mounted and decide this
    // action in the least-privilege profile (see the fn doc): without
    // the declaration the bundle cannot grant it, and every such read
    // would end in a 403 instead of the service refusing to start.
    check_declared(schema, &investigate())?;
    if admin_enabled {
        check_declared(schema, &access_admin_api())?;
    }
    if raw_enabled || oci_enabled {
        // The content surface **writes**: without the upload declared, the
        // bundle cannot decide on a push, and every request would end in a
        // 403 instead of the service refusing to start.
        check_declared(schema, &upload_asset())?;
    }
    if raw_enabled {
        // The raw surface also deletes (HSP-113). A bundle without the action
        // would leave every deletion without a verdict (a 500), so the
        // deployment refuses to start instead.
        check_declared(schema, &delete_asset())?;
        // The receipts of execution (HSP-37) are ingested over the same raw
        // surface; the same reasoning applies.
        check_declared(schema, &ingest_execution_receipt())?;
    }
    Ok(())
}

/// Check that the bundle's schema accepts the trusted scope attributes
/// (`namespace`, `tags`) on `Artifacts::Repository`.
///
/// Every repository decision carries those attributes (HSP-321). Cedar
/// refuses an entity with an attribute the schema does not declare, so a
/// bundle that omits them would turn every repository decision into
/// `Indeterminate`. The deployment refuses to start instead. Declare them
/// as optional (`"required": false`) so decisions without a scope still
/// validate.
pub fn check_scope_attributes_declared(schema: &Schema) -> Result<(), String> {
    use cedar_policy::{
        Entities, Entity, EntityId, EntityTypeName, EntityUid, RestrictedExpression,
    };
    use std::collections::HashMap;
    use std::str::FromStr;

    let probe = || -> Result<(), String> {
        let type_name =
            EntityTypeName::from_str("Artifacts::Repository").map_err(|error| error.to_string())?;
        let uid = EntityUid::from_type_name_and_id(type_name, EntityId::new("probe"));
        let attributes = HashMap::from([
            (
                crate::authorization::NAMESPACE_ATTRIBUTE.to_string(),
                RestrictedExpression::new_string("probe".to_string()),
            ),
            (
                crate::authorization::TAGS_ATTRIBUTE.to_string(),
                RestrictedExpression::new_set([RestrictedExpression::new_string(
                    "probe".to_string(),
                )]),
            ),
        ]);
        let entity = Entity::new(uid, attributes, std::collections::HashSet::new())
            .map_err(|error| error.to_string())?;
        Entities::from_entities([entity], Some(schema))
            .map(|_| ())
            .map_err(|error| error.to_string())
    };
    probe().map_err(|reason| {
        format!(
            "the authorization schema must declare the optional attributes `namespace` (String) \
             and `tags` (Set<String>) on Artifacts::Repository: {reason}"
        )
    })
}

#[cfg(test)]
mod scope_tests {
    use super::*;

    fn schema_of(text: &str) -> Schema {
        Schema::from_json_str(text).expect("a schema")
    }

    #[test]
    fn shipped_schemas_declare_the_scope_attributes_and_the_tag_action() {
        for text in [
            include_str!("../config/community/schema.json"),
            include_str!("../config/examples/schema.json"),
        ] {
            let schema = schema_of(text);
            check_scope_attributes_declared(&schema).expect("scope attributes declared");
            check_declared(&schema, &manage_repository_tags()).expect("tag action declared");
            check_declared(&schema, &manage_repository_admission())
                .expect("admission action declared");
            check_declared(&schema, &manage_dependency_freeze())
                .expect("dependency freeze action declared");
            check_declared(&schema, &explore_repository_history())
                .expect("repository history action declared");
            check_declared(&schema, &manage_storage_repair())
                .expect("storage repair action declared");
            check_declared(&schema, &manage_storage_migration())
                .expect("storage migration action declared");
            check_declared(&schema, &manage_storage_relocation())
                .expect("storage relocation action declared");
            check_declared(&schema, &explore_storage_tiering())
                .expect("storage tiering action declared");
            check_declared(&schema, &manage_mirror_metadata())
                .expect("mirror metadata action declared");
            check_declared(&schema, &verify_trust_passport())
                .expect("passport verification action declared");
            check_declared(&schema, &manage_repository_freeze()).expect("freeze action declared");
            check_declared(&schema, &investigate()).expect("investigation action declared");
        }
    }

    #[test]
    fn a_schema_without_the_investigation_action_is_refused_at_boot() {
        // The observability reads are always mounted (HSP-508): the
        // check refuses a bundle without `Investigate` even when the
        // knowledge surface is not enabled.
        let text = include_str!("../config/community/schema.json")
            .replace("\"Investigate\"", "\"ExploreSomethingElse\"");
        let error = check_service_declared(&schema_of(&text), false, false, false, false)
            .expect_err("a bundle without the investigation action must not start");
        assert!(error.contains("Investigate"), "{error}");
    }

    #[test]
    fn the_community_bundle_validates_against_the_community_schema() {
        use std::sync::Arc;

        use cedar_policy::Entities;
        use hodei_authz::cedar::CedarAuthorizer;
        use hodei_authz::hrn_mapper::HrnCedarMapper;

        let schema = schema_of(include_str!("../config/community/schema.json"));
        let shipped = include_str!("../config/community/policies.cedar")
            .replace("__ACCOUNT__", "acme")
            .replace("__USER__", "alice");
        CedarAuthorizer::from_policies(
            &shipped,
            Entities::empty(),
            Arc::new(HrnCedarMapper),
            schema.clone(),
        )
        .expect("the shipped community policies validate against the shipped schema");

        let grant = r#"permit(principal == Iam::User::"hrn:hodei:iam::acme:User/alice", action == Artifacts::Action::"Investigate", resource);"#;
        CedarAuthorizer::from_policies(
            grant,
            Entities::empty(),
            Arc::new(HrnCedarMapper),
            schema.clone(),
        )
        .expect("an explicit Investigate grant validates against the community schema");

        let undeclared = r#"permit(principal == Iam::User::"hrn:hodei:iam::acme:User/alice", action == Artifacts::Action::"TeleportAsset", resource);"#;
        assert!(
            CedarAuthorizer::from_policies(
                undeclared,
                Entities::empty(),
                Arc::new(HrnCedarMapper),
                schema,
            )
            .is_err(),
            "a policy on an undeclared action must not validate"
        );
    }

    #[test]
    fn a_schema_without_the_scope_attributes_is_refused_at_boot() {
        let text = include_str!("../config/community/schema.json")
            .replace("\"namespace\"", "\"unrelated\"");
        let error = check_scope_attributes_declared(&schema_of(&text)).unwrap_err();
        assert!(error.contains("namespace"), "{error}");
    }
}
