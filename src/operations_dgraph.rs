//! The durable ledger of the operations the administrative surface
//! starts, over the graph authority.
//!
//! The memory table of [`crate::operations`] is the reference of the
//! transitions; this adapter keeps the SAME rows, the SAME states and the
//! SAME idempotence in the graph, so the identity of an operation survives
//! a process and a caller that loses the connection reads the truth after
//! the restart. Every write is a guarded upsert: the condition re-reads
//! the state inside the committing transaction, so a writer that lost a
//! race changes nothing, and the answer is verified by reading the row
//! back, never by trusting a response snapshot.
//!
//! The DDL slice is additive and its own: this adapter never touches a
//! predicate another slice owns.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hodei_graph_client::port::{GraphMutationBlock, GraphMutationPort, GraphUpsertTransaction};
use hodei_graph_client::schema::dql_string;
use hodei_graph_client::{GraphClient, GraphClientError};
use serde_json::Value;

use crate::operations::{
    LedgerFailure, OperationFailure, OperationKind, OperationLedger, OperationRecord,
    OperationState, PutOutcome,
};

/// How many attempts a guarded write may lose before giving up. Every
/// attempt re-reads and re-decides, so a burst of contenders resolves one
/// serialized round each.
const MAX_WRITE_ATTEMPTS: usize = 8;

/// Base delay of the conflict backoff; it grows per conflict round.
const RETRY_BASE: std::time::Duration = std::time::Duration::from_millis(10);

/// The node type of one operation row.
pub const OPERATION_TYPE: &str = "HodeiApiOperation";

/// The DDL slice of this adapter: additive predicates and types, applied
/// idempotently after the versioned schema boot. It never touches a
/// predicate another slice owns.
pub const OPERATIONS_SCHEMA_DQL: &str = "
hodei.operation.key: string @index(exact) @upsert .
hodei.operation.account: string @index(exact) .
hodei.operation.kind: string @index(exact) .
hodei.operation.state: string @index(exact) .
hodei.operation.body_digest: string .
hodei.operation.payload: string .
hodei.operation.result: string .
hodei.operation.failure: string .
hodei.operation.retryable: string .
hodei.operation.lease_owner: string .
hodei.operation.lease_until: datetime .
hodei.operation.created_at: datetime .
hodei.operation.updated_at: datetime .
type HodeiApiOperation {
  hodei.operation.key
  hodei.operation.account
  hodei.operation.kind
  hodei.operation.state
  hodei.operation.body_digest
  hodei.operation.payload
  hodei.operation.result
  hodei.operation.failure
  hodei.operation.retryable
  hodei.operation.lease_owner
  hodei.operation.lease_until
  hodei.operation.created_at
  hodei.operation.updated_at
}
";

/// The predicates one row read answers with.
const ROW_FIELDS: &str = "
hodei.operation.key
hodei.operation.account
hodei.operation.kind
hodei.operation.state
hodei.operation.body_digest
hodei.operation.payload
hodei.operation.result
hodei.operation.failure
hodei.operation.retryable
hodei.operation.lease_owner
hodei.operation.lease_until
hodei.operation.created_at
hodei.operation.updated_at
";

/// The durable ledger of the operations, over a connected client.
pub struct DgraphOperationLedger {
    client: Arc<GraphClient>,
}

impl DgraphOperationLedger {
    /// Opens the ledger on a connected client, applying its additive DDL
    /// slice idempotently.
    pub async fn open(client: Arc<GraphClient>) -> Result<Self, LedgerFailure> {
        alter_retrying(&client, OPERATIONS_SCHEMA_DQL).await?;
        Ok(Self { client })
    }

    /// Reads one row by identity, or `None` when nobody said it.
    /// Duplicate rows for one keyed identity are corruption: the
    /// `@upsert` index exists so that cannot happen, and a graph that did
    /// it anyway is not read as if it were fine.
    async fn read_row(&self, identity: &str) -> Result<Option<OperationRecord>, LedgerFailure> {
        let query = format!(
            "{{ q(func: eq(hodei.operation.key, {key})) {{ {fields} }} }}",
            key = dql_string(identity),
            fields = ROW_FIELDS,
        );
        let answer = query_dql(&self.client, &query).await?;
        let rows = answer
            .get("q")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        match rows.len() {
            0 => Ok(None),
            1 => Ok(Some(row_of(&rows[0], identity)?)),
            n => Err(LedgerFailure::Inconsistent(format!(
                "{n} operation rows carry the key '{identity}'"
            ))),
        }
    }

