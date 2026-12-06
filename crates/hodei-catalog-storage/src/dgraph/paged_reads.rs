//! The paged and identity reads of the asset listing (HSP-387, REV-06).
//!
//! One responsibility lives here: reading the listing of assets of one
//! repository, bounded either by a prefix walk or by the canonical key
//! of a package, one page or one identity at a time. The port
//! (`CatalogReader::assets_page`, `CatalogReader::assets_of_package`)
//! arrived with HSP-387; this module owns the machinery those reads and
//! `assets_under` used to rebuild by hand:
//!
//! 1. **The prefix bound is composed once.** The upper bound of the
//!    walk (the prefix plus the last scalar value) and its DQL range
//!    (`ge(asset_path, p) AND le(asset_path, u)`) are named by one
//!    helper; no read rebuilds them.
//! 2. **The identity cursor is ONE comparison, said in the two places
//!    it is needed.** The DQL fragment (`gt(name) OR (eq(name) AND
//!    gt(version))`) and the Rust predicate that keeps the rows that
//!    follow the cursor after the boundary group is read whole are the
//!    same total order on `(package_name, package_version)`. Both come
//!    from this module: a change to the identity order touches one
//!    place, not a query and a filter in two methods.
//! 3. **The page answers in the identity order.** The rows are mapped
//!    through [`AssetRow`] once and sorted by the identity comparator;
//!    the group the window cut split is read WHOLE, by the canonical
//!    key of its name, before the page is cut.
//! 4. **The cap is honest.** A listing that finds more rows than the
//!    catalog is willing to list fails (`MAX_ASSETS_UNDER`), with the
//!    subject of the walk named; an exact answer quietly truncated
//!    would look complete and not be.
//!
//! Authorization stays at the front of every read (`decide`): the
//! permission is decided before the graph is touched, and the boundary
//! repair of a page keeps the very gates the port had before the
//! extraction (the page gates, and the inner package read gates its own
//! read again). No caller outside the adapter sees these steps: the
//! port answers with `CatalogPage` and `AssetRecord`, never with DQL
//! or row types.

use hodei_catalog::{AccessRequest, AssetRecord, CatalogAction, CatalogError, CatalogPage};
use hodei_graph_client::dql_string;

use super::{ASSET_FIELDS, AssetRow, DgraphCatalogStore, package_key};

/// The upper bound of a prefix walk: the prefix with the last scalar
/// value appended. Everything that starts with the prefix sorts before
/// it, over the path's exact index.
fn prefix_upper(prefix: &str) -> String {
    format!("{prefix}\u{10FFFF}")
}

/// The prefix range over the path's exact index, as a DQL filter
/// fragment: everything that starts with the prefix is greater than or
/// equal to the prefix and less than the prefix bounded.
fn prefix_range_filter(prefix: &str) -> String {
    format!(
        "ge(hodei.catalog.asset.asset_path, {prefix_q}) AND le(hodei.catalog.asset.asset_path, {upper_q})",
        prefix_q = dql_string(prefix),
        upper_q = dql_string(&prefix_upper(prefix)),
    )
}

/// The identity cursor as a DQL filter fragment: the rows that follow
/// the `(package_name, package_version)` pair the page starts behind.
/// Empty when the page starts at the beginning of the prefix.
fn identity_cursor_filter(after: Option<(&str, &str)>) -> String {
    match after {
        None => String::new(),
        Some((name, version)) => format!(
            " AND (gt(hodei.catalog.asset.package_name, {name_q}) OR (eq(hodei.catalog.asset.package_name, {name_q}) AND gt(hodei.catalog.asset.package_version, {version_q})))",
            name_q = dql_string(name),
            version_q = dql_string(version),
        ),
    }
}

