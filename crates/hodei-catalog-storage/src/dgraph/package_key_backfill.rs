//! Resumable, idempotent backfill of canonical `package_key` predicates on
//! legacy `CatalogAsset` and `CatalogVersion` nodes (HSP-345).
//!
//! HSP-344 rooted package-scoped queries (`deletion_query_lines`,
//! `the_package_versions`, `the_other_assets_of_package`, `the_asset_window`)
//! on `hodei.catalog.{asset,version}.package_key`. Existing Dgraph stores
//! upgraded from pre-HSP-344 releases carry `CatalogAsset` and
//! `CatalogVersion` nodes without that predicate; leaving them unmigrated
//! would make them invisible to package operations and cause orphan versions
//! or missed sibling assets.
//!
//! This module runs automatically from [`DgraphCatalogStore::open`] (at O(1)
//! RPC cost when no legacy rows remain) and is also exposed publicly so
//! operators or tests can drive bounded batches and resume cleanly after any
//! partial failure or interruption.

use std::fmt::Write as _;

use hodei_catalog::CatalogError;
use hodei_graph_client::{
    GraphClientError, GraphMutationBlock, GraphMutationPort, GraphUpsertTransaction, dql_string,
    retry_transient,
};

use super::{ASSET_TYPE, DgraphCatalogStore, VERSION_TYPE, WRITE_ATTEMPTS, package_key};

/// Default batch size for each paginated `package_key` backfill commit.
pub const PACKAGE_KEY_BACKFILL_BATCH_SIZE: usize = 256;

/// Summary of one `package_key` backfill pass over legacy catalog nodes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PackageKeyBackfillReport {
    /// Legacy `CatalogAsset` nodes populated with `hodei.catalog.asset.package_key`.
    pub assets_updated: usize,
    /// Legacy `CatalogVersion` nodes populated with `hodei.catalog.version.package_key`.
    pub versions_updated: usize,
    /// Number of committed mutation batches executed during the pass.
    pub batches: usize,
    /// `true` when the pass stopped early because a `max_batches` budget was
    /// reached before observing empty pages; `false` when the pass ran to
    /// completion.
    pub more_remaining: bool,
}

impl PackageKeyBackfillReport {
    /// Total number of legacy nodes updated across both assets and versions.
    pub const fn total_updated(&self) -> usize {
        self.assets_updated + self.versions_updated
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackfillKind {
    Asset,
    Version,
}

impl BackfillKind {
    const fn dgraph_type(self) -> &'static str {
        match self {
            Self::Asset => ASSET_TYPE,
            Self::Version => VERSION_TYPE,
        }
    }

    const fn kind_label(self) -> &'static str {
        match self {
            Self::Asset => "asset",
            Self::Version => "version",
        }
    }

    const fn account_pred(self) -> &'static str {
        match self {
            Self::Asset => "hodei.catalog.asset.account",
            Self::Version => "hodei.catalog.version.account",
        }
    }

    const fn repository_pred(self) -> &'static str {
        match self {
            Self::Asset => "hodei.catalog.asset.repository",
            Self::Version => "hodei.catalog.version.repository",
        }
    }

    const fn package_name_pred(self) -> &'static str {
        match self {
            Self::Asset => "hodei.catalog.asset.package_name",
            Self::Version => "hodei.catalog.version.package_name",
        }
    }

    const fn package_key_pred(self) -> &'static str {
        match self {
            Self::Asset => "hodei.catalog.asset.package_key",
            Self::Version => "hodei.catalog.version.package_key",
        }
    }

    const fn var_prefix(self) -> &'static str {
        match self {
            Self::Asset => "a",
            Self::Version => "v",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LegacyPackageNode {
    uid: String,
    uid_num: u64,
    account: String,
    repository: String,
    package_name: String,
    computed_package_key: String,
}

/// Parses a Dgraph hexadecimal UID (e.g. `"0x1a"`). Rejects `0x0`, missing
/// prefix, non-hex characters and overflow so UIDs interpolated into DQL are
/// strictly canonical and injection-free.
fn parse_dgraph_uid(raw: &str) -> Option<u64> {
    let hex = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X"))?;
    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let parsed = u64::from_str_radix(hex, 16).ok()?;
    (parsed > 0).then_some(parsed)
}

fn required_non_empty_field(
    kind: BackfillKind,
    uid: &str,
    node: &serde_json::Value,
    predicate: &'static str,
) -> Result<String, CatalogError> {
    let value = node
        .get(predicate)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            CatalogError::corrupt(
                kind.kind_label(),
                uid.to_owned(),
                format!(
                    "legacy {} node {uid} is missing required predicate '{predicate}' for package_key backfill",
                    kind.kind_label()
                ),
            )
        })?;
    if value.trim().is_empty() {
        return Err(CatalogError::corrupt(
            kind.kind_label(),
            uid.to_owned(),
            format!(
                "legacy {} node {uid} has blank predicate '{predicate}' for package_key backfill",
                kind.kind_label()
            ),
        ));
    }
    Ok(value.to_owned())
}

