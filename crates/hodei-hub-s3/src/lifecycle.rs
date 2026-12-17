//! The lifecycle of what the store writes: the leftovers a failure
//! left, the versions the collector may release, and the blobs it
//! reclaims.
//!
//! The seam has ONE reason to change: what happens to an object that
//! is no longer wanted. The reaper, the conditional delete and the
//! reclaim walk three different clocks -- the age of an abandoned
//! multipart, the version a collector marked, the age of a blob -- but
//! they answer the same family of question ("is this safe to remove,
//! and may I prove it?"), and before the seam they were written next
//! to the write session, where a change of the removal semantics had to
//! be hunted down.
//!
//! What lives here:
//!
//! - the staging reaper: the leftovers that a failure or a killed
//!   process left between the `create` and the publication. It keeps
//!   one promise: **it does not touch a live upload**.
//! - the conditional delete: what the collector may release, and what
//!   it must refuse to touch when the declaration does not accredit the
//!   condition. An unaccredited delete is `NotApplied`, never a
//!   deletion nobody can prove.
//! - the reclaim: the listing and the deletion of the blobs the
//!   collector offers, with the barrier between publishing and
//!   collecting held for the check and the deletion alike.
//!
//! The removal rules consult the policy for what may be sent and what
//! may be believed; they never read the declared matrix themselves.

use std::time::Duration;

use aws_sdk_s3::error::ProvideErrorMetadata;
use hodei_evidence::{ContentDigest, DigestAlgorithm};
use hodei_hub::blob::{BlobError, BlobStore, StagingCleanup, is_a_manifest_sidecar_of};
use hodei_hub::reclaim::{
    BlobReclaim, ConditionalBlob, ConditionalOutcome, Reclaimed, StoredBlob, VersionMarker,
};

use crate::policy::TheAvailability;
use crate::store::{BLOB_PREFIX, S3BlobStore, STAGING_PREFIX, is_a_staging_key, is_not_found};

