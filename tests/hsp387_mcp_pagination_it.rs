//! HSP-387: the walk of pages over the **real** Dgraph store.
//!
//! The unit suite of HSP-387 measures the walk over a catalog in memory;
//! this one measures the same walk over the graph: the exact index of the
//! canonical key ordering the names, the identity filter behind the
//! cursor, and the order of the identity **as text** coming out of a real
//! DQL answer.
//!
//! Three provocations:
//!
//! 1. the walk of pages brings the prefix whole, in the order of the
//!    identity, and an insert that lands **during** the walk is served
//!    exactly once when it follows the cursor and never comes back when
//!    it precedes it: the cursor is the identity, not an offset;
//! 2. the exact read of one name answers the rows of that name alone,
//!    through the canonical key of the package;
//! 3. **opt-in** (`--ignored`): a corpus beyond the cap of the catalog.
//!    The old read refuses a prefix that big; the walk of pages stays
//!    operative, and it is measured: windows, queries and p95 of one page,
//!    beside the same measurement over a small prefix the old read can
//!    still answer. This one seeds more than twenty thousand rows through
//!    batched mutations, and it is run apart, as the plan says: the load
//!    does not belong to the focused gate.
//!
//! What it needs: a Dgraph alpha (`HODEI_GRAPH_IT_ENDPOINT`). Without it
//! the suite skips itself, and the gate of the pipeline declares `NOT_RUN`.
//! It runs alone (`--test-threads=1`) on its own lane, like every gated
//! suite of the catalog.

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{TimeZone, Utc};
use hodei_catalog::CatalogReader;
use hodei_graph_client::{
    GraphClient, GraphClientConfig, GraphMutationBlock, GraphMutationPort, GraphUpsertTransaction,
};

fn config_from_env() -> Option<GraphClientConfig> {
    let endpoint = std::env::var("HODEI_GRAPH_IT_ENDPOINT").ok()?;
    let ca = std::env::var("HODEI_GRAPH_IT_CA").unwrap_or_default();
    let server_name = std::env::var("HODEI_GRAPH_IT_SERVER_NAME").unwrap_or_default();
    let user = std::env::var("HODEI_GRAPH_IT_USER").unwrap_or_default();
    let password = std::env::var("HODEI_GRAPH_IT_PASSWORD").unwrap_or_default();
    let mut text = format!(
        "endpoint = \"{endpoint}\"\n\n[tls]\nenabled = {enabled}\nca_cert_path = \"{ca}\"\n",
        enabled = !ca.is_empty()
    );
    if !server_name.is_empty() {
        text.push_str(&format!("server_name = \"{server_name}\"\n"));
    }
    if !user.is_empty() {
        text.push_str(&format!(
            "\n[credentials]\nuserid = \"{user}\"\npassword = \"{password}\"\n"
        ));
    }
    Some(GraphClientConfig::from_toml_str(&text).expect("the IT configuration validates"))
}

async fn fresh_client() -> Option<Arc<GraphClient>> {
    let Some(config) = config_from_env() else {
        eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set");
        return None;
    };
    let mut client = GraphClient::connect(config).await.expect("Dgraph connects");
    client.login().await.expect("Dgraph ACL login succeeds");
    Some(Arc::new(client))
}

// The catalog's Dgraph store, with the opening conditioned like every
// gated suite of the catalog (HSP-219).
include!("support/hsp219_concurrent_open.rs");

/// The tail that separates two runs of the same test.
fn nonce() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos()
        .to_string()
}

/// The escaping of a part of a canonical key, the one the store writes.
fn key_part(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace('|', "%7C")
        .replace('@', "%40")
}

/// The moment every row of the seed carries.
fn the_moment() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap()
}