fn parse_legacy_node(
    kind: BackfillKind,
    node: &serde_json::Value,
) -> Result<LegacyPackageNode, CatalogError> {
    let raw_uid = node
        .get("uid")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            CatalogError::corrupt(
                kind.kind_label(),
                "missing-uid",
                format!(
                    "legacy {} node carries no 'uid' for package_key backfill",
                    kind.kind_label()
                ),
            )
        })?;
    let uid_num = parse_dgraph_uid(raw_uid).ok_or_else(|| {
        CatalogError::corrupt(
            kind.kind_label(),
            raw_uid.to_owned(),
            format!(
                "legacy {} node carries invalid Dgraph uid '{raw_uid}' for package_key backfill",
                kind.kind_label()
            ),
        )
    })?;
    let uid = format!("0x{uid_num:x}");
    let account = required_non_empty_field(kind, &uid, node, kind.account_pred())?;
    let repository = required_non_empty_field(kind, &uid, node, kind.repository_pred())?;
    let package_name = required_non_empty_field(kind, &uid, node, kind.package_name_pred())?;
    let computed_package_key = package_key(&account, &repository, &package_name);
    Ok(LegacyPackageNode {
        uid,
        uid_num,
        account,
        repository,
        package_name,
        computed_package_key,
    })
}

fn parse_legacy_page(
    kind: BackfillKind,
    nodes: &[serde_json::Value],
    prev_cursor: u64,
) -> Result<(Vec<LegacyPackageNode>, u64), CatalogError> {
    let mut parsed = Vec::with_capacity(nodes.len());
    let mut max_uid = prev_cursor;
    for node in nodes {
        let item = parse_legacy_node(kind, node)?;
        if item.uid_num > max_uid {
            max_uid = item.uid_num;
        }
        parsed.push(item);
    }
    if !parsed.is_empty() && max_uid <= prev_cursor {
        return Err(CatalogError::corrupt(
            kind.kind_label(),
            format!("0x{prev_cursor:x}"),
            format!(
                "package_key backfill cursor failed to advance past 0x{prev_cursor:x} for {}",
                kind.dgraph_type()
            ),
        ));
    }
    Ok((parsed, max_uid))
}

/// Builds the paginated DQL query for legacy nodes missing `package_key`.
///
/// When both `include_assets` and `include_versions` are true (the initial
/// call), a single DQL round-trip checks both types so already-migrated stores
/// pay O(1) RPC cost with zero mutations.
fn build_backfill_page_query(
    include_assets: bool,
    after_asset: u64,
    include_versions: bool,
    after_version: u64,
    batch_size: usize,
) -> String {
    let mut query = String::from("{\n");
    if include_assets {
        let _ = writeln!(
            query,
            "  assets(func: type({ty}), first: {batch_size}, after: 0x{after_asset:x}) \
             @filter(NOT has({pkg_key})) {{ uid {acc} {repo} {pkg} }}",
            ty = BackfillKind::Asset.dgraph_type(),
            pkg_key = BackfillKind::Asset.package_key_pred(),
            acc = BackfillKind::Asset.account_pred(),
            repo = BackfillKind::Asset.repository_pred(),
            pkg = BackfillKind::Asset.package_name_pred(),
        );
    }
    if include_versions {
        let _ = writeln!(
            query,
            "  versions(func: type({ty}), first: {batch_size}, after: 0x{after_version:x}) \
             @filter(NOT has({pkg_key})) {{ uid {acc} {repo} {pkg} }}",
            ty = BackfillKind::Version.dgraph_type(),
            pkg_key = BackfillKind::Version.package_key_pred(),
            acc = BackfillKind::Version.account_pred(),
            repo = BackfillKind::Version.repository_pred(),
            pkg = BackfillKind::Version.package_name_pred(),
        );
    }
    query.push('}');
    query
}