/// The identity cursor as a Rust predicate over mapped rows: the same
/// total order the DQL fragment names, used after the boundary group is
/// read whole. `true` when the row follows the cursor, or when the page
/// starts at the beginning of the prefix.
fn follows_cursor(asset: &AssetRecord, after: Option<(&str, &str)>) -> bool {
    match after {
        None => true,
        Some((name, version)) => {
            (
                asset.coordinates.package_name.as_str(),
                asset.coordinates.package_version.as_str(),
            ) > (name, version)
        }
    }
}

/// The identity order: by package name, then by version, as text. The
/// exact index orders the names; the version settles the rows of the
/// same name, where the order can be made total, and never left to the
/// store's order of rows that share a key.
fn sort_by_identity(items: &mut [AssetRecord]) {
    items.sort_by(|one, other| {
        one.coordinates
            .package_name
            .cmp(&other.coordinates.package_name)
            .then_with(|| {
                one.coordinates
                    .package_version
                    .cmp(&other.coordinates.package_version)
            })
    });
}

/// The mapped rows of the graph's answer: one `AssetRow` per node,
/// turned into a record bound to the account and the repository read.
fn asset_records_from_nodes(
    nodes: &[serde_json::Value],
    principal_account: &str,
    repository: &str,
) -> Result<Vec<AssetRecord>, CatalogError> {
    nodes
        .iter()
        .map(|node| {
            let row = AssetRow::from_node(node)?;
            let path = row.asset_path.clone();
            row.into_record(principal_account, repository, &path)
        })
        .collect()
}

/// The honest cap: a listing that found more rows than the catalog is
/// willing to list fails, with the subject of the walk named.
fn check_listing_cap(count: usize, subject: &str) -> Result<(), CatalogError> {
    if count > hodei_catalog::MAX_ASSETS_UNDER {
        return Err(CatalogError::invalid(format!(
            "the {subject} holds more assets than the catalog is willing to list"
        )));
    }
    Ok(())
}

impl DgraphCatalogStore {
    /// The assets under one prefix, the bounded walk of the listing:
    /// the prefix range over the path's exact index, read whole or
    /// failed with the cap named. The order of the answer is the path's.
    pub(super) async fn the_prefix_assets(
        &self,
        principal_account: &str,
        repository: &str,
        prefix: &str,
    ) -> Result<Vec<AssetRecord>, CatalogError> {
        self.decide(&AccessRequest::repository(
            principal_account,
            CatalogAction::Read,
            repository,
        ))
        .await?;
        let query = format!(
            "{{ q(func: eq(hodei.catalog.asset.repository, {repo_q}), orderasc: hodei.catalog.asset.asset_path, first: {take}) \
             @filter(eq(hodei.catalog.asset.account, {account_q}) AND {prefix_range}) \
             {{ {ASSET_FIELDS} }} }}",
            repo_q = dql_string(repository),
            take = hodei_catalog::MAX_ASSETS_UNDER + 1,
            account_q = dql_string(principal_account),
            prefix_range = prefix_range_filter(prefix),
        );
        let response = self
            .client
            .execute_dql(&query)
            .await
            .map_err(|error| CatalogError::unavailable(error.to_string()))?;
        let nodes = response
            .json
            .get("q")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        check_listing_cap(nodes.len(), "prefix")?;
        asset_records_from_nodes(&nodes, principal_account, repository)
    }