impl S3BlobStore {
    /// The staging reaper: the leftovers that a failure or a killed
    /// process left between the `create` and the publication, in the S3
    /// bucket. It is the equivalent of the file store's `clean_expired_staging`,
    /// and keeps the same promise: **it does not touch a live upload**.
    ///
    /// Here the liveness test is stronger than the file lock:
    /// a session abandoned without aborting left its `upload_id` in the
    /// store, and what distinguishes it from an in-progress upload is that
    /// nobody writes to it. The date of the last uploaded part is requested
    /// (and that of the `create` itself if there are no parts), and only what carries
    /// more than `max_age` without a new byte is a leftover: it is aborted. The
    /// abort is the only deletion (a half-done multipart is not an
    /// object, and its parts are not listed as such; there is nothing
    /// that `list_blobs` can see and the collector can reclaim).
    ///
    /// An isolated failure while aborting is **not** a failure of the reaping: it is
    /// counted and the pass continues, as in the directory, because what
    /// could not be deleted today is retried at tomorrow's
    /// startup. And an `upload_id` without a usable date is not touched either: without a
    /// clock there is no age of majority, and deleting blindly is worse than
    /// leaving it.
    pub async fn clean_staging(&self, max_age: Duration) -> Result<StagingCleanup, BlobError> {
        let mut cleanup = StagingCleanup::default();
        let mut key_marker: Option<String> = None;
        let mut upload_marker: Option<String> = None;
        loop {
            let mut request = self
                .client
                .list_multipart_uploads()
                .bucket(&self.config.bucket)
                .prefix(format!("{STAGING_PREFIX}/"))
                .max_uploads(1000);
            if let Some(marker) = &key_marker {
                request = request.key_marker(marker);
            }
            if let Some(marker) = &upload_marker {
                request = request.upload_id_marker(marker);
            }
            let page = request
                .send()
                .await
                .map_err(|error| Self::unavailable("list the staging uploads", error))?;
            for upload in page.uploads() {
                let (Some(key), Some(upload_id)) = (upload.key(), upload.upload_id()) else {
                    continue;
                };
                // The key must belong to this store: `staging/<pid>-…`.
                // Anything else under the prefix is not ours and
                // is not touched (the same rule as `list_blobs` with keys).
                if !is_a_staging_key(key) {
                    continue;
                }
                // The age may not be obtainable (a server 500,
                // an upload that closes just while we look at it).
                // The reaping's promise is that an isolated failure does **not**
                // abort the pass: it is counted, like the abort that fails,
                // and the next upload is processed. Losing an old
                // upload today is an inconvenience; not reaping anything because a
                // `ListParts` had a bad day would be disobeying the
                // contract of this function.
                let age = match self
                    .the_age_of_the_upload(key, upload_id, upload.initiated())
                    .await
                {
                    Ok(age) => age,
                    Err(error) => {
                        cleanup.failed.push((key.to_string(), error.to_string()));
                        continue;
                    }
                };
                let Some(age) = age else { continue };
                if age < max_age {
                    // Too young to be a leftover: someone may be
                    // writing to it right now.
                    cleanup.alive += 1;
                    continue;
                }
                match self
                    .client
                    .abort_multipart_upload()
                    .bucket(&self.config.bucket)
                    .key(key)
                    .upload_id(upload_id)
                    .send()
                    .await
                {
                    Ok(_) => {
                        cleanup.removed += 1;
                        self.counters.the_aborted();
                    }
                    // The upload went away between the listing and the abort:
                    // someone (the owner, or the Drop of its session) closed
                    // it. It is not a failure, and it is not counted.
                    Err(error) if is_not_found(&error) => {}
                    Err(error) => cleanup.failed.push((key.to_string(), error.to_string())),
                }
            }
            if page.is_truncated() != Some(true) {
                break;
            }
            key_marker = page.next_key_marker.map(|value| value.to_string());
            upload_marker = page.next_upload_id_marker.map(|value| value.to_string());
            if key_marker.is_none() {
                break;
            }
        }
        // The staging objects that remained between the complete and the
        // copy of an interrupted publication: a normal object under
        // the prefix, already without upload_id, that nobody lists as a blob and that
        // nobody will ever read. Its date is `Last-Modified`.
        let mut token: Option<String> = None;
        loop {
            let mut request = self
                .client
                .list_objects_v2()
                .bucket(&self.config.bucket)
                .prefix(format!("{STAGING_PREFIX}/"))
                .max_keys(1000);
            if let Some(token) = &token {
                request = request.continuation_token(token.clone());
            }
            let page = request
                .send()
                .await
                .map_err(|error| Self::unavailable("list the staging objects", error))?;
            for object in page.contents() {
                let (Some(key), Some(age)) = (object.key(), Self::age_of(object.last_modified()))
                else {
                    continue;
                };
                if !is_a_staging_key(key) || age < max_age {
                    continue;
                }
                match self
                    .client
                    .delete_object()
                    .bucket(&self.config.bucket)
                    .key(key)
                    .send()
                    .await
                {
                    Ok(_) => cleanup.removed += 1,
                    Err(error) if is_not_found(&error) => {}
                    Err(error) => cleanup.failed.push((key.to_string(), error.to_string())),
                }
            }
            if page.is_truncated() != Some(true) {
                break;
            }
            token = page.next_continuation_token.map(|value| value.to_string());
            if token.is_none() {
                break;
            }
        }
        // The DIRECT uploads of a profile that accredits them
        // live on blob keys, outside the staging prefix: a session that
        // died between the first part and the complete leaves its parts
        // under `blobs/`, invisible to `list_blobs` (an incomplete
        // multipart is not an object) but paid for. The same promise, the
        // same age logic: a live upload is not touched, an upload whose
        // last byte is older than `max_age` is aborted. Under a profile
        // that does not accredit the direct route there is nothing to
        // look for -- the store never created one -- and the bucket is
        // not even listed. The sweep is gated to the profile the store
        // runs NOW: a deployment that switches `profile` leaves the
        // direct orphans of the previous profile under `blobs/` that this
        // instance no longer looks at -- paid parts until the bucket's
        // lifecycle collects them, never a corruption (an incomplete
        // multipart's parts are not objects).
        if self.policy.the_conditional_complete().travels() {
            let mut key_marker: Option<String> = None;
            let mut upload_marker: Option<String> = None;
            loop {
                let mut request = self
                    .client
                    .list_multipart_uploads()
                    .bucket(&self.config.bucket)
                    .prefix(format!("{BLOB_PREFIX}/"))
                    .max_uploads(1000);
                if let Some(marker) = &key_marker {
                    request = request.key_marker(marker);
                }
                if let Some(marker) = &upload_marker {
                    request = request.upload_id_marker(marker);
                }
                let page = request
                    .send()
                    .await
                    .map_err(|error| Self::unavailable("list the direct uploads", error))?;
                for upload in page.uploads() {
                    let (Some(key), Some(upload_id)) = (upload.key(), upload.upload_id()) else {
                        continue;
                    };
                    // Only keys of this store's blob space: a foreign
                    // upload under the prefix is not touched.
                    if Self::digest_of_key(key).is_none() {
                        continue;
                    }
                    let age = match self
                        .the_age_of_the_upload(key, upload_id, upload.initiated())
                        .await
                    {
                        Ok(age) => age,
                        Err(error) => {
                            cleanup.failed.push((key.to_string(), error.to_string()));
                            continue;
                        }
                    };
                    let Some(age) = age else { continue };
                    if age < max_age {
                        cleanup.alive += 1;
                        continue;
                    }
                    match self
                        .client
                        .abort_multipart_upload()
                        .bucket(&self.config.bucket)
                        .key(key)
                        .upload_id(upload_id)
                        .send()
                        .await
                    {
                        Ok(_) => {
                            cleanup.removed += 1;
                            self.counters.the_aborted();
                        }
                        Err(error) if is_not_found(&error) => {}
                        Err(error) => cleanup.failed.push((key.to_string(), error.to_string())),
                    }
                }
                if page.is_truncated() != Some(true) {
                    break;
                }
                key_marker = page.next_key_marker.map(|value| value.to_string());
                upload_marker = page.next_upload_id_marker.map(|value| value.to_string());
                if key_marker.is_none() {
                    break;
                }
            }
        }
        Ok(cleanup)
    }