/// Builds an atomic conditional upsert for one batch of legacy nodes.
///
/// Each node is re-bound by UID under `@filter(type(...) AND NOT has(package_key)
/// AND eq(account, ...) AND eq(repository, ...) AND eq(package_name, ...))` and
/// paired with its own conditional mutation block (`eq(len(var), 1)`):
/// - a node deleted concurrently yields an empty variable and its conditional
///   block is skipped (no ghost UID allocated and no predicate resurrected);
/// - a node already migrated or rewritten concurrently yields an empty variable
///   and its conditional block is skipped (never overwrites newer state);
/// - all surviving legacy nodes in the batch receive their exact `package_key`
///   in one committed transaction.
fn build_backfill_upsert(
    assets: &[LegacyPackageNode],
    versions: &[LegacyPackageNode],
) -> GraphUpsertTransaction {
    let mut query = String::from("{\n");
    let mut blocks = Vec::with_capacity(assets.len() + versions.len());

    let mut append_kind = |kind: BackfillKind, items: &[LegacyPackageNode], result_block: &str| {
        if items.is_empty() {
            return;
        }
        let mut var_names = Vec::with_capacity(items.len());
        for (idx, item) in items.iter().enumerate() {
            let var = format!("{}{idx}", kind.var_prefix());
            let _ = writeln!(
                query,
                "  {var} as var(func: uid({uid})) @filter(type({ty}) AND NOT has({pkg_key}) \
                 AND eq({acc}, {acc_val}) AND eq({repo}, {repo_val}) AND eq({pkg}, {pkg_val}))",
                uid = item.uid,
                ty = kind.dgraph_type(),
                pkg_key = kind.package_key_pred(),
                acc = kind.account_pred(),
                acc_val = dql_string(&item.account),
                repo = kind.repository_pred(),
                repo_val = dql_string(&item.repository),
                pkg = kind.package_name_pred(),
                pkg_val = dql_string(&item.package_name),
            );
            blocks.push(GraphMutationBlock::set_if(
                format!("eq(len({var}), 1)"),
                format!(
                    "uid({var}) <{pkg_key}> {pkg_key_val} .\n",
                    pkg_key = kind.package_key_pred(),
                    pkg_key_val = dql_string(&item.computed_package_key),
                ),
            ));
            var_names.push(var);
        }
        let _ = writeln!(
            query,
            "  {result_block}(func: uid({vars})) {{ uid }}",
            vars = var_names.join(", "),
        );
    };

    append_kind(BackfillKind::Asset, assets, "applied_assets");
    append_kind(BackfillKind::Version, versions, "applied_versions");
    query.push('}');

    GraphUpsertTransaction {
        query,
        blocks,
        commit_now: true,
    }
}

fn array_len(json: &serde_json::Value, key: &str) -> usize {
    json.get(key)
        .and_then(serde_json::Value::as_array)
        .map_or(0, Vec::len)
}

impl DgraphCatalogStore {
    /// Backfills `hodei.catalog.{asset,version}.package_key` on any legacy
    /// `CatalogAsset` and `CatalogVersion` nodes using the default batch size
    /// ([`PACKAGE_KEY_BACKFILL_BATCH_SIZE`]).
    ///
    /// Additive, idempotent and resumable: when no legacy rows remain, it
    /// completes in a single read-only DQL query with zero mutations.
    pub async fn backfill_package_keys(&self) -> Result<PackageKeyBackfillReport, CatalogError> {
        self.backfill_package_keys_with_batch(PACKAGE_KEY_BACKFILL_BATCH_SIZE)
            .await
    }

    /// Backfills legacy `package_key` predicates using an explicit `batch_size`
    /// per committed page until no legacy nodes remain.
    pub async fn backfill_package_keys_with_batch(
        &self,
        batch_size: usize,
    ) -> Result<PackageKeyBackfillReport, CatalogError> {
        self.backfill_package_keys_bounded(batch_size, None).await
    }