    /// Whether the row changed the way the caller asked, read back AFTER
    /// the commit: the answer is the row's truth, never a snapshot.
    async fn changed_to(
        &self,
        identity: &str,
        owner: &str,
        state: &str,
    ) -> Result<bool, LedgerFailure> {
        let after = self.read_row(identity).await?;
        Ok(after.is_some_and(|row| {
            let held = row.lease_owner.as_deref();
            let held = if owner.is_empty() {
                // A close releases the lease: the graph deletes the
                // predicate, and the absence IS the release.
                held.is_none() || held == Some("")
            } else {
                held == Some(owner)
            };
            row.state.as_str() == state && held
        }))
    }
}

#[async_trait]
impl OperationLedger for DgraphOperationLedger {
    async fn put(&self, record: &OperationRecord) -> Result<PutOutcome, LedgerFailure> {
        let existing = self.read_row(&record.identity).await?;
        if let Some(row) = existing {
            return Ok(PutOutcome::Existing(Box::new(row)));
        }
        let query = format!(
            "{{\n  iv as var(func: eq(hodei.operation.key, {key}))\n}}",
            key = dql_string(&record.identity),
        );
        let row = row_nquads(record, "_:operation");
        write_retrying(&self.client, &|| GraphUpsertTransaction {
            query: query.clone(),
            blocks: vec![GraphMutationBlock::set_if("eq(len(iv), 0)", row.clone())],
            commit_now: true,
        })
        .await?;
        let standing = self.read_row(&record.identity).await?;
        match standing {
            Some(row) if row.state == OperationState::Accepted => Ok(PutOutcome::Created),
            Some(row) => Ok(PutOutcome::Existing(Box::new(row))),
            None => Err(LedgerFailure::Inconsistent(
                "the said operation row is not readable back".into(),
            )),
        }
    }

    async fn read(&self, identity: &str) -> Result<Option<OperationRecord>, LedgerFailure> {
        self.read_row(identity).await
    }

    async fn take(
        &self,
        identity: &str,
        owner: &str,
        lease_until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Option<OperationRecord>, LedgerFailure> {
        let claimable = format!(
            "(eq(hodei.operation.state, \"accepted\") OR \
             (eq(hodei.operation.state, \"running\") AND le(hodei.operation.lease_until, {now})) OR \
             (eq(hodei.operation.state, \"interrupted\") AND le(hodei.operation.lease_until, {now})))",
            now = dql_string(&rfc3339(now)),
        );
        let query = format!(
            "{{\n  claimable as var(func: eq(hodei.operation.key, {key})) @filter({condition})\n}}",
            key = dql_string(identity),
            condition = claimable,
        );
        let write = format!(
            "uid(claimable) <hodei.operation.state> \"running\" .\n\
             uid(claimable) <hodei.operation.lease_owner> {owner} .\n\
             uid(claimable) <hodei.operation.lease_until> {until} .\n\
             uid(claimable) <hodei.operation.updated_at> {at} .\n",
            owner = dql_string(owner),
            until = dql_string(&rfc3339(lease_until)),
            at = dql_string(&rfc3339(now)),
        );
        write_retrying(&self.client, &|| GraphUpsertTransaction {
            query: query.clone(),
            blocks: vec![GraphMutationBlock::set_if(
                "eq(len(claimable), 1)",
                write.clone(),
            )],
            commit_now: true,
        })
        .await?;
        if self.changed_to(identity, owner, "running").await? {
            Ok(self.read_row(identity).await?)
        } else {
            Ok(None)
        }
    }

    async fn finish(
        &self,
        identity: &str,
        owner: &str,
        state: OperationState,
        result: Option<Value>,
        failure: Option<OperationFailure>,
        now: DateTime<Utc>,
    ) -> Result<Option<OperationRecord>, LedgerFailure> {
        let query = format!(
            "{{\n  closeable as var(func: eq(hodei.operation.key, {key})) \
             @filter(eq(hodei.operation.state, \"running\") AND eq(hodei.operation.lease_owner, {owner}))\n}}",
            key = dql_string(identity),
            owner = dql_string(owner),
        );
        let mut write = format!(
            "uid(closeable) <hodei.operation.state> {state} .\n\
             uid(closeable) <hodei.operation.updated_at> {at} .\n",
            state = dql_string(state.as_str()),
            at = dql_string(&rfc3339(now)),
        );
        if let Some(result) = result {
            write.push_str(&format!(
                "uid(closeable) <hodei.operation.result> {result} .\n",
                result = dql_string(&result.to_string()),
            ));
        }
        if let Some(failure) = failure {
            write.push_str(&format!(
                "uid(closeable) <hodei.operation.failure> {reason} .\n\
                 uid(closeable) <hodei.operation.retryable> {retryable} .\n",
                reason = dql_string(&failure.reason),
                retryable = dql_string(
                    &failure
                        .retryable
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "unknown".to_string()),
                ),
            ));
        }
        // The lease goes with the answer: an empty string value is a
        // deletion in the graph, so the predicates are deleted by name.
        let release = "uid(closeable) <hodei.operation.lease_owner> * .\n\
                       uid(closeable) <hodei.operation.lease_until> * .\n"
            .to_string();
        write_retrying(&self.client, &|| GraphUpsertTransaction {
            query: query.clone(),
            blocks: vec![GraphMutationBlock {
                cond: Some("eq(len(closeable), 1)".to_string()),
                set_nquads: write.clone(),
                delete_nquads: release.clone(),
            }],
            commit_now: true,
        })
        .await?;
        if self.changed_to(identity, "", state.as_str()).await? {
            self.read_row(identity).await
        } else {
            Ok(None)
        }
    }