    /// The age of an upload: the most recent between its creation and its
    /// last part. A live session updates the clock with every
    /// `upload_part`, and therefore an upload that is hours old from `create` but
    /// minutes old from its last part is not a leftover.
    async fn the_age_of_the_upload(
        &self,
        key: &str,
        upload_id: &str,
        initiated: Option<&aws_smithy_types::DateTime>,
    ) -> Result<Option<Duration>, BlobError> {
        let mut ages: Vec<Duration> = Self::age_of(initiated).into_iter().collect();
        let mut part_marker: Option<String> = None;
        loop {
            let mut request = self
                .client
                .list_parts()
                .bucket(&self.config.bucket)
                .key(key)
                .upload_id(upload_id)
                .max_parts(1000);
            if let Some(marker) = &part_marker {
                request = request.part_number_marker(marker.clone());
            }
            let page = match request.send().await {
                Ok(page) => page,
                // The upload closed between the listing and the query:
                // it no longer exists, it is not a leftover to reap.
                Err(error) if is_not_found(&error) => return Ok(Some(Duration::ZERO)),
                Err(error) => {
                    return Err(Self::unavailable(
                        "list the parts of a staging upload",
                        error,
                    ));
                }
            };
            ages.extend(
                page.parts()
                    .iter()
                    .filter_map(|part| Self::age_of(part.last_modified())),
            );
            if page.is_truncated() != Some(true) {
                break;
            }
            part_marker = page.next_part_number_marker.map(|value| value.to_string());
            if part_marker.is_none() {
                break;
            }
        }
        // Without any usable date, no decision is made: unknown age is not
        // age of majority.
        Ok(ages.into_iter().min())
    }

    /// Removes every manifest sidecar of a digest (HSP-510): the
    /// legacy slot and all its hash-named tables -- standing,
    /// superseded and never-anchored alike -- symmetric to the file
    /// store's sweep. Called only when the content itself is being
    /// reclaimed (or is already gone), under the gate the reclaim
    /// already holds: versions are kept while their blob lives, and
    /// die with it -- there is no separate sweeper of live versions.
    ///
    /// Best effort, like the legacy removal it replaces: a failed
    /// listing or an isolated removal failure is not a failure of
    /// the reclaim (the blob is gone, the verdict stands; an orphan
    /// sidecar is fail-closed), and the next pass -- the `Gone`
    /// route sweeps again -- retries. Only keys the shared predicate
    /// names as this digest's sidecars are removed
    /// ([`is_a_manifest_sidecar_of`]); the prefix listing also
    /// brings look-alikes that are not this digest's evidence.
    async fn remove_the_sidecars_of(&self, digest: &ContentDigest) {
        let mut token: Option<String> = None;
        loop {
            let mut request = self
                .client
                .list_objects_v2()
                .bucket(&self.config.bucket)
                .prefix(format!("manifests/{}", digest.value))
                .max_keys(1000);
            if let Some(token) = &token {
                request = request.continuation_token(token.clone());
            }
            let Ok(page) = request.send().await else {
                return;
            };
            for object in page.contents() {
                let Some(key) = object.key() else { continue };
                if !is_a_manifest_sidecar_of(key, digest) {
                    continue;
                }
                let _ = self.remove_sidecar(key).await;
            }
            if page.is_truncated() != Some(true) {
                break;
            }
            token = page.next_continuation_token.map(|value| value.to_string());
            if token.is_none() {
                break;
            }
        }
    }
}

