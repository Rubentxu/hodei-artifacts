//! The authority of the per-fragment evidence, over the deployment's
//! durable graph.
//!
//! The registration of a manifest is the ANCHOR of the evidence: it
//! names the canonical bytes of the manifest that the platform sealed
//! for a content, and it lives in the deployment's authority -- the
//! graph -- and NOT in the byte store. That difference is the whole
//! point: whoever can rewrite a block of the content can rewrite the
//! hash the table declares for it, but the rewritten manifest is not
//! the bytes that were registered, and the read is a refusal before a
//! byte of the content moves.
//!
//! The registrations live in the SAME graph as the rest of the
//! deployment's metadata, under their OWN namespace
//! (`hodei.integrity.manifest.*`) and their own type. There is no
//! second database, and the schema this adapter declares is additive
//! and idempotent: it never touches the versioned schema of the graph.
//!
//! What the authority answers:
//!
//! - [`ManifestAuthority::the_manifest_record`]: the registration of a
//!   content digest, or `None` when there is none -- the explicit "no
//!   evidence registered", which the reads take as the conservative
//!   strict route's signal.
//! - [`ManifestAuthority::register_the_manifest`]: the registration
//!   itself, written after the seal's verdicts. Registering the same
//!   content again replaces the record: the last seal is the evidence.

use std::sync::Arc;

use async_trait::async_trait;
use hodei_evidence::ContentDigest;
use hodei_graph_client::{
    GraphClient, GraphMutationBlock, GraphMutationPort, GraphUpsertTransaction, dql_string,
};
use hodei_hub::integrity_manifest::{IntegrityManifestError, ManifestAuthority, ManifestRecord};

/// The Dgraph type of the registrations.
const THE_TYPE: &str = "HodeiIntegrityManifest";

/// The schema of the registrations: additive, idempotent, and its own
/// namespace.
pub fn the_schema_dql() -> String {
    let mut ddl = String::new();
    for (predicate, kind, index) in [
        (
            "hodei.integrity.manifest.key",
            "string",
            "@index(exact) @upsert",
        ),
        ("hodei.integrity.manifest.version", "int", "@index(int)"),
        ("hodei.integrity.manifest.digest", "string", "@index(exact)"),
    ] {
        ddl.push_str(predicate);
        ddl.push_str(": ");
        ddl.push_str(kind);
        if !index.is_empty() {
            ddl.push(' ');
            ddl.push_str(index);
        }
        ddl.push_str(" .\n");
    }
    ddl.push_str(&format!("type {THE_TYPE} {{\n"));
    for field in "key version digest".split_whitespace() {
        ddl.push_str(&format!("hodei.integrity.manifest.{field}\n"));
    }
    ddl.push_str("}\n");
    ddl
}

/// The authority of the per-fragment evidence, over the graph.
#[derive(Debug)]
pub struct DgraphManifestAuthority {
    client: Arc<GraphClient>,
}

impl DgraphManifestAuthority {
    /// Opens the authority over an already connected and authenticated
    /// client, declaring its own additive schema.
    pub async fn open(client: Arc<GraphClient>) -> Result<Self, hodei_graph_client::GraphClientError> {
        client.alter_schema(&the_schema_dql()).await?;
        Ok(Self { client })
    }
}

#[async_trait]
impl ManifestAuthority for DgraphManifestAuthority {
    /// The registration of a content digest, when the authority has one.
    async fn the_manifest_record(
        &self,
        digest: &ContentDigest,
    ) -> Result<Option<ManifestRecord>, IntegrityManifestError> {
        let query = format!(
            "{{ q(func: eq(hodei.integrity.manifest.key, {})) {{ \
             hodei.integrity.manifest.key hodei.integrity.manifest.version \
             hodei.integrity.manifest.digest }} }}",
            dql_string(&digest.value)
        );
        let response = self
            .client
            .execute_dql(&query)
            .await
            .map_err(|error| IntegrityManifestError::Authority(error.to_string()))?;
        Ok(the_record_of(&response.json, "q"))
    }

    /// Registers the canonical manifest digest of a content digest.
    ///
    /// The write is an UPSERT on the key: registering the same content
    /// again replaces the record, because the last seal is the
    /// evidence.
    async fn register_the_manifest(
        &self,
        digest: &ContentDigest,
        record: ManifestRecord,
    ) -> Result<(), IntegrityManifestError> {
        let key = dql_string(&digest.value);
        let version = record.version;
        let manifest_digest = dql_string(&record.manifest_digest.value);
        let create = format!(
            "_:m <dgraph.type> \"{THE_TYPE}\" .\n\
             _:m <hodei.integrity.manifest.key> {key} .\n\
             _:m <hodei.integrity.manifest.version> \"{version}\" .\n\
             _:m <hodei.integrity.manifest.digest> {manifest_digest} .\n"
        );
        let update = format!(
            "uid(m) <hodei.integrity.manifest.version> \"{version}\" .\n\
             uid(m) <hodei.integrity.manifest.digest> {manifest_digest} .\n"
        );
        let transaction = GraphUpsertTransaction {
            query: format!("{{ m as var(func: eq(hodei.integrity.manifest.key, {key})) }}"),
            blocks: vec![
                GraphMutationBlock::set_if("eq(len(m), 0)", create),
                GraphMutationBlock::set_if("eq(len(m), 1)", update),
            ],
            commit_now: true,
        };
        self.client
            .upsert(transaction)
            .await
            .map_err(|error| IntegrityManifestError::Authority(error.to_string()))?;
        Ok(())
    }
}

/// The registration the answer carries, when it carries one.
///
/// More than one node under one key is a contradiction of the
/// authority's contract: it is refused, never guessed.
fn the_record_of(json: &serde_json::Value, root: &str) -> Option<ManifestRecord> {
    let nodes = json
        .get(root)
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let node = match nodes.len() {
        0 => return None,
        1 => &nodes[0],
        // More than one node under one key is a contradiction of the
        // authority's contract: it is refused, never guessed.
        _ => return None,
    };
    let version = node
        .get("hodei.integrity.manifest.version")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or_default();
    let digest = node
        .get("hodei.integrity.manifest.digest")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if digest.is_empty() {
        return None;
    }
    Some(ManifestRecord {
        version: u8::try_from(version).unwrap_or_default(),
        manifest_digest: ContentDigest::sha256(digest.to_owned()),
    })
}