    async fn declare_interrupted(
        &self,
        identity: &str,
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<OperationRecord>, LedgerFailure> {
        // A terminal row is what it is, a row under a live lease
        // belongs to its owner, and a row already interrupted stays as
        // it is: only a row a restart left behind is declared.
        let query = format!(
            "{{\n  declarable as var(func: eq(hodei.operation.key, {key})) \
             @filter(NOT eq(hodei.operation.state, \"completed\") AND \
                     NOT eq(hodei.operation.state, \"failed\") AND \
                     NOT eq(hodei.operation.state, \"interrupted\") AND \
                     (NOT has(hodei.operation.lease_until) OR le(hodei.operation.lease_until, {now})))\n}}",
            key = dql_string(identity),
            now = dql_string(&rfc3339(now)),
        );
        let write = format!(
            "uid(declarable) <hodei.operation.state> \"interrupted\" .\n\
             uid(declarable) <hodei.operation.failure> {reason} .\n\
             uid(declarable) <hodei.operation.retryable> \"unknown\" .\n\
             uid(declarable) <hodei.operation.updated_at> {at} .\n",
            reason = dql_string(reason),
            at = dql_string(&rfc3339(now)),
        );
        // The dead lease goes with the declaration: an empty string
        // value is a deletion in the graph, so the predicates are
        // deleted by name.
        let release = "uid(declarable) <hodei.operation.lease_owner> * .\n\
                       uid(declarable) <hodei.operation.lease_until> * .\n"
            .to_string();
        write_retrying(&self.client, &|| GraphUpsertTransaction {
            query: query.clone(),
            blocks: vec![GraphMutationBlock {
                cond: Some("eq(len(declarable), 1)".to_string()),
                set_nquads: write.clone(),
                delete_nquads: release.clone(),
            }],
            commit_now: true,
        })
        .await?;
        if self.changed_to(identity, "", "interrupted").await? {
            self.read_row(identity).await
        } else {
            Ok(None)
        }
    }

    async fn resume_set(&self, now: DateTime<Utc>) -> Result<Vec<OperationRecord>, LedgerFailure> {
        let query = format!(
            "{{ q(func: type({kind})) @filter({condition}) {{ {fields} }} }}",
            kind = OPERATION_TYPE,
            condition = format!(
                "(eq(hodei.operation.state, \"accepted\") OR \
                 (eq(hodei.operation.state, \"running\") AND le(hodei.operation.lease_until, {now})) OR \
                 (eq(hodei.operation.state, \"interrupted\") AND le(hodei.operation.lease_until, {now})))",
                now = dql_string(&rfc3339(now)),
            ),
            fields = ROW_FIELDS,
        );
        let answer = query_dql(&self.client, &query).await?;
        let rows = answer
            .get("q")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        rows.iter().map(|node| row_of(node, "")).collect()
    }

    async fn list_by_kind(
        &self,
        account: &str,
        kind: OperationKind,
        limit: usize,
    ) -> Result<Vec<OperationRecord>, LedgerFailure> {
        // The account's rows of one kind, newest first, in one bounded
        // read. Whether the bound may have hidden older rows is the
        // caller's to say, from whether the batch came back full.
        let query = format!(
            "{{ q(func: eq(hodei.operation.account, {account}), orderdesc: hodei.operation.updated_at, first: {limit}) @filter(eq(hodei.operation.kind, {kind})) {{ {fields} }} }}",
            account = dql_string(account),
            kind = dql_string(kind.as_str()),
            limit = limit,
            fields = ROW_FIELDS,
        );
        let answer = query_dql(&self.client, &query).await?;
        let rows = answer
            .get("q")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        rows.iter().map(|node| row_of(node, "")).collect()
    }

    async fn prune(
        &self,
        now: DateTime<Utc>,
        retention_secs: u64,
        limit: usize,
    ) -> Result<usize, LedgerFailure> {
        let horizon = now - chrono::Duration::seconds(retention_secs.min(i64::MAX as u64) as i64);
        let query = format!(
            "{{\n  gone as var(func: type({kind})) @filter(\
             (eq(hodei.operation.state, \"completed\") OR eq(hodei.operation.state, \"failed\")) \
             AND le(hodei.operation.updated_at, {horizon}))\n}}",
            kind = OPERATION_TYPE,
            horizon = dql_string(&rfc3339(horizon)),
        );
        let delete = "uid(gone) * * .\n".to_string();
        let answer = write_retrying(&self.client, &|| GraphUpsertTransaction {
            query: query.clone(),
            blocks: vec![GraphMutationBlock {
                cond: None,
                set_nquads: String::new(),
                delete_nquads: delete.clone(),
            }],
            commit_now: true,
        })
        .await?;
        let removed = answer
            .get("gone")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0)
            .min(limit);
        Ok(removed)
    }
}