    /// The page of the listing (HSP-387). The prefix range over the
    /// path's exact index bounds the walk, and the identity cursor over
    /// the exact index of the canonical key keeps the rows that follow
    /// it; one more row than the limit is what says whether the prefix
    /// continues.
    ///
    /// The window of the graph is cut with `first`, and a cut may land
    /// **inside the last group of one name**, in an order of its own. A
    /// name whose rows the cut split would lose the rows it left behind:
    /// they sort before the cursor this page would name, and no window
    /// that follows it would ever see them again. So the group the cut
    /// touched is read **whole**, by the canonical key of the name, and
    /// the page is cut where the identity can hold it.
    pub(super) async fn the_asset_page(
        &self,
        principal_account: &str,
        repository: &str,
        prefix: &str,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<CatalogPage, CatalogError> {
        self.decide(&AccessRequest::repository(
            principal_account,
            CatalogAction::Read,
            repository,
        ))
        .await?;
        if limit == 0 {
            return Ok(CatalogPage {
                items: Vec::new(),
                more: false,
            });
        }
        let query = format!(
            "{{ q(func: eq(hodei.catalog.asset.repository, {repo_q}), orderasc: hodei.catalog.asset.package_key, first: {take}) \
             @filter(eq(hodei.catalog.asset.account, {account_q}) AND {prefix_range}{identity_filter}) \
             {{ {ASSET_FIELDS} }} }}",
            repo_q = dql_string(repository),
            take = limit + 1,
            account_q = dql_string(principal_account),
            prefix_range = prefix_range_filter(prefix),
            identity_filter = identity_cursor_filter(after),
        );
        let response = self
            .client
            .execute_dql(&query)
            .await
            .map_err(|error| CatalogError::unavailable(error.to_string()))?;
        let nodes = response
            .json
            .get("q")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut fetched = asset_records_from_nodes(&nodes, principal_account, repository)?;
        sort_by_identity(&mut fetched);
        let cut = fetched.len() > limit;
        let items: Vec<AssetRecord> = if cut && let Some(boundary) = fetched.last() {
            let boundary_name = boundary.coordinates.package_name.clone();
            let mut whole: Vec<AssetRecord> = fetched
                .iter()
                .filter(|asset| asset.coordinates.package_name != boundary_name)
                .cloned()
                .chain(
                    self.the_package_assets(principal_account, repository, prefix, &boundary_name)
                        .await?,
                )
                .filter(|asset| follows_cursor(asset, after))
                .collect();
            sort_by_identity(&mut whole);
            whole.truncate(limit);
            whole
        } else {
            fetched
        };
        // A page that filled to the limit may have more behind it; a short
        // one walked the prefix to its end. One extra empty page is what a
        // walk that lands exactly on the last row pays, and the honest
        // cost of not guessing.
        let more = items.len() == limit;
        Ok(CatalogPage { items, more })
    }

    /// The assets of one package under a prefix, by the canonical key of
    /// the package. The exact read of the identity: the key answers
    /// without walking the prefix, and the prefix bounds keep the rows
    /// of the view the caller reads. A package with more rows than the
    /// catalog is willing to list fails, as a prefix that big fails.
    pub(super) async fn the_package_assets(
        &self,
        principal_account: &str,
        repository: &str,
        prefix: &str,
        package_name: &str,
    ) -> Result<Vec<AssetRecord>, CatalogError> {
        self.decide(&AccessRequest::repository(
            principal_account,
            CatalogAction::Read,
            repository,
        ))
        .await?;
        let query = format!(
            "{{ q(func: eq(hodei.catalog.asset.package_key, {pkg_q}), orderasc: hodei.catalog.asset.asset_path, first: {take}) \
             @filter(eq(hodei.catalog.asset.account, {account_q}) AND {prefix_range}) \
             {{ {ASSET_FIELDS} }} }}",
            pkg_q = dql_string(&package_key(principal_account, repository, package_name)),
            take = hodei_catalog::MAX_ASSETS_UNDER + 1,
            account_q = dql_string(principal_account),
            prefix_range = prefix_range_filter(prefix),
        );
        let response = self
            .client
            .execute_dql(&query)
            .await
            .map_err(|error| CatalogError::unavailable(error.to_string()))?;
        let nodes = response
            .json
            .get("q")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        check_listing_cap(nodes.len(), "package")?;
        let mut items = asset_records_from_nodes(&nodes, principal_account, repository)?;
        // The rows of one name are settled by the version, as text: the
        // order of the identity inside the group, where the name cannot
        // tie.
        items.sort_by(|one, other| {
            one.coordinates
                .package_version
                .cmp(&other.coordinates.package_version)
        });
        Ok(items)
    }
}