/// Whether the service error is the `If-Match` precondition (412): the
/// current version is not the one the collector marked.
fn is_conditional_mismatch(error: &aws_sdk_s3::error::SdkError<impl ProvideErrorMetadata>) -> bool {
    match ProvideErrorMetadata::code(error) {
        Some("PreconditionFailed") => true,
        // The concurrent-writer conflict of the conditional family
        // (AWS documents it for writes; a marker that lost the race is
        // `NotApplied`, never released).
        Some("Conflict") => true,
        // S3 also returns 412 as a pure `If-Match` depending on the endpoint.
        Some(status) => status.contains("Precondition"),
        None => false,
    }
}

#[async_trait::async_trait]
impl ConditionalBlob for S3BlobStore {
    /// The DECLARED verdict, not an assumption. The collector's ladder
    /// (conditional / quarantine / refuse) walks from here: a profile
    /// whose matrix does not accredit `If-Match` on DELETE is answered
    /// `false`, and the pass limits itself instead of releasing a key
    /// it cannot prove untouched. The old unconditional `true` was the
    /// silent degradation: a backend that accepts and ignores the
    /// condition deletes the unmarked version and is told `Applied`.
    fn supports_conditional_delete(&self) -> bool {
        self.policy.the_conditional_delete().is_available()
    }

    fn quarantine_key_of(&self, digest: &ContentDigest, run_id: &str) -> String {
        format!("quarantine/{run_id}/{}", digest.value)
    }

    async fn head_marker(
        &self,
        digest: &ContentDigest,
    ) -> Result<Option<VersionMarker>, BlobError> {
        // The marker is the ETag a condition is built on: without the
        // declaration of a version marker there is no mark, and the
        // collector is told so instead of conditioning on a guess.
        if let TheAvailability::Unavailable { reason } = self.policy.the_version_marker() {
            return Err(Self::unavailable(
                "look up the blob version",
                format!("{reason}; the collector cannot condition on it"),
            ));
        }
        let key = self.the_key_of(digest);
        match self
            .client
            .head_object()
            .bucket(&self.config.bucket)
            .key(&key)
            .send()
            .await
        {
            Ok(head) => {
                let Some(marker) = head.e_tag().map(|etag| etag.to_string()) else {
                    return Err(Self::unavailable(
                        "look up the blob version",
                        "the object store served no ETag to condition on",
                    ));
                };
                Ok(Some(VersionMarker {
                    key,
                    marker,
                    length: head.content_length.unwrap_or(0).max(0) as u64,
                }))
            }
            Err(error) if is_not_found(&error) => Ok(None),
            Err(error) => Err(Self::unavailable("look up the blob version", error)),
        }
    }

