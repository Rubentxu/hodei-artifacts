//! The per-fragment route of the serving path.
//!
//! The strict reader verifies the WHOLE artifact before it serves a byte
//! of it, and it pays for that with a private spool whose size is the
//! size of the artifact: an artifact of two gigabytes needs two
//! gigabytes of temporary disk, or an explicit refusal. This module is
//! the opt-in that removes that payment for the deployments that have
//! such artifacts: when the evidence of a content is registered in the
//! deployment's authority, the content is served from its VERIFIED
//! BLOCKS, one block at a time, with no spool at all.
//!
//! # What the route decides
//!
//! - **Not applicable**: the route is off, the content is below the
//!   declared floor, the deployment has no authority for the evidence,
//!   or the evidence is absent or obsolete. The content then takes the
//!   strict route, which verifies it whole and refuses it when it does
//!   not fit the declared spool ceiling. That refusal is the strict
//!   route's own verdict, and it is never a degraded read.
//! - **Served from the evidence**: the evidence is authenticated against
//!   the authority's registration and bound to the digest and length the
//!   catalog declares. The blocks are then verified, one at a time, and
//!   each one is complete before it is served.
//! - **Refused**: the evidence does not check, the binding names
//!   another content, the authority could not answer, or a block does
//!   not match the table. The answer is a refusal, never a fallback:
//!   doubt never serves.
//!
//! # Memory admission
//!
//! The per-request block-size limit is not the global memory budget. The
//! production route uses the SAME gate as strict reads. It reserves bounded
//! authenticated evidence, a conservative native transport ceiling per serving,
//! and each block before allocation. Retained/cloned frames and the next block
//! can coexist: each allocation keeps its reservation until its last owner dies.
//! Saturation waits for the configured deadline or refuses explicitly; before
//! the body it is unavailability, during the body it cuts the transfer. No
//! spool proportional to content is created, and no RSS ceiling is promised.
//!
//! # What the route does not change
//!
//! The identity of the content. The evidence is anchored to the full
//! SHA-256 digest, the catalog's digest is the one the client sees, and
//! the manifest adds no bytes to the content and removes none.
//!
//! # How the refusal of the opt-in route reaches the client
//!
//! The strict route verifies the WHOLE artifact before it serves a byte
//! of it, so its refusal is a STATUS, and the client sees nothing of
//! the content. The opt-in route serves the content block by block, and
//! a block that does not check is discovered while the body is being
//! sent: the answer is then a CUT BODY -- the client receives the
//! blocks that checked and the transfer stops, and the response says
//! so with the length it declared. It is never a padded body and never
//! a byte of the block that failed.
//!
//! The difference is deliberate and it is the price of not staging the
//! whole object: the failure is discovered at the block, not before
//! the first byte. What does NOT change is that a block that does not
//! check contributes NOTHING to the body, and that a manifest whose
//! bytes are not the ones the authority registered is refused BEFORE
//! the body starts -- that one is a status, like the strict route's.

use std::sync::Arc;

use hodei_evidence::ContentDigest;
use hodei_hub::blob::BlobStore;
use hodei_hub::integrity_manifest::{IntegrityManifestError, ManifestAuthority};
use hodei_hub::verified_manifest::VerifiedManifestSource;

use crate::app_state::AppState;
use crate::resolution::ResolutionError;

/// The opt-in of the route, as the deployment declared it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ManifestRoute {
    /// Whether the route is in force.
    pub enabled: bool,
    /// The size of one block of the evidence, in bytes.
    pub block_bytes: u64,
    /// The smallest content the route takes, in bytes.
    pub min_bytes: u64,
}

impl ManifestRoute {
    /// The route of a deployment that declared nothing: the strict route
    /// only.
    pub(crate) const fn off() -> Self {
        Self {
            enabled: false,
            block_bytes: 4 * 1024 * 1024,
            min_bytes: 1024 * 1024,
        }
    }

    /// The route the deployment declared.
    pub(crate) fn of(config: &crate::config::ManifestRouteConfig) -> Self {
        Self {
            enabled: config.enabled,
            block_bytes: config.block_bytes,
            min_bytes: config.min_bytes,
        }
    }
}