    /// Backfills legacy `package_key` predicates in UID-paginated batches of up
    /// to `batch_size` assets and `batch_size` versions per commit, optionally
    /// stopping after `max_batches` committed batches so callers can step or
    /// resume incrementally.
    pub async fn backfill_package_keys_bounded(
        &self,
        batch_size: usize,
        max_batches: Option<usize>,
    ) -> Result<PackageKeyBackfillReport, CatalogError> {
        self.backfill_package_keys_with_before_commit_hook(batch_size, max_batches, |_| async {})
            .await
    }

    /// Internal test hook that runs `before_commit(batch_index)` after each
    /// legacy page read and right before committing that batch's conditional
    /// upsert, enabling deterministic concurrency tests against real Dgraph.
    #[doc(hidden)]
    pub async fn backfill_package_keys_with_before_commit_hook<F, Fut>(
        &self,
        batch_size: usize,
        max_batches: Option<usize>,
        mut before_commit: F,
    ) -> Result<PackageKeyBackfillReport, CatalogError>
    where
        F: FnMut(usize) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        if batch_size == 0 {
            return Err(CatalogError::invalid(
                "package_key backfill batch_size must be at least 1",
            ));
        }

        let mut report = PackageKeyBackfillReport::default();
        let mut after_asset: u64 = 0;
        let mut after_version: u64 = 0;
        let mut assets_done = false;
        let mut versions_done = false;