    async fn delete_if_untouched(
        &self,
        digest: &ContentDigest,
        marker: &VersionMarker,
    ) -> Result<ConditionalOutcome, BlobError> {
        // Defense in depth: the collector's ladder already asks
        // `supports_conditional_delete` before walking this path, and
        // an unaccredited profile must not delete even if a caller
        // bypasses the ladder. The key stays; the pass reports
        // `NotApplied` and the profile is reconciled or limited.
        if !self.policy.the_conditional_delete().is_available() {
            return Ok(ConditionalOutcome::NotApplied);
        }
        let key = self.the_key_of(digest);
        // The same gate `delete_if_older_than` takes: the
        // conditional delete and its sidecar sweep happen under the
        // barrier the reclaim already holds, so no publication of
        // this digest's evidence races the sweep.
        let wait_started = std::time::Instant::now();
        let _barrier = self.gate.lock().await;
        self.counters.the_gate_waited(wait_started.elapsed());
        match self
            .client
            .delete_object()
            .bucket(&self.config.bucket)
            .key(&key)
            .set_if_match(Some(marker.marker.clone()))
            .send()
            .await
        {
            Ok(_) => {
                // Every sidecar dies with its content (HSP-510):
                // the standing table, superseded reseals and the
                // legacy slot are collected here, under the gate
                // already held -- the same sweep
                // `delete_if_older_than` runs, so the fenced pass
                // that collects through this route leaves no orphan
                // evidence. Best effort, as there: an isolated
                // failure does not fail the reclaim, and the next
                // (`Gone`) pass sweeps again.
                self.remove_the_sidecars_of(digest).await;
                Ok(ConditionalOutcome::Applied {
                    length: marker.length,
                })
            }
            Err(error) if is_not_found(&error) => {
                // Already gone: sweep its orphan sidecars too,
                // still under the gate, as `delete_if_older_than`
                // does on its `Gone` route.
                self.remove_the_sidecars_of(digest).await;
                Ok(ConditionalOutcome::Gone)
            }
            Err(error) if is_conditional_mismatch(&error) => Ok(ConditionalOutcome::NotApplied),
            Err(error) => Err(Self::unavailable("delete the blob conditionally", error)),
        }
    }

    async fn quarantine_if_untouched(
        &self,
        digest: &ContentDigest,
        marker: &VersionMarker,
        quarantine_key: &str,
    ) -> Result<ConditionalOutcome, BlobError> {
        if marker.marker.is_empty() {
            return Err(Self::unavailable(
                "quarantine the blob version",
                "the marked version has no ETag to condition on",
            ));
        }
        let source = self.the_key_of(digest);
        // The two-step quarantine is built on two conditions: the
        // source's version (`copy-source-if-match`) and the release
        // (`If-Match`). Where either is not accredited, the steps
        // cannot prove what they claim: the original key is NOT
        // released, the current bytes are preserved under the
        // quarantine name as best effort, and the honest verdict is
        // `NotApplied` -- the pass forbids the key's reuse until the
        // profile is reconciled or accredited.
        let the_source_travels = self.policy.the_conditional_copy_source().travels();
        let the_delete_is_available = self.policy.the_conditional_delete().is_available();
        if !the_source_travels || !the_delete_is_available {
            let preserved = self
                .client
                .copy_object()
                .bucket(&self.config.bucket)
                .copy_source(format!("{}/{}", self.config.bucket, source))
                .key(quarantine_key)
                .send()
                .await;
            match preserved {
                Ok(_) => Ok(ConditionalOutcome::NotApplied),
                Err(error) if is_not_found(&error) => Ok(ConditionalOutcome::NotApplied),
                Err(error) => Err(Self::unavailable("preserve the blob version", error)),
            }
        } else {
            // Step 1: COPY conditional on the marked version. A 412 here
            // means that the original key is NOT what the pass saw:
            // nothing is touched. A 404 means it is no longer there.
            let copied = self
                .client
                .copy_object()
                .bucket(&self.config.bucket)
                .copy_source(format!("{}/{}", self.config.bucket, source))
                .set_copy_source_if_match(Some(marker.marker.clone()))
                .key(quarantine_key)
                .send()
                .await;
            match copied {
                Ok(_) => {}
                Err(error) if is_conditional_mismatch(&error) => {
                    return Ok(ConditionalOutcome::NotApplied);
                }
                Err(error) if is_not_found(&error) => {
                    return Ok(ConditionalOutcome::Gone);
                }
                Err(error) => {
                    return Err(Self::unavailable("quarantine the marked version", error));
                }
            }
            // Step 2: DELETE conditional on the same ETag. If between the copy
            // and the delete someone rewrote the key, the delete fails with
            // 412 and the quarantine remains as an exact copy of the marked
            // version: reconcilable, never lost.
            match self
                .client
                .delete_object()
                .bucket(&self.config.bucket)
                .key(&source)
                .set_if_match(Some(marker.marker.clone()))
                .send()
                .await
            {
                Ok(_) => Ok(ConditionalOutcome::Applied {
                    length: marker.length,
                }),
                Err(error) if is_not_found(&error) => Ok(ConditionalOutcome::Gone),
                Err(error) if is_conditional_mismatch(&error) => Ok(ConditionalOutcome::NotApplied),
                Err(error) => Err(Self::unavailable("release the quarantined key", error)),
            }
        }
    }
}