/// The N-Quads of one asset row of the seed: the predicates the row of an
/// asset reads, the same shape a publication writes.
fn the_quads_of_an_asset(
    blank: &str,
    account: &str,
    repository: &str,
    path: &str,
    name: &str,
    version: &str,
    digest: &str,
) -> String {
    // The canonical keys are composed of parts escaped **each on its
    // own** and joined with the raw separator: the escaping is per part,
    // never over the whole key (that is how the store writes them).
    let key = |parts: &[&str]| {
        hodei_graph_client::dql_string(
            &parts
                .iter()
                .map(|part| key_part(part))
                .collect::<Vec<String>>()
                .join("|"),
        )
    };
    format!(
        "{blank} <hodei.catalog.asset.key> {key} .\n\
         {blank} <hodei.catalog.asset.account> {account} .\n\
         {blank} <hodei.catalog.asset.repository> {repository} .\n\
         {blank} <hodei.catalog.asset.asset_path> {path_q} .\n\
         {blank} <hodei.catalog.asset.package_name> {name_q} .\n\
         {blank} <hodei.catalog.asset.package_key> {pkg_key} .\n\
         {blank} <hodei.catalog.asset.package_version> {version_q} .\n\
         {blank} <hodei.catalog.asset.digest_algorithm> \"sha256\" .\n\
         {blank} <hodei.catalog.asset.digest> {digest_q} .\n\
         {blank} <hodei.catalog.asset.size_bytes> \"10\" .\n\
         {blank} <hodei.catalog.asset.updated_at> \"{moment}\" .\n",
        key = key(&[account, repository, path]),
        account = hodei_graph_client::dql_string(account),
        repository = hodei_graph_client::dql_string(repository),
        path_q = hodei_graph_client::dql_string(path),
        name_q = hodei_graph_client::dql_string(name),
        pkg_key = key(&[account, repository, "p", name]),
        version_q = hodei_graph_client::dql_string(version),
        digest_q = hodei_graph_client::dql_string(digest),
        moment = the_moment().to_rfc3339(),
    )
}