        while !assets_done || !versions_done {
            if max_batches.is_some_and(|limit| report.batches >= limit) {
                report.more_remaining = true;
                return Ok(report);
            }

            let query = build_backfill_page_query(
                !assets_done,
                after_asset,
                !versions_done,
                after_version,
                batch_size,
            );
            let response = retry_transient(|| self.client.execute_dql(&query))
                .await
                .map_err(|error| {
                    CatalogError::unavailable(format!("package_key backfill query failed: {error}"))
                })?;

            let raw_assets = if assets_done {
                &[][..]
            } else {
                response
                    .json
                    .get("assets")
                    .and_then(serde_json::Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default()
            };
            let raw_versions = if versions_done {
                &[][..]
            } else {
                response
                    .json
                    .get("versions")
                    .and_then(serde_json::Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default()
            };

            if raw_assets.is_empty() {
                assets_done = true;
            }
            if raw_versions.is_empty() {
                versions_done = true;
            }
            if raw_assets.is_empty() && raw_versions.is_empty() {
                break;
            }

            let (assets, next_asset_cursor) =
                parse_legacy_page(BackfillKind::Asset, raw_assets, after_asset)?;
            let (versions, next_version_cursor) =
                parse_legacy_page(BackfillKind::Version, raw_versions, after_version)?;

            before_commit(report.batches).await;

            let (applied_assets, applied_versions) =
                self.commit_backfill_batch(&assets, &versions).await?;

            report.assets_updated = report.assets_updated.saturating_add(applied_assets);
            report.versions_updated = report.versions_updated.saturating_add(applied_versions);
            report.batches = report.batches.saturating_add(1);

            after_asset = next_asset_cursor;
            after_version = next_version_cursor;
        }

        report.more_remaining = false;
        Ok(report)
    }

    async fn commit_backfill_batch(
        &self,
        assets: &[LegacyPackageNode],
        versions: &[LegacyPackageNode],
    ) -> Result<(usize, usize), CatalogError> {
        let tx = build_backfill_upsert(assets, versions);
        let mut last_conflict = String::new();
        for _ in 0..WRITE_ATTEMPTS {
            match retry_transient(|| self.client.upsert(tx.clone())).await {
                Ok(response) => {
                    return Ok((
                        array_len(&response.json, "applied_assets"),
                        array_len(&response.json, "applied_versions"),
                    ));
                }
                Err(GraphClientError::UpsertConflict { detail }) => {
                    last_conflict = detail;
                }
                Err(error) => {
                    return Err(CatalogError::unavailable(format!(
                        "package_key backfill batch mutation failed: {error}"
                    )));
                }
            }
        }
        Err(CatalogError::unavailable(format!(
            "package_key backfill batch aborted after {WRITE_ATTEMPTS} conflict retries: {last_conflict}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parse_dgraph_uid_accepts_canonical_hex_and_rejects_malformed() {
        assert_eq!(parse_dgraph_uid("0x1"), Some(1));
        assert_eq!(parse_dgraph_uid("0x1a2b"), Some(0x1a2b));
        assert_eq!(parse_dgraph_uid("0Xff"), Some(0xff));
        assert_eq!(parse_dgraph_uid("0x0"), None);
        assert_eq!(parse_dgraph_uid(""), None);
        assert_eq!(parse_dgraph_uid("1234"), None);
        assert_eq!(parse_dgraph_uid("0x1) { drop }"), None);
        assert_eq!(parse_dgraph_uid("0x"), None);
    }

    #[test]
    fn parse_legacy_node_computes_exact_package_key_for_asset_and_version() {
        let asset_node = json!({
            "uid": "0x2a",
            "hodei.catalog.asset.account": "acme",
            "hodei.catalog.asset.repository": "npm-hosted",
            "hodei.catalog.asset.package_name": "@scope/pkg"
        });
        let parsed = parse_legacy_node(BackfillKind::Asset, &asset_node).expect("valid asset");
        assert_eq!(parsed.uid, "0x2a");
        assert_eq!(parsed.uid_num, 0x2a);
        assert_eq!(
            parsed.computed_package_key,
            package_key("acme", "npm-hosted", "@scope/pkg")
        );

        let version_node = json!({
            "uid": "0x2b",
            "hodei.catalog.version.account": "acme",
            "hodei.catalog.version.repository": "raw-hosted",
            "hodei.catalog.version.package_name": "tools/cli"
        });
        let parsed_v =
            parse_legacy_node(BackfillKind::Version, &version_node).expect("valid version");
        assert_eq!(parsed_v.uid, "0x2b");
        assert_eq!(
            parsed_v.computed_package_key,
            package_key("acme", "raw-hosted", "tools/cli")
        );
    }

    #[test]
    fn parse_legacy_node_fails_closed_on_missing_or_blank_fields() {
        let missing_pkg = json!({
            "uid": "0x10",
            "hodei.catalog.asset.account": "acme",
            "hodei.catalog.asset.repository": "reg"
        });
        let err = parse_legacy_node(BackfillKind::Asset, &missing_pkg).unwrap_err();
        assert!(
            matches!(err, CatalogError::Corrupt { kind: "asset", ref key, .. } if key == "0x10"),
            "expected Corrupt for missing package_name, got {err:?}"
        );

        let blank_account = json!({
            "uid": "0x11",
            "hodei.catalog.version.account": "   ",
            "hodei.catalog.version.repository": "reg",
            "hodei.catalog.version.package_name": "pkg"
        });
        let err = parse_legacy_node(BackfillKind::Version, &blank_account).unwrap_err();
        assert!(
            matches!(err, CatalogError::Corrupt { kind: "version", ref key, .. } if key == "0x11"),
            "expected Corrupt for blank account, got {err:?}"
        );

        let missing_repo = json!({
            "uid": "0x12",
            "hodei.catalog.asset.account": "acme",
            "hodei.catalog.asset.repository": "",
            "hodei.catalog.asset.package_name": "pkg"
        });
        let err = parse_legacy_node(BackfillKind::Asset, &missing_repo).unwrap_err();
        assert!(matches!(err, CatalogError::Corrupt { kind: "asset", .. }));
    }

    #[test]
    fn parse_legacy_page_enforces_strictly_monotonic_uid_cursor() {
        let page = vec![json!({
            "uid": "0x10",
            "hodei.catalog.asset.account": "acme",
            "hodei.catalog.asset.repository": "reg",
            "hodei.catalog.asset.package_name": "pkg"
        })];
        let err = parse_legacy_page(BackfillKind::Asset, &page, 0x10).unwrap_err();
        assert!(matches!(err, CatalogError::Corrupt { .. }));

        let (rows, next) =
            parse_legacy_page(BackfillKind::Asset, &page, 0x0f).expect("monotonic advance");
        assert_eq!(rows.len(), 1);
        assert_eq!(next, 0x10);
    }

    #[test]
    fn build_backfill_page_query_combines_both_types_with_after_cursor_and_not_has_filter() {
        let q = build_backfill_page_query(true, 0, true, 0, 256);
        assert!(q.contains("assets(func: type(CatalogAsset), first: 256, after: 0x0)"));
        assert!(q.contains("@filter(NOT has(hodei.catalog.asset.package_key))"));
        assert!(q.contains("versions(func: type(CatalogVersion), first: 256, after: 0x0)"));
        assert!(q.contains("@filter(NOT has(hodei.catalog.version.package_key))"));

        let q_only_versions = build_backfill_page_query(false, 0x40, true, 0x20, 64);
        assert!(!q_only_versions.contains("assets("));
        assert!(
            q_only_versions
                .contains("versions(func: type(CatalogVersion), first: 64, after: 0x20)")
        );
    }

    #[test]
    fn build_backfill_upsert_guards_each_uid_against_concurrent_delete_or_overwrite() {
        let assets = vec![
            LegacyPackageNode {
                uid: "0x10".into(),
                uid_num: 0x10,
                account: "acme".into(),
                repository: "reg".into(),
                package_name: "pkg".into(),
                computed_package_key: package_key("acme", "reg", "pkg"),
            },
            LegacyPackageNode {
                uid: "0x11".into(),
                uid_num: 0x11,
                account: "acme".into(),
                repository: "reg".into(),
                package_name: "pkg-two".into(),
                computed_package_key: package_key("acme", "reg", "pkg-two"),
            },
        ];
        let versions = vec![
            LegacyPackageNode {
                uid: "0x20".into(),
                uid_num: 0x20,
                account: "acme".into(),
                repository: "reg".into(),
                package_name: "pkg".into(),
                computed_package_key: package_key("acme", "reg", "pkg"),
            },
            LegacyPackageNode {
                uid: "0x21".into(),
                uid_num: 0x21,
                account: "acme".into(),
                repository: "reg".into(),
                package_name: "pkg-two".into(),
                computed_package_key: package_key("acme", "reg", "pkg-two"),
            },
        ];
        let tx = build_backfill_upsert(&assets, &versions);
        assert!(tx.commit_now);
        assert_eq!(tx.blocks.len(), 4);
        assert!(tx.query.contains(
            "a0 as var(func: uid(0x10)) @filter(type(CatalogAsset) AND NOT has(hodei.catalog.asset.package_key)"
        ));
        assert!(tx.query.contains(
            "a1 as var(func: uid(0x11)) @filter(type(CatalogAsset) AND NOT has(hodei.catalog.asset.package_key)"
        ));
        assert!(tx.query.contains(
            "v0 as var(func: uid(0x20)) @filter(type(CatalogVersion) AND NOT has(hodei.catalog.version.package_key)"
        ));
        assert!(tx.query.contains(
            "v1 as var(func: uid(0x21)) @filter(type(CatalogVersion) AND NOT has(hodei.catalog.version.package_key)"
        ));
        assert!(
            tx.query
                .contains("applied_assets(func: uid(a0, a1)) { uid }")
        );
        assert!(
            tx.query
                .contains("applied_versions(func: uid(v0, v1)) { uid }")
        );

        let expected = [
            (
                "eq(len(a0), 1)",
                "uid(a0) <hodei.catalog.asset.package_key> \"acme|reg|p|pkg\" .\n",
            ),
            (
                "eq(len(a1), 1)",
                "uid(a1) <hodei.catalog.asset.package_key> \"acme|reg|p|pkg-two\" .\n",
            ),
            (
                "eq(len(v0), 1)",
                "uid(v0) <hodei.catalog.version.package_key> \"acme|reg|p|pkg\" .\n",
            ),
            (
                "eq(len(v1), 1)",
                "uid(v1) <hodei.catalog.version.package_key> \"acme|reg|p|pkg-two\" .\n",
            ),
        ];
        for (block, (expected_cond, expected_nquad)) in tx.blocks.iter().zip(expected) {
            let cond = block
                .cond
                .as_deref()
                .expect("every backfill mutation block must be conditional");
            assert_eq!(cond, expected_cond);
            assert!(
                !cond.contains("@if"),
                "GraphMutationBlock::set_if must not duplicate the @if wrapper"
            );
            assert_eq!(block.set_nquads, expected_nquad);
            assert!(block.delete_nquads.is_empty());
        }
    }
}