#[async_trait::async_trait]
impl BlobReclaim for S3BlobStore {
    async fn list_blobs(&self) -> Result<Vec<StoredBlob>, BlobError> {
        let mut blobs = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut request = self
                .client
                .list_objects_v2()
                .bucket(&self.config.bucket)
                .prefix(format!("{BLOB_PREFIX}/"))
                .max_keys(1000);
            if let Some(token) = &token {
                request = request.continuation_token(token);
            }
            let page = request
                .send()
                .await
                .map_err(|error| Self::unavailable("list the blobs", error))?;
            for object in page.contents() {
                // What has no blob shape of this store is not of
                // this store: it is not listed and, therefore, not deleted.
                let Some(key) = object.key() else { continue };
                let Some(digest) = Self::digest_of_key(key) else {
                    continue;
                };
                // Without a date there is no age, and without age nothing is decided:
                // an object without Last-Modified is not offered to the collector.
                let Some(age) = Self::age_of(object.last_modified()) else {
                    continue;
                };
                blobs.push(StoredBlob {
                    digest,
                    length: object.size.unwrap_or(0).max(0) as u64,
                    age,
                });
            }
            if page.is_truncated() == Some(true) {
                token = page.next_continuation_token.map(|t| t.to_string());
                if token.is_none() {
                    break;
                }
            } else {
                break;
            }
        }
        Ok(blobs)
    }

    async fn delete_if_older_than(
        &self,
        digest: &ContentDigest,
        grace: Duration,
    ) -> Result<Reclaimed, BlobError> {
        if digest.algorithm != DigestAlgorithm::Sha256 || digest.value.len() != 64 {
            return Err(BlobError::UnsupportedAlgorithm(
                digest.algorithm.to_string(),
            ));
        }
        let key = self.the_key_of(digest);
        // The collector's own passage through the barrier is counted
        // with its wait.
        let wait_started = std::time::Instant::now();
        let _barrier = self.gate.lock().await;
        self.counters.the_gate_waited(wait_started.elapsed());
        let head = match self
            .client
            .head_object()
            .bucket(&self.config.bucket)
            .key(&key)
            .send()
            .await
        {
            Ok(head) => head,
            Err(error) if is_not_found(&error) => {
                // Already gone (a previous pass reclaimed it, or it
                // never landed): its sidecars are orphans now, so the
                // sweep runs here too -- still under the gate already
                // taken above -- and collects whatever an earlier
                // pass left behind.
                self.remove_the_sidecars_of(digest).await;
                return Ok(Reclaimed::Gone);
            }
            Err(error) => return Err(Self::unavailable("look up the blob", error)),
        };
        // The age is checked with the barrier held: what is checked here
        // remains true when it is deleted below.
        let Some(age) = Self::age_of(head.last_modified()) else {
            return Err(Self::unavailable(
                "check the blob age",
                "the object store served no last-modified",
            ));
        };
        if age < grace {
            return Ok(Reclaimed::Fresh);
        }
        let length = head.content_length.unwrap_or(0).max(0) as u64;
        match self
            .client
            .delete_object()
            .bucket(&self.config.bucket)
            .key(&key)
            .send()
            .await
        {
            Ok(_) => {
                // Every sidecar dies with its content: the standing
                // table, superseded reseals and the legacy slot are
                // kept while the blob lives and collected here, under
                // the gate already held. An isolated failure is NOT
                // a failure of the reclaim -- the blob is gone, the
                // verdict stands --: an orphan sidecar is fail-closed
                // (evidence without content refuses, and content
                // without evidence takes the strict route),
                // `remove_sidecar` stays available for
                // reconciliation, and the next (`Gone`) pass sweeps
                // again.
                self.remove_the_sidecars_of(digest).await;
                Ok(Reclaimed::Deleted { length })
            }
            Err(error) if is_not_found(&error) => {
                self.remove_the_sidecars_of(digest).await;
                Ok(Reclaimed::Gone)
            }
            Err(error) => Err(Self::unavailable("delete the blob", error)),
        }
    }
}
