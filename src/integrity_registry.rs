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
//!
//! The registration is the publication's commit point (HSP-501): the
//! seal writes the immutable, hash-named table first and registers
//! its digest here last, so a failed or concurrent publication can
//! never strand a standing anchor pointing at a table of another
//! version -- whichever registration lands last names a table that
//! was already written, under its own name. The upsert below is
//! unchanged by that protocol; only the order around it moved.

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
    ///
    /// The error is the graph client's own, which is a large variant by
    /// construction -- the graph client allows it crate-wide for the
    /// same reason.
    #[allow(clippy::result_large_err)]
    pub async fn open(
        client: Arc<GraphClient>,
    ) -> Result<Self, hodei_graph_client::GraphClientError> {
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
        the_record_of(&response.json, "q")
    }

    /// Registers the canonical manifest digest of a content digest.
    ///
    /// The write is an UPSERT on the key: registering the same content
    /// again replaces the record, because the last seal is the
    /// evidence. This registration is the commit point of the seal's
    /// publication (HSP-501): the caller has already written the
    /// hash-named table, so replacing the record can never point a
    /// reader at a table of a different version, and a failure here
    /// leaves the previous record -- and its table -- standing.
    ///
    /// The version is written as an INT LITERAL, the type the schema
    /// declares for it: a quoted value would be a string, and the
    /// answer would come back as a string, and the version of the
    /// evidence would not survive the journey.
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
             _:m <hodei.integrity.manifest.version> {version} .\n\
             _:m <hodei.integrity.manifest.digest> {manifest_digest} .\n"
        );
        let update = format!(
            "uid(m) <hodei.integrity.manifest.version> {version} .\n\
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
/// The answer of the authority has THREE verdicts, and none of them is
/// a guess:
///
/// - No node: there is no registration, and the reads take the
///   conservative strict route -- [`IntegrityManifestError::Absent`]
///   is that signal, not a refusal.
/// - One node whose version cannot be read, or whose digest is
///   missing: the authority's answer does not say what it says, and
///   the answer is a REFUSAL. A version that silently became zero
///   would be worse than a refusal: the reader would take it for an
///   obsolete version and fall back to the strict route, and nobody
///   would know that the evidence of every content of the deployment
///   had stopped being served by fragments.
/// - More than one node under one key: a contradiction of the
///   authority's contract, and a REFUSAL, never a guess of which one
///   is the truth.
fn the_record_of(
    json: &serde_json::Value,
    root: &str,
) -> Result<Option<ManifestRecord>, IntegrityManifestError> {
    let nodes = json
        .get(root)
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let node = match nodes.len() {
        0 => return Ok(None),
        1 => &nodes[0],
        // More than one node under one key is a contradiction of the
        // authority's contract: it is refused, never guessed.
        _ => {
            return Err(IntegrityManifestError::Authority(format!(
                "the authority holds {} registrations under one key",
                nodes.len()
            )));
        }
    };
    let version = the_version_of(node).ok_or_else(|| {
        IntegrityManifestError::Authority(
            "the registration does not carry a readable version of the evidence format".to_owned(),
        )
    })?;
    let digest = node
        .get("hodei.integrity.manifest.digest")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if digest.is_empty() {
        return Err(IntegrityManifestError::Authority(
            "the registration does not carry the digest of the evidence".to_owned(),
        ));
    }
    Ok(Some(ManifestRecord {
        version,
        manifest_digest: ContentDigest::sha256(digest.to_owned()),
    }))
}

/// The version of the evidence format a registration carries.
///
/// The schema declares the predicate as an int, so the answer is a
/// number. A deployment that stored it as a string answers with a
/// string, and that string is read as the version it names: the
/// version of the evidence has to survive the journey, or the reader
/// cannot tell an obsolete format from a broken answer.
fn the_version_of(node: &serde_json::Value) -> Option<u8> {
    let raw = node.get("hodei.integrity.manifest.version")?;
    let number = match raw {
        serde_json::Value::Number(number) => number.as_u64(),
        serde_json::Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }?;
    u8::try_from(number).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The digest of the evidence of a registration.
    const THE_DIGEST: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90112233445566778899aabbccddeeff";

    /// The registration as the authority answers it: one node, with the
    /// version of the evidence and the digest of its canonical bytes.
    fn the_answer(version: serde_json::Value) -> serde_json::Value {
        json!({
            "q": [{
                "hodei.integrity.manifest.key": THE_DIGEST,
                "hodei.integrity.manifest.version": version,
                "hodei.integrity.manifest.digest": THE_DIGEST,
            }]
        })
    }

    /// The version of the evidence SURVIVES the journey to the authority
    /// and back: it arrives as the version the seal used, never as the
    /// zero that would be read as an obsolete format -- and an obsolete
    /// format is the signal that sends every read back to the strict
    /// route, so a version that did not survive would silently retire
    /// the whole route.
    #[test]
    fn the_version_of_the_evidence_survives_the_journey() {
        let answer = the_answer(json!(1));
        let record = the_record_of(&answer, "q")
            .expect("the answer is read")
            .expect("the answer carries a registration");
        assert_eq!(record.version, 1, "the version survives the journey");
        assert_eq!(
            record.manifest_digest,
            ContentDigest::sha256(THE_DIGEST.to_owned()),
            "the digest of the evidence survives the journey"
        );
    }

    /// A deployment that stored the version as a string answers with a
    /// string, and that string is the version it names: the reader
    /// cannot tell an obsolete format from a broken answer, so it
    /// reads the number the string carries.
    #[test]
    fn a_version_stored_as_a_string_is_read_as_the_version_it_names() {
        let answer = the_answer(json!("1"));
        let record = the_record_of(&answer, "q")
            .expect("the answer is read")
            .expect("the answer carries a registration");
        assert_eq!(record.version, 1, "the version is read as it was written");
    }

    /// An answer that does not carry a readable version is a REFUSAL,
    /// never a version of zero: a zero would be read as an obsolete
    /// format, and the reads would fall back to the strict route
    /// without anybody noticing that the fragments had stopped being
    /// served.
    #[test]
    fn an_answer_without_a_readable_version_is_a_refusal() {
        for version in [json!(null), json!("not a version"), json!(-1), json!(300)] {
            let answer = the_answer(version.clone());
            let verdict = the_record_of(&answer, "q");
            assert!(
                matches!(verdict, Err(IntegrityManifestError::Authority(_))),
                "the answer with {version} is a refusal, not a version of zero"
            );
        }
    }

    /// No node under the key is not a refusal: it is the explicit "no
    /// evidence registered", which is the strict route's signal.
    #[test]
    fn an_answer_without_a_node_is_the_absent_signal() {
        let answer = json!({ "q": [] });
        let record = the_record_of(&answer, "q").expect("the answer is read");
        assert_eq!(record, None, "no node is the absent signal");
    }

    /// More than one node under one key is a contradiction of the
    /// authority's contract: it is refused, never guessed.
    #[test]
    fn more_than_one_node_under_one_key_is_a_refusal() {
        let node = json!({
            "hodei.integrity.manifest.key": THE_DIGEST,
            "hodei.integrity.manifest.version": 1,
            "hodei.integrity.manifest.digest": THE_DIGEST,
        });
        let answer = json!({ "q": [node.clone(), node] });
        let verdict = the_record_of(&answer, "q");
        assert!(
            matches!(verdict, Err(IntegrityManifestError::Authority(_))),
            "two registrations under one key are refused, never guessed"
        );
    }
}