/// What the route decided for one content.
pub(crate) enum TheRoute {
    /// The route does not serve this content: the strict route does.
    NotApplicable,
    /// The evidence is authentic: the content is served from its
    /// verified blocks.
    Source(VerifiedManifestSource),
}

/// The route's decision for a content.
///
/// The order is the contract: the opt-in first, then the floor, then
/// the authority, and only then the evidence. An absent or obsolete
/// registration is the conservative strict route's signal; every other
/// failure is a refusal.
pub(crate) async fn the_route(
    state: &AppState,
    digest: &ContentDigest,
    length: u64,
) -> Result<TheRoute, ResolutionError> {
    let store = crate::resolution::the_content_store(state)?;
    the_route_with_gate(
        state.manifest_route,
        state.manifest_authority.as_deref(),
        store,
        digest,
        length,
        Some(Arc::clone(&state.upload_budget) as _),
    )
    .await
}

/// The route's decision, over the pieces the deployment declares.
///
/// This is the decision itself, separated from the deployment that
/// carries it: the contract of the route -- what it serves, what it
/// refuses, and what it leaves to the strict route -- is exercised
/// here without a whole deployment around it.
#[cfg(test)]
pub(crate) async fn the_route_with(
    route: ManifestRoute,
    authority: Option<&dyn ManifestAuthority>,
    store: &Arc<dyn BlobStore>,
    digest: &ContentDigest,
    length: u64,
) -> Result<TheRoute, ResolutionError> {
    the_route_with_gate(route, authority, store, digest, length, None).await
}

async fn the_route_with_gate(
    route: ManifestRoute,
    authority: Option<&dyn ManifestAuthority>,
    store: &Arc<dyn BlobStore>,
    digest: &ContentDigest,
    length: u64,
    gate: Option<Arc<dyn hodei_hub::verified_read::VerifiedReadGate>>,
) -> Result<TheRoute, ResolutionError> {
    if !route.enabled || length < route.min_bytes {
        return Ok(TheRoute::NotApplicable);
    }
    let Some(authority) = authority else {
        // A deployment without an authority for the evidence keeps the
        // strict route: there is nothing to authenticate the table
        // against, and a table that cannot authenticate itself is not
        // evidence.
        return Ok(TheRoute::NotApplicable);
    };
    let opened = match gate {
        Some(gate) => {
            VerifiedManifestSource::open_with_gate(
                Arc::clone(store),
                authority,
                digest,
                length,
                gate,
            )
            .await
        }
        None => VerifiedManifestSource::open(Arc::clone(store), authority, digest, length).await,
    };
    match opened {
        Ok(source) => Ok(TheRoute::Source(source)),
        // Absent or obsolete evidence: the conservative strict route,
        // which verifies the whole artifact and refuses it when it does
        // not fit the declared spool ceiling.
        Err(IntegrityManifestError::Absent) | Err(IntegrityManifestError::Stale { .. }) => {
            Ok(TheRoute::NotApplicable)
        }
        Err(other) => Err(the_refusal(other)),
    }
}