/// The N-Quads that write one operation row as a blank node.
fn row_nquads(record: &OperationRecord, node: &str) -> String {
    let payload = serde_json::to_string(&record.payload).unwrap_or_else(|_| "null".to_string());
    format!(
        "{node} <dgraph.type> \"{kind}\" .\n\
         {node} <hodei.operation.key> {key} .\n\
         {node} <hodei.operation.account> {account} .\n\
         {node} <hodei.operation.kind> {op_kind} .\n\
         {node} <hodei.operation.state> {state} .\n\
         {node} <hodei.operation.body_digest> {digest} .\n\
         {node} <hodei.operation.payload> {payload} .\n\
         {node} <hodei.operation.created_at> {created} .\n\
         {node} <hodei.operation.updated_at> {updated} .\n",
        kind = OPERATION_TYPE,
        key = dql_string(&record.identity),
        account = dql_string(&record.account),
        op_kind = dql_string(record.kind.as_str()),
        state = dql_string(record.state.as_str()),
        digest = dql_string(&record.body_digest),
        payload = dql_string(&payload),
        created = dql_string(&rfc3339(record.created_at)),
        updated = dql_string(&rfc3339(record.updated_at)),
    )
}

/// The row a graph node answers with.
fn row_of(node: &Value, identity: &str) -> Result<OperationRecord, LedgerFailure> {
    let state = text_of(node, "hodei.operation.state").unwrap_or_default();
    let kind_text = text_of(node, "hodei.operation.kind").unwrap_or_default();
    let kind = OperationKind::of_wire(&kind_text).ok_or_else(|| {
        LedgerFailure::Inconsistent(format!("the operation {identity} names no known kind"))
    })?;
    let state = match state.as_str() {
        "accepted" => OperationState::Accepted,
        "running" => OperationState::Running,
        "completed" => OperationState::Completed,
        "failed" => OperationState::Failed,
        "interrupted" => OperationState::Interrupted,
        other => {
            return Err(LedgerFailure::Inconsistent(format!(
                "the operation {identity} names the unknown state '{other}'"
            )));
        }
    };
    let payload = text_of(node, "hodei.operation.payload")
        .and_then(|text| serde_json::from_str(&text).ok())
        .ok_or_else(|| {
            LedgerFailure::Inconsistent(format!("the operation {identity} has no payload"))
        })?;
    let result =
        text_of(node, "hodei.operation.result").and_then(|text| serde_json::from_str(&text).ok());
    let failure = text_of(node, "hodei.operation.failure").map(|reason| OperationFailure {
        reason,
        retryable: match text_of(node, "hodei.operation.retryable").as_deref() {
            Some("true") => Some(true),
            Some("false") => Some(false),
            _ => None,
        },
    });
    Ok(OperationRecord {
        identity: text_of(node, "hodei.operation.key").unwrap_or_else(|| identity.to_string()),
        account: text_of(node, "hodei.operation.account").unwrap_or_default(),
        principal: String::new(),
        kind,
        body_digest: text_of(node, "hodei.operation.body_digest").unwrap_or_default(),
        state,
        payload,
        result,
        failure,
        lease_owner: text_of(node, "hodei.operation.lease_owner").filter(|s| !s.is_empty()),
        lease_until: datetime_of(node, "hodei.operation.lease_until"),
        created_at: datetime_of(node, "hodei.operation.created_at").unwrap_or_default(),
        updated_at: datetime_of(node, "hodei.operation.updated_at").unwrap_or_default(),
    })
}