/// The identities the account holds, read by DQL: the pairs
/// `(package_name, package_version)` of every row.
async fn the_identities_of(client: &Arc<GraphClient>, account: &str) -> Vec<(String, String)> {
    let query = format!(
        "{{ q(func: eq(hodei.catalog.asset.account, {})) {{ hodei.catalog.asset.package_name hodei.catalog.asset.package_version }} }}",
        hodei_graph_client::dql_string(account),
    );
    let response = client.execute_dql(&query).await.expect("the census");
    let mut identities: Vec<(String, String)> = response
        .json
        .get("q")
        .and_then(serde_json::Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    Some((
                        row.get("hodei.catalog.asset.package_name")?
                            .as_str()?
                            .to_string(),
                        row.get("hodei.catalog.asset.package_version")?
                            .as_str()?
                            .to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    identities.sort();
    identities
}

/// Seeds a corpus in **batched mutations**, and reads the identities
/// back: a batch whose rows did not all come to stay is written again.
async fn seed(
    client: &Arc<GraphClient>,
    account: &str,
    repository: &str,
    rows: &[(String, String, String)],
) {
    seed_in_batches(client, account, repository, rows).await;
}

/// Seeds a corpus in **batched mutations** (the load the scaling is
/// measured against), and reads the identities back: a batch whose rows
/// did not all come to stay is written again.
async fn seed_in_batches(
    client: &Arc<GraphClient>,
    account: &str,
    repository: &str,
    rows: &[(String, String, String)],
) {
    let mut promised: Vec<(String, String)> = the_identities_of(client, account).await;
    for (_, name, version) in rows {
        promised.push((name.clone(), version.clone()));
    }
    promised.sort();
    promised.dedup();
    for round in 0..5 {
        // One transaction per row, the shape the writer of the product
        // serves: a batch of blank-node sets in one transaction has been
        // seen to land short on this engine, and the census says so.
        for (index, (path, name, version)) in rows.iter().enumerate() {
            let digest = format!("{:064x}", index + round);
            let quads = the_quads_of_an_asset(
                &format!("_:a{index}"),
                account,
                repository,
                path,
                name,
                version,
                &digest,
            );
            let transaction = GraphUpsertTransaction {
                // The answer of an upsert is the JSON of its query block:
                // an empty block answers with nothing, and the client
                // reads a document. The query names an account that does
                // not exist, and answers with an empty page.
                query: String::from(
                    "{ q(func: eq(hodei.catalog.asset.account, \"no-such-account\")) { uid } }",
                ),
                blocks: vec![GraphMutationBlock::set(quads)],
                commit_now: true,
            };
            client
                .upsert(transaction)
                .await
                .expect("the row of the seed is written");
        }
        let held = the_identities_of(client, account).await;
        if held == promised {
            return;
        }
        println!(
            "# round {}: the graph holds {} identities, the seed promises {}",
            round + 1,
            held.len(),
            promised.len()
        );
    }
    let held = the_identities_of(client, account).await;
    assert_eq!(
        held, promised,
        "the store would not hold the corpus the seed promised"
    );
}

/// The identities of a corpus, in the order of the identity: the name,
/// then the version as text.
fn the_expected(rows: &[(String, String)]) -> Vec<(String, String)> {
    let mut expected = rows.to_vec();
    expected.sort_by(|one, other| one.0.cmp(&other.0).then_with(|| one.1.cmp(&other.1)));
    expected
}

/// The corpus of the walk: few names, versions that order **as text**
/// (`1.0.0` before `1.10.0`), and a name that another name is a prefix
/// of, with a separator that makes the order of the paths diverge from
/// the order of the identities (`ap-x` sorts before `ap/` on a path, and
/// **after** `ap` as a name).
fn the_walk_corpus() -> Vec<(String, String)> {
    let mut rows = Vec::new();
    for name in ["acme/ap", "acme/ap-x", "acme/zeta"] {
        for version in ["1.0.0", "1.10.0", "2.0.0"] {
            rows.push((name.to_string(), version.to_string()));
        }
    }
    rows
}

/// The paths of the corpus, under the prefix of the seed.
fn the_paths_of(rows: &[(String, String)]) -> Vec<(String, String, String)> {
    rows.iter()
        .map(|(name, version)| {
            (
                format!("servers/{name}/{version}/server.json"),
                name.clone(),
                version.clone(),
            )
        })
        .collect()
}

/// The walk of the graph brings the prefix whole, in the order of the
/// identity, and an insert that lands during the walk is served once when
/// it follows the cursor and never comes back when it precedes it.
#[tokio::test]
async fn the_walk_of_the_graph_orders_by_identity_and_survives_an_insert() {
    let Some(client) = fresh_client().await else {
        return;
    };
    let store = open_store(client.clone()).await;
    let account = format!("it387a{}", &nonce()[8..]);
    println!("# walk account: {account}");
    let repository = "reg";
    let rows = the_walk_corpus();
    seed(&client, &account, repository, &the_paths_of(&rows)).await;

    // The walk: windows of seven, the cursor of one window feeding the
    // next.
    let mut walked: Vec<(String, String)> = Vec::new();
    let mut after: Option<(String, String)> = None;
    let mut windows = 0;
    let mut inserted = false;
    loop {
        let page = store
            .assets_page(
                &account,
                repository,
                "servers/",
                after.as_ref().map(|(n, v)| (n.as_str(), v.as_str())),
                7,
            )
            .await
            .expect("the page of the walk");
        windows += 1;
        println!(
            "# window {windows}: {} rows, more={}",
            page.items.len(),
            page.more
        );
        let page_identities: Vec<(String, String)> = page
            .items
            .iter()
            .map(|asset| {
                (
                    asset.coordinates.package_name.clone(),
                    asset.coordinates.package_version.clone(),
                )
            })
            .collect();
        for identity in &page_identities {
            assert!(
                !walked.contains(identity),
                "the walk repeats {identity:?}: the cursor is not the identity"
            );
            walked.push(identity.clone());
        }
        assert!(
            page.items.len() == 7 || !page.more,
            "a full page says there is more, a short one says the walk ended"
        );
        if !page.more {
            break;
        }
        after = page.items.last().map(|asset| {
            (
                asset.coordinates.package_name.clone(),
                asset.coordinates.package_version.clone(),
            )
        });
        // The insert lands **during** the walk: `acme/zzz` sorts **ahead**
        // of the cursor this window stopped at (it has to be served,
        // exactly once), and `acme/aa` sorts behind it (it never comes
        // back: the cursor is the identity, not an offset).
        if windows == 1 && !inserted {
            inserted = true;
            seed(
                &client,
                &account,
                repository,
                &[
                    (
                        "servers/acme/zzz/1.0.0/server.json".to_string(),
                        "acme/zzz".to_string(),
                        "1.0.0".to_string(),
                    ),
                    (
                        "servers/acme/aa/1.0.0/server.json".to_string(),
                        "acme/aa".to_string(),
                        "1.0.0".to_string(),
                    ),
                ],
            )
            .await;
        }
        assert!(windows < 10, "the walk of the corpus ends");
    }

    // The corpus whole, plus the insert that landed **ahead** of the
    // cursor; the one that landed behind it never comes back.
    let mut expected = the_expected(&rows);
    expected.push(("acme/zzz".to_string(), "1.0.0".to_string()));
    expected.sort_by(|one, other| one.0.cmp(&other.0).then_with(|| one.1.cmp(&other.1)));
    assert_eq!(
        walked, expected,
        "the walk brings the prefix whole, in the order of the identity"
    );
}

/// The exact read of one name answers the rows of that name alone,
/// through the canonical key of the package, in the order of the version
/// as text.
#[tokio::test]
async fn the_exact_read_of_the_graph_answers_one_name() {
    let Some(client) = fresh_client().await else {
        return;
    };
    let store = open_store(client.clone()).await;
    let account = format!("it387b{}", &nonce()[8..]);
    let repository = "reg";
    seed(
        &client,
        &account,
        repository,
        &the_paths_of(&the_walk_corpus()),
    )
    .await;

    let assets = store
        .assets_of_package(&account, repository, "servers/", "acme/ap")
        .await
        .expect("the exact read");
    let identities: Vec<(String, String)> = assets
        .iter()
        .map(|asset| {
            (
                asset.coordinates.package_name.clone(),
                asset.coordinates.package_version.clone(),
            )
        })
        .collect();
    assert_eq!(
        identities,
        vec![
            ("acme/ap".to_string(), "1.0.0".to_string()),
            ("acme/ap".to_string(), "1.10.0".to_string()),
            ("acme/ap".to_string(), "2.0.0".to_string()),
        ],
        "the rows of the one name, in the order of the version as text"
    );
}

/// The p95 of a list of durations, in milliseconds.
fn the_p95(durations: &[Duration]) -> f64 {
    if durations.is_empty() {
        return 0.0;
    }
    let mut millis: Vec<f64> = durations
        .iter()
        .map(|duration| duration.as_secs_f64() * 1000.0)
        .collect();
    millis.sort_by(|one, other| one.total_cmp(other));
    let index = ((millis.len() - 1) * 95) / 100;
    millis[index]
}

/// A corpus beyond the cap of the catalog: the old read refuses it, the
/// walk of pages stays operative, and the cost of one page is measured.
///
/// This is the opt-in test of the plan: it seeds more than twenty
/// thousand rows, and it is run apart (`cargo test --test
/// hsp387_mcp_pagination_it -- --ignored --test-threads=1`) when the
/// scaling is certified, not on the focused gate.
#[tokio::test]
#[ignore = "the corpus beyond the cap is seeded per run: run it apart with --ignored when the scaling is certified"]
async fn a_corpus_beyond_the_cap_is_refused_by_the_old_read_and_served_by_the_walk() {
    let Some(client) = fresh_client().await else {
        return;
    };
    let store = open_store(client.clone()).await;
    let account = format!("it387c{}", &nonce()[8..]);
    let repository = "reg";

    // The big corpus: one more asset than the catalog is willing to list,
    // under `servers/`. The small one: a prefix the old read can still
    // answer, for the same-case comparison.
    let big: Vec<(String, String, String)> = (0..=hodei_catalog::MAX_ASSETS_UNDER)
        .map(|index| {
            (
                format!("servers/acme/big-{index:05}/1.0.0/server.json"),
                format!("acme/big-{index:05}"),
                "1.0.0".to_string(),
            )
        })
        .collect();
    let small: Vec<(String, String, String)> = (0..3_000)
        .map(|index| {
            (
                format!("small/acme/small-{index:05}/1.0.0.json"),
                format!("acme/small-{index:05}"),
                "1.0.0".to_string(),
            )
        })
        .collect();
    let started = Instant::now();
    seed(&client, &account, repository, &big).await;
    seed(&client, &account, repository, &small).await;
    println!(
        "# seeded {} big rows and {} small rows in {:?}",
        big.len(),
        small.len(),
        started.elapsed()
    );

    // The old read, on the big prefix: it fails, and the way it fails
    // says how. On a prefix whose whole answer fits under the transport
    // limit the store refuses it with the typed error of the cap; on a
    // prefix this big the answer itself (every row of the prefix, in one
    // message) bursts the transport limit first, and the read comes back
    // unavailable. Either way, the catalog stops listing.
    let started = Instant::now();
    let refused = store.assets_under(&account, repository, "servers/").await;
    let refusal = started.elapsed();
    let refused_error = format!("{:?}", refused.as_ref().err());
    assert!(
        refused.is_err(),
        "the old read refuses a prefix beyond the cap, one way or another"
    );
    println!(
        "# old read on a prefix beyond the cap: refused in {:.1} ms as {refused_error}",
        refusal.as_secs_f64() * 1000.0
    );

    // The old read, on the small prefix: it answers, one query, every row.
    let started = Instant::now();
    let whole = store
        .assets_under(&account, repository, "small/")
        .await
        .expect("the old read answers a small prefix");
    let whole_cost = started.elapsed();
    println!(
        "# old read on a small prefix: 1 query, {} rows, {:.1} ms",
        whole.len(),
        whole_cost.as_secs_f64() * 1000.0
    );
    assert_eq!(whole.len(), small.len());

    // The walk, on the same small prefix: the same case, page by page.
    let started = Instant::now();
    let mut windows = 0usize;
    let mut per_page: Vec<Duration> = Vec::new();
    let mut walked = 0usize;
    let mut after: Option<(String, String)> = None;
    loop {
        let started_page = Instant::now();
        let page = store
            .assets_page(
                &account,
                repository,
                "small/",
                after.as_ref().map(|(n, v)| (n.as_str(), v.as_str())),
                100,
            )
            .await
            .expect("the page of the small walk");
        per_page.push(started_page.elapsed());
        windows += 1;
        walked += page.items.len();
        if !page.more {
            break;
        }
        after = page.items.last().map(|asset| {
            (
                asset.coordinates.package_name.clone(),
                asset.coordinates.package_version.clone(),
            )
        });
    }
    let walk_cost = started.elapsed();
    println!(
        "# walk on the same small prefix: {windows} pages (harness = p95 of assets_page, both queries included), {walked} rows, total {:.1} ms, p95 of one page {:.1} ms",
        walk_cost.as_secs_f64() * 1000.0,
        the_p95(&per_page)
    );
    assert_eq!(
        walked,
        small.len(),
        "the small walk brings the prefix whole"
    );

    // The walk, on the prefix beyond the cap: operative.
    let started = Instant::now();
    let mut windows = 0usize;
    let mut per_page: Vec<Duration> = Vec::new();
    let mut walked = 0usize;
    let mut after: Option<(String, String)> = None;
    loop {
        let started_page = Instant::now();
        let page = store
            .assets_page(
                &account,
                repository,
                "servers/",
                after.as_ref().map(|(n, v)| (n.as_str(), v.as_str())),
                100,
            )
            .await
            .expect("the page of the big walk");
        per_page.push(started_page.elapsed());
        windows += 1;
        walked += page.items.len();
        if !page.more {
            break;
        }
        after = page.items.last().map(|asset| {
            (
                asset.coordinates.package_name.clone(),
                asset.coordinates.package_version.clone(),
            )
        });
        assert!(windows <= big.len() / 100 + 2, "the big walk ends");
    }
    let walk_cost = started.elapsed();
    println!(
        "# walk on a prefix beyond the cap: {windows} pages (harness = p95 of assets_page, both queries included), {walked} rows, total {:.1} ms, p95 of one page {:.1} ms",
        walk_cost.as_secs_f64() * 1000.0,
        the_p95(&per_page)
    );
    assert_eq!(
        walked,
        big.len(),
        "the walk of a catalog beyond the cap brings it whole"
    );
}