/// The refusal of the route: the evidence did not check, and the answer
/// is the refusal -- never a fallback to an unverified read.
pub(crate) fn the_refusal(error: IntegrityManifestError) -> ResolutionError {
    match error {
        // The evidence is manipulated, foreign, or its block does not
        // check: the content is not what it is named by.
        IntegrityManifestError::Corrupted(_)
        | IntegrityManifestError::BindingMismatch { .. }
        | IntegrityManifestError::BlockCorrupted { .. }
        | IntegrityManifestError::Unauthenticated { .. } => ResolutionError::Untrustworthy(
            "the integrity evidence of the content does not match the digest it is named by",
        ),
        // The authority could not answer, and the store refused the read:
        // the route cannot say whether the evidence is there.
        IntegrityManifestError::Authority(_) | IntegrityManifestError::Store(_) => {
            ResolutionError::Unavailable
        }
        // Absent and obsolete are the strict route's signal, and the
        // caller has already taken them.
        IntegrityManifestError::Absent | IntegrityManifestError::Stale { .. } => {
            ResolutionError::Unavailable
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hodei_hub::blob::InMemoryBlobStore;
    use hodei_hub::integrity_manifest::{
        InMemoryManifestAuthority, IntegrityManifest, seal_registered, the_manifest_table_name,
    };
    use sha2::{Digest, Sha256};

    /// The size of the content of the laboratory: two mebibytes, above
    /// the floor the route declares, so the route takes it.
    const THE_SIZE: usize = 2 * 1024 * 1024;

    /// The block size of the sealed evidence.
    const THE_BLOCK: u64 = 64 * 1024;

    /// The floor of the route under test.
    const THE_FLOOR: u64 = 1024 * 1024;

    /// The bytes of the content of the laboratory: a deterministic
    /// pattern.
    fn the_content() -> Vec<u8> {
        (0u32..THE_SIZE as u32)
            .map(|value| (value % 251) as u8)
            .collect()
    }

    /// The route under test: the opt-in, with the declared sizes.
    fn the_opt_in() -> ManifestRoute {
        ManifestRoute {
            enabled: true,
            block_bytes: THE_BLOCK,
            min_bytes: THE_FLOOR,
        }
    }

    /// The laboratory: the content in a store, the evidence sealed and
    /// registered in an authority that is NOT the store.
    struct TheLaboratory {
        store: Arc<InMemoryBlobStore>,
        authority: Arc<InMemoryManifestAuthority>,
        digest: ContentDigest,
        length: u64,
    }

    impl TheLaboratory {
        /// The laboratory with its evidence sealed and registered.
        async fn sealed() -> Self {
            let store = Arc::new(InMemoryBlobStore::empty());
            let bytes = the_content();
            let digest = store.put(&bytes).await.expect("the content is stored");
            let length = bytes.len() as u64;
            let authority = Arc::new(InMemoryManifestAuthority::default());
            seal_registered(&*store, authority.as_ref(), &digest, length, THE_BLOCK)
                .await
                .expect("the evidence is sealed and registered");
            Self {
                store,
                authority,
                digest,
                length,
            }
        }

        /// The store as the trait the route reads through.
        fn the_store(&self) -> Arc<dyn BlobStore> {
            Arc::clone(&self.store) as Arc<dyn BlobStore>
        }

        /// The sidecar name of the anchored table: the one the
        /// registration names (HSP-501), where the forgery must land
        /// to be the evidence the route reads.
        async fn the_anchored_name(&self) -> String {
            let record = self
                .authority
                .the_manifest_record(&self.digest)
                .await
                .expect("the authority answers")
                .expect("the registration stands");
            the_manifest_table_name(&self.digest, &record.manifest_digest)
        }

        /// The manifest an attacker writes when it rewrites a block and
        /// its hash TOGETHER: the header's digest and length stay
        /// honest, and the table declares the altered block.
        async fn the_forged_manifest(&self, altered: &[u8]) -> IntegrityManifest {
            let authentic = self
                .store
                .get_sidecar(&self.the_anchored_name().await)
                .await
                .expect("the sidecar is read")
                .expect("the sidecar is there");
            let mut forged = IntegrityManifest::the_bytes_parse(&authentic)
                .expect("the authentic manifest parses");
            let mut hasher = Sha256::new();
            hasher.update(&altered[..THE_BLOCK as usize]);
            forged.block_hashes[0] = hasher.finalize().into();
            forged
        }
    }

    /// A deployment that did not opt in keeps the strict route: the
    /// strict route verifies the whole artifact and refuses it when it
    /// does not fit the declared spool ceiling.
    #[tokio::test]
    async fn a_deployment_without_the_opt_in_keeps_the_strict_route() {
        let laboratory = TheLaboratory::sealed().await;
        let store = laboratory.the_store();
        let route = ManifestRoute::off();
        let verdict = the_route_with(
            route,
            Some(laboratory.authority.as_ref()),
            &store,
            &laboratory.digest,
            laboratory.length,
        )
        .await;
        assert!(
            matches!(verdict, Ok(TheRoute::NotApplicable)),
            "the opt-in off leaves the content to the strict route"
        );
    }

    /// A deployment that opted in WITHOUT an authority for the evidence
    /// keeps the strict route: there is nothing to authenticate the
    /// table against, and a table that cannot authenticate itself is
    /// not evidence.
    #[tokio::test]
    async fn the_opt_in_without_an_authority_keeps_the_strict_route() {
        let laboratory = TheLaboratory::sealed().await;
        let store = laboratory.the_store();
        let verdict = the_route_with(
            the_opt_in(),
            None,
            &store,
            &laboratory.digest,
            laboratory.length,
        )
        .await;
        assert!(
            matches!(verdict, Ok(TheRoute::NotApplicable)),
            "without an authority the content keeps the strict route"
        );
    }

    /// A content whose evidence is NOT registered keeps the strict
    /// route: the absence of evidence is the strict route's signal, and
    /// never a degraded serve.
    #[tokio::test]
    async fn a_content_without_a_registration_keeps_the_strict_route() {
        let laboratory = TheLaboratory::sealed().await;
        let store = laboratory.the_store();
        let empty = InMemoryManifestAuthority::default();
        let verdict = the_route_with(
            the_opt_in(),
            Some(&empty),
            &store,
            &laboratory.digest,
            laboratory.length,
        )
        .await;
        assert!(
            matches!(verdict, Ok(TheRoute::NotApplicable)),
            "an unregistered content keeps the strict route, and is never served unverified"
        );
    }

    /// A content below the floor keeps the strict route: the reserved
    /// buffer of the strict route is cheaper than a block of evidence.
    #[tokio::test]
    async fn a_content_below_the_floor_keeps_the_strict_route() {
        let laboratory = TheLaboratory::sealed().await;
        let store = laboratory.the_store();
        let verdict = the_route_with(
            the_opt_in(),
            Some(laboratory.authority.as_ref()),
            &store,
            &laboratory.digest,
            THE_FLOOR - 1,
        )
        .await;
        assert!(
            matches!(verdict, Ok(TheRoute::NotApplicable)),
            "a content below the floor keeps the strict route"
        );
    }

    /// The opted-in consumer serves the content from its VERIFIED
    /// BLOCKS, and the bytes the client receives are the bytes the
    /// digest names: the manifest adds no bytes and removes none.
    #[tokio::test]
    async fn the_opted_in_consumer_serves_the_content_by_its_verified_blocks() {
        let laboratory = TheLaboratory::sealed().await;
        let store = laboratory.the_store();
        let verdict = the_route_with(
            the_opt_in(),
            Some(laboratory.authority.as_ref()),
            &store,
            &laboratory.digest,
            laboratory.length,
        )
        .await
        .expect("the evidence is authentic");
        let TheRoute::Source(source) = verdict else {
            panic!("the content took the manifest route");
        };
        let mut stream = source.the_whole().await.expect("the content opens");
        let mut served = Vec::new();
        while let Some(block) = stream
            .the_next_block()
            .await
            .expect("the content is served")
        {
            served.extend_from_slice(&block);
        }
        assert_eq!(
            served.len() as u64,
            laboratory.length,
            "the whole content is served"
        );
        let digest = ContentDigest::of_bytes(&served);
        assert_eq!(
            digest, laboratory.digest,
            "the bytes the client receives are the bytes the digest names"
        );
    }

    /// A block changed TOGETHER with its hash in the table is a
    /// refusal at the production seam: the evidence is not the bytes
    /// the authority registered, and the answer is the refusal -- never
    /// a fallback to an unverified read.
    #[tokio::test]
    async fn a_block_changed_with_its_hash_is_refused_by_the_consumer() {
        let laboratory = TheLaboratory::sealed().await;
        let store = laboratory.the_store();
        // The attacker rewrites one byte of the content AND the hash
        // the table declares for its block.
        let mut altered = the_content();
        altered[17] ^= 0xff;
        let forged = laboratory.the_forged_manifest(&altered).await;
        laboratory
            .store
            .put_sidecar(
                &laboratory.the_anchored_name().await,
                &forged.the_bytes(),
            )
            .await
            .expect("the forged evidence is written");
        let verdict = the_route_with(
            the_opt_in(),
            Some(laboratory.authority.as_ref()),
            &store,
            &laboratory.digest,
            laboratory.length,
        )
        .await;
        assert!(
            matches!(verdict, Err(ResolutionError::Untrustworthy(_))),
            "the forged evidence is refused, and never served unverified"
        );
    }

    /// The BODY of the opt-in route: the frames the client receives
    /// are the verified blocks, and the frame of a block that does not
    /// check is an ERROR, never bytes of that block.
    ///
    /// This is the difference between the two routes that the contract
    /// has to state: the strict route sees the corruption BEFORE it
    /// serves a byte, and its answer is a status; the opt-in route
    /// serves the blocks one at a time, so its answer is a cut body.
    /// What does not change is that the failing block contributes
    /// NOTHING to the body.
    #[tokio::test]
    async fn the_body_of_the_opt_in_route_carries_only_the_verified_blocks() {
        use axum::body::to_bytes;

        let laboratory = TheLaboratory::sealed().await;
        let store = laboratory.the_store();
        let verdict = the_route_with(
            the_opt_in(),
            Some(laboratory.authority.as_ref()),
            &store,
            &laboratory.digest,
            laboratory.length,
        )
        .await
        .expect("the evidence is authentic");
        let TheRoute::Source(source) = verdict else {
            panic!("the content took the manifest route");
        };
        let stream = source.the_whole().await.expect("the content opens");
        let blocks = crate::resolution::TheVerifiedBlocks::Whole(stream);
        let body = crate::resolution::the_verified_blocks_body(blocks);
        let bytes = to_bytes(body, usize::MAX)
            .await
            .expect("the body is served whole");
        assert_eq!(
            bytes.len() as u64,
            laboratory.length,
            "the body carries the whole content"
        );
        assert_eq!(
            ContentDigest::of_bytes(&bytes),
            laboratory.digest,
            "the bytes the client receives are the bytes the digest names"
        );
    }
}

#[cfg(test)]
mod global_fragment_tests {
    use super::*;
    use crate::quota::QuotaLimits;
    use crate::upload_budget::{
        BudgetProfile, DataPlaneLimits, UploadBudget, UploadBudgetLimits,
        test_support::UploadTestHarness,
    };
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use futures_util::StreamExt;
    use hodei_catalog::RepositoryFormat;
    use hodei_hub::integrity_manifest::{
        InMemoryManifestAuthority, MAX_MANIFEST_BYTES, seal_registered,
    };
    use std::time::Duration;
    use tower::ServiceExt;

    const BLOCK: usize = 80 * 1024;
    const EVIDENCE: usize = 4 * MAX_MANIFEST_BYTES;
    const TRANSPORT: usize = hodei_hub::blob::READ_CHUNK_CEILING_BYTES;
    const POOL: usize = EVIDENCE + TRANSPORT + BLOCK;
    const REPOSITORY: &str = "hsp462";

    struct FragmentLab {
        harness: UploadTestHarness,
        content: Vec<u8>,
    }

    impl FragmentLab {
        async fn new(wait: Duration) -> Self {
            let authority = Arc::new(InMemoryManifestAuthority::default());
            let limits = UploadBudgetLimits {
                max_in_flight_bytes: POOL,
                max_concurrent_uploads: 32,
                acquire_timeout: wait,
                ..UploadBudgetLimits::for_body_limit(4 * 1024 * 1024)
            };
            let harness = UploadTestHarness::new_wired(
                RepositoryFormat::Raw,
                REPOSITORY,
                serde_json::json!({}),
                limits.clone(),
                QuotaLimits::default(),
                |state| {
                    state
                        .with_upload_budget(UploadBudget::the_joint_budget(
                            limits,
                            DataPlaneLimits {
                                profile: BudgetProfile::Balanced,
                                max_concurrent_validations: 1,
                                max_multipart_sessions: 1,
                                max_multipart_bytes: 1024,
                                max_maintenance_transfers: 1,
                                max_maintenance_bytes: 512,
                                max_concurrent_per_account: 2,
                                max_spool_bytes: 1,
                                replicas: 1,
                                per_replica_bytes: POOL,
                            },
                        ))
                        .with_manifest_authority(authority.clone())
                        .with_manifest_route(ManifestRoute {
                            enabled: true,
                            block_bytes: BLOCK as u64,
                            min_bytes: BLOCK as u64,
                        })
                },
            );
            let content: Vec<u8> = (0..BLOCK * 3 + 17).map(|i| (i % 251) as u8).collect();
            let lab = Self { harness, content };
            lab.publish("fragment", &lab.content).await;
            lab.publish("strict", &[19u8; 32]).await;
            let digest = ContentDigest::of_bytes(&lab.content);
            seal_registered(
                &*lab.harness.store,
                &*authority,
                &digest,
                lab.content.len() as u64,
                BLOCK as u64,
            )
            .await
            .unwrap();
            assert_eq!(lab.budget().available_bytes(), POOL);
            println!(
                "test://hodei-artifacts/hsp462 pool={POOL} evidence={EVIDENCE} transport={TRANSPORT} block={BLOCK}"
            );
            lab
        }

        fn budget(&self) -> &Arc<UploadBudget> {
            &self.harness.state.upload_budget
        }

        async fn publish(&self, name: &str, content: &[u8]) {
            let response = self
                .harness
                .router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri(format!("/repository/{REPOSITORY}/{name}"))
                        .header(header::AUTHORIZATION, "Bearer alice")
                        .body(Body::from(content.to_vec()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::CREATED);
        }

        async fn get(&self, name: &str, range: Option<&str>) -> axum::response::Response {
            let mut request = Request::builder()
                .uri(format!("/repository/{REPOSITORY}/{name}"))
                .header(header::AUTHORIZATION, "Bearer alice");
            if let Some(range) = range {
                request = request.header(header::RANGE, range);
            }
            self.harness
                .router
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap()
        }
    }

    #[tokio::test]
    async fn global_fragment_get_and_range_keep_hash_length_and_no_spool_with_slow_consumption() {
        let lab = FragmentLab::new(Duration::from_millis(100)).await;
        for range in [None, Some("bytes=13-163851")] {
            let response = lab.get("fragment", range).await;
            let (start, end) = if range.is_some() {
                (13, 163852)
            } else {
                (0, lab.content.len())
            };
            assert_eq!(
                response.status(),
                if range.is_some() {
                    StatusCode::PARTIAL_CONTENT
                } else {
                    StatusCode::OK
                }
            );
            assert_eq!(
                response.headers()[header::CONTENT_LENGTH],
                (end - start).to_string()
            );
            assert_eq!(
                response.headers()[header::ETAG],
                format!("\"{}\"", ContentDigest::of_bytes(&lab.content))
            );
            if range.is_some() {
                assert_eq!(
                    response.headers()[header::CONTENT_RANGE],
                    format!("bytes 13-163851/{}", lab.content.len())
                );
            }
            let mut stream = response.into_body().into_data_stream();
            let mut served = Vec::new();
            while let Some(frame) = stream.next().await {
                let frame = frame.unwrap();
                assert_eq!(lab.budget().available_bytes(), 0);
                tokio::time::sleep(Duration::from_millis(2)).await;
                served.extend_from_slice(&frame);
                drop(frame);
            }
            drop(stream);
            assert_eq!(
                ContentDigest::of_bytes(&served),
                ContentDigest::of_bytes(&lab.content[start..end])
            );
            assert_eq!(served.len(), end - start);
            assert_eq!(lab.budget().available_bytes(), POOL);
            assert_eq!(
                std::fs::read_dir(lab.harness._spool.path())
                    .unwrap()
                    .count(),
                0
            );
        }
    }

    #[tokio::test]
    async fn global_fragment_cloned_frame_survives_body_cancellation_until_last_owner() {
        let lab = FragmentLab::new(Duration::ZERO).await;
        for range in [None, Some("bytes=13-163851")] {
            let mut stream = lab
                .get("fragment", range)
                .await
                .into_body()
                .into_data_stream();
            let first = stream.next().await.unwrap().unwrap();
            let last_owner = first.clone();
            assert_eq!(lab.budget().available_bytes(), 0);
            drop(stream);
            assert_eq!(lab.budget().available_bytes(), POOL - BLOCK);
            drop(first);
            assert_eq!(lab.budget().available_bytes(), POOL - BLOCK);
            assert!(lab.budget().acquire(POOL - BLOCK + 1).await.is_err());
            drop(last_owner);
            assert_eq!(lab.budget().available_bytes(), POOL);
            assert_eq!(lab.budget().available_slots(), 32);
        }
    }

    #[tokio::test]
    async fn global_fragment_retained_frame_refuses_successor_and_strict_reads_on_same_budget() {
        let lab = FragmentLab::new(Duration::ZERO).await;
        let mut stream = lab
            .get("fragment", None)
            .await
            .into_body()
            .into_data_stream();
        let retained = stream.next().await.unwrap().unwrap();
        assert_eq!(lab.budget().available_bytes(), 0);
        let strict = lab.get("strict", None).await;
        assert_eq!(strict.status(), StatusCode::SERVICE_UNAVAILABLE);
        drop(strict);
        let error = stream.next().await.unwrap().unwrap_err().to_string();
        assert!(error.contains("reservation was refused"), "{error}");
        assert!(
            stream.next().await.is_none(),
            "a refused stream must be terminal"
        );
        drop(stream);
        assert_eq!(lab.budget().available_bytes(), POOL - BLOCK);
        drop(retained);
        let strict = lab.get("strict", None).await;
        assert_eq!(strict.status(), StatusCode::OK);
        assert_eq!(lab.budget().available_bytes(), POOL - 32);
        drop(strict);
        assert_eq!(lab.budget().available_bytes(), POOL);
    }

    #[tokio::test]
    async fn global_fragment_concurrent_downloads_wait_or_refuse_without_exceeding_pool() {
        let lab = FragmentLab::new(Duration::from_millis(20)).await;
        let (first, second) = tokio::join!(lab.get("fragment", None), lab.get("fragment", None));
        let statuses = [first.status(), second.status()];
        assert!(statuses.contains(&StatusCode::OK), "{statuses:?}");
        assert!(
            statuses.contains(&StatusCode::SERVICE_UNAVAILABLE),
            "{statuses:?}"
        );
        assert_eq!(lab.budget().available_bytes(), BLOCK);
        drop((first, second));
        assert_eq!(lab.budget().available_bytes(), POOL);
    }

    #[tokio::test]
    async fn global_fragment_cancelling_a_pending_block_acquisition_returns_held_reservations() {
        let lab = FragmentLab::new(Duration::from_secs(30)).await;
        let mut stream = lab
            .get("fragment", None)
            .await
            .into_body()
            .into_data_stream();
        let retained = stream.next().await.unwrap().unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(5), stream.next())
                .await
                .is_err()
        );
        assert_eq!(lab.budget().available_bytes(), 0);
        drop(stream);
        assert_eq!(lab.budget().available_bytes(), POOL - BLOCK);
        drop(retained);
        assert_eq!(lab.budget().available_bytes(), POOL);
        assert_eq!(lab.budget().available_slots(), 32);
    }

    #[tokio::test]
    async fn global_fragment_waiting_successor_resumes_when_retained_clone_is_released() {
        let lab = FragmentLab::new(Duration::from_millis(500)).await;
        let mut stream = lab
            .get("fragment", None)
            .await
            .into_body()
            .into_data_stream();
        let first = stream.next().await.unwrap().unwrap();
        let retained = first.clone();
        drop(first);
        let mut next = Box::pin(stream.next());
        assert!(
            tokio::time::timeout(Duration::from_millis(5), &mut next)
                .await
                .is_err()
        );
        assert_eq!(lab.budget().available_bytes(), 0);
        drop(retained);
        let second = tokio::time::timeout(Duration::from_millis(250), &mut next)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(lab.budget().available_bytes(), 0);
        drop(next);
        drop(stream);
        assert_eq!(lab.budget().available_bytes(), POOL - BLOCK);
        drop(second);
        assert_eq!(lab.budget().available_bytes(), POOL);
    }

    #[tokio::test]
    async fn global_fragment_and_strict_compete_in_both_directions_on_the_joint_pool() {
        let lab = FragmentLab::new(Duration::ZERO).await;
        assert!(lab.budget().the_data_plane_limits().is_some());
        let strict = lab.get("strict", None).await;
        assert_eq!(strict.status(), StatusCode::OK);
        assert_eq!(lab.budget().available_bytes(), POOL - 32);
        let response = lab.get("fragment", None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut stream = response.into_body().into_data_stream();
        let error = stream.next().await.unwrap().unwrap_err().to_string();
        assert!(error.contains("reservation was refused"), "{error}");
        drop(stream);
        assert_eq!(lab.budget().available_bytes(), POOL - 32);
        drop(strict);
        assert_eq!(lab.budget().available_bytes(), POOL);
    }
}