fn text_of(node: &Value, predicate: &str) -> Option<String> {
    node.get(predicate)
        .and_then(Value::as_str)
        .map(String::from)
}

fn datetime_of(node: &Value, predicate: &str) -> Option<DateTime<Utc>> {
    node.get(predicate)
        .and_then(Value::as_str)
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|instant| instant.with_timezone(&Utc))
}

fn rfc3339(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

/// Runs one DQL query and answers its data, refusing the error arrays
/// the wire may carry.
async fn query_dql(client: &GraphClient, query: &str) -> Result<Value, LedgerFailure> {
    let response = client
        .execute_dql(query)
        .await
        .map_err(|error| LedgerFailure::Unavailable(error.to_string()))?;
    require_no_errors(&response.json)?;
    Ok(response.json)
}

/// Refuses the error arrays the wire may carry inside a data answer.
fn require_no_errors(answer: &Value) -> Result<(), LedgerFailure> {
    let text = answer.get("errors").and_then(Value::as_array);
    if text.is_some_and(|errors| !errors.is_empty()) {
        return Err(LedgerFailure::Unavailable(format!(
            "{:?}",
            answer["errors"]
        )));
    }
    Ok(())
}

/// Applies one upsert transaction built per attempt, retrying the
/// conflicts the server reports. A retry re-runs the whole transaction:
/// the query inside it revalidates the state, so a retry never writes
/// over a change it did not see.
async fn write_retrying(
    client: &GraphClient,
    build: &(dyn Fn() -> GraphUpsertTransaction + Send + Sync),
) -> Result<Value, LedgerFailure> {
    let mut last = String::new();
    for attempt in 1..=MAX_WRITE_ATTEMPTS {
        match client.upsert(build()).await {
            Ok(response) => {
                require_no_errors(&response.json)?;
                return Ok(response.json);
            }
            Err(GraphClientError::UpsertConflict { detail }) if attempt < MAX_WRITE_ATTEMPTS => {
                last = detail;
                tokio::time::sleep(RETRY_BASE * attempt as u32).await;
            }
            Err(error) => return Err(LedgerFailure::Unavailable(error.to_string())),
        }
    }
    Err(LedgerFailure::Unavailable(format!(
        "the write kept conflicting after {MAX_WRITE_ATTEMPTS} attempts: {last}"
    )))
}

/// Applies one additive DDL slice with the bounded retry of the adapter.
async fn alter_retrying(client: &GraphClient, dql: &str) -> Result<(), LedgerFailure> {
    let mut last = String::new();
    for attempt in 1..=MAX_WRITE_ATTEMPTS {
        match client.alter_schema(dql).await {
            Ok(()) => return Ok(()),
            Err(error) if attempt < MAX_WRITE_ATTEMPTS => {
                last = error.to_string();
                tokio::time::sleep(RETRY_BASE * attempt as u32).await;
            }
            Err(error) => return Err(LedgerFailure::Unavailable(error.to_string())),
        }
    }
    Err(LedgerFailure::Unavailable(format!(
        "the schema slice kept failing after {MAX_WRITE_ATTEMPTS} attempts: {last}"
    )))
}
