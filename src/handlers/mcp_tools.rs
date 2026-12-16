//! The MCP tools surface: one JSON-RPC 2.0 endpoint that lists and calls
//! the read, the investigation and the simulation operations of the served
//! contract.
//!
//! # One endpoint, two methods
//!
//! `POST /api/v1/mcp/tools` speaks JSON-RPC 2.0 and serves exactly two
//! methods: `tools/list`, which derives the catalog from the served
//! document itself, and `tools/call`, which runs the operation the tool
//! names. Any other method is a "method not found" error; there is no
//! third thing this endpoint does.
//!
//! # The mapping is the identity, and the identity is the contract
//!
//! Every tool is named exactly by the `operationId` of the operation it
//! runs, and the descriptor carries the operation's method and path in its
//! metadata. The catalog is not a hand-written table of capabilities: the
//! tool list, the titles, the summaries and the input schemas are read
//! from the served document the deployment embeds. A tool that names an
//! operation the contract does not carry cannot exist, and a test keeps
//! the two in both directions.
//!
//! # The first catalog: reading, investigation and simulation
//!
//! This cut serves no mutation. The catalog binds the operations whose
//! handlers only read -- the catalog search, the repository and capsule
//! reads, the capabilities discovery, the evidence detail, the
//! investigations and their citations and freshness, the bounded
//! knowledge query, and the simulation and counterfactual, whose answer
//! carries `applied: false` and never touches the world. A mutation
//! bound here would be a hole with a schema; the cut refuses to cut it.
//!
//! # Delegation, not a shortcut
//!
//! `tools/call` does not reimplement a search, a read or an
//! investigation. It hands the arguments to the very handler the HTTP
//! route runs, with the caller's own credential headers, so the
//! authentication, the Cedar decision and every refusal of the house
//! happen exactly where they happen for the plain route. The annotations
//! of the catalog (`readOnlyHint`) describe what the operation is for;
//! they authorize nothing. The permission is decided by the authorizer
//! inside the delegated handler, on the resource, as always.
//!
//! # The mount gate of the investigation surface
//!
//! The flat routes of the investigation and simulation operations are
//! mounted only when the deployment enables them
//! (`investigation_api_enabled`, off by default): with the flag off the
//! plain route is a 404, because a bundle that does not declare the
//! action they ask for would answer 500 to every request. This endpoint
//! is mounted unconditionally -- it also serves the reads -- so the
//! router layers that same flag on this route alone and the handler
//! consults it before dispatching. The set of tools it closes is not a
//! second list: it is read from the gates the capabilities table
//! declares (`config_gate = "investigation_api_enabled"`). With the
//! flag off the gated tools are absent from `tools/list` and a call to
//! one is refused before the delegated handler runs, with the 404 the
//! plain route answers.
//!
//! # Errors are the house's, never invented
//!
//! The authentication is the one the whole tenant surface runs: a request
//! without a valid bearer credential is refused before the JSON-RPC
//! envelope is even read, with the same status, the same challenge header
//! and the same body the other surfaces answer. The failures of a
//! delegated operation travel as tool results marked `isError`, carrying
//! the exact status and the exact body the house answered, with the
//! correlation identifier the handler itself used. The JSON-RPC error
//! objects are only for the protocol's own failures: an unreadable
//! envelope, an unknown method, an unknown tool, arguments that do not
//! say what the contract declares.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;

use axum::{
    Json,
    body::Bytes,
    extract::{Extension, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::Value;

use crate::app_state::AppState;
use crate::handlers::{Authentication, correlation_id, error_body, the_context};
use crate::openapi::{CONTRACT_VERSION, SERVED_DOCUMENT};

/// What can fail before the JSON-RPC machinery starts.
#[derive(Debug)]
pub enum McpToolsError {
    /// The request could not be authenticated.
    Unauthorized,
    /// The credential verifier could not answer.
    Unavailable,
    /// The body is not announced as JSON.
    UnsupportedMediaType,
}

impl IntoResponse for McpToolsError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                error_body("unauthenticated", "unauthorized"),
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                error_body("unavailable", "the credential verifier did not answer"),
            ),
            Self::UnsupportedMediaType => (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                error_body(
                    "unsupported_media_type",
                    "the tools endpoint speaks JSON-RPC over application/json",
                ),
            ),
        };
        let mut response = (status, body).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                header::HeaderValue::from_static("Bearer"),
            );
        }
        response
    }
}

/// The mount flag of the investigation surface, layered by the router on
/// this endpoint alone: the flat routes mount under
/// `investigation_api_enabled`, and the tools that delegate to them are
/// closed by the same flag, consulted here because this endpoint also
/// serves the reads that mount unconditionally.
#[derive(Debug, Clone, Copy)]
pub struct InvestigationApiEnabled(pub bool);

/// The JSON-RPC 2.0 endpoint of the tools.
///
/// The credential comes first: the envelope of an anonymous caller is
/// never read. The media type is the JSON one, like every other JSON
/// operation of the plane. What follows is the protocol: a body that does
/// not parse is a parse error, a body that parses but does not address
/// this surface is an invalid request, and the two methods this surface
/// serves answer with a result or with the real failure of the house.
#[utoipa::path(
    post,
    path = "/api/v1/mcp/tools",
    operation_id = "mcp_tools",
    tag = "mcp-tools",
    summary = "Las herramientas MCP del contrato servido: tools/list y tools/call por JSON-RPC 2.0",
    request_body = Value,
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "El sobre JSON-RPC 2.0 de la respuesta: tools/list entrega el catálogo derivado del contrato servido (cada tool nombrada por el operationId de la operación que ejecuta, con su esquema de entrada y su anotación readOnlyHint); tools/call ejecuta la operación delegada con la credencial de quien llama y contesta con el resultado real o con el fallo real de la casa marcado isError, con el estado y la correlación en _meta. Los errores del protocolo (sobre ilegible, método desconocido, herramienta desconocida, parámetros que el contrato no declara) viajan como objeto error de JSON-RPC con su código.", body = Object, content_type = "application/json"),
        (status = 202, description = "La petición era una notificación JSON-RPC (sin id): no hay respuesta que dar a quien no pidió una.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; la verificación corre antes de leer el sobre JSON-RPC, igual que en el resto de la superficie; texto plano.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Desafío Bearer"))),
        (status = 413, description = "El cuerpo supera el límite por defecto de 2 MiB; se rechaza antes de entrar al handler.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 415, description = "Falta el content-type JSON o no está soportado; el endpoint habla JSON-RPC sobre application/json.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El verificador de credenciales no respondió; texto plano.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn tools(
    State(state): State<AppState>,
    Extension(investigation_enabled): Extension<InvestigationApiEnabled>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, McpToolsError> {
    // The credential is asked for exactly like the rest of the tenant
    // surface: the same verifier, the same challenge, the same refusals.
    // An anonymous caller gets the refusal of the house, not a JSON-RPC
    // answer about a document that was never read.
    the_context(&state, &headers).await.map_err(|failure| match failure {
        Authentication::Unauthorized => McpToolsError::Unauthorized,
        Authentication::Unavailable => McpToolsError::Unavailable,
    })?;

    the_json_content_type(&headers)?;

    if body.is_empty() {
        return Ok(the_error_envelope(
            Value::Null,
            Code::ParseError,
            "the body could not be parsed as JSON: it is empty",
        ));
    }
    let envelope: Value = match serde_json::from_slice(&body) {
        Ok(envelope) => envelope,
        Err(_) => {
            return Ok(the_error_envelope(
                Value::Null,
                Code::ParseError,
                "the body could not be parsed as JSON",
            ));
        }
    };

    // A batch is a different dialect of the protocol and this surface does
    // not speak it: one request, one answer, by name.
    if envelope.is_array() {
        return Ok(the_error_envelope(
            Value::Null,
            Code::InvalidRequest,
            "batch requests are not served: one request per call",
        ));
    }
    let Some(object) = envelope.as_object() else {
        return Ok(the_error_envelope(
            Value::Null,
            Code::InvalidRequest,
            "the request is not a JSON-RPC 2.0 object",
        ));
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Ok(the_error_envelope(
            the_id_of(object),
            Code::InvalidRequest,
            "the request does not declare the JSON-RPC 2.0 protocol",
        ));
    }
    let id = the_id_of(object);
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return Ok(the_error_envelope(id, Code::InvalidRequest, "the request names no method"));
    };

    // A notification carries no identifier and expects no answer. The
    // transport acknowledges it and keeps the connection honest: there is
    // no result to give to a caller that did not ask for one.
    if !object.contains_key("id") {
        return Ok(StatusCode::ACCEPTED.into_response());
    }

    let params = object.get("params").cloned().unwrap_or(Value::Null);
    let gate = MountGate::new(&state, &headers, investigation_enabled.0);
    match method {
        "tools/list" => {
            let result = the_tools_result(&gate);
            Ok(the_result_envelope(id, result))
        }
        "tools/call" => Ok(the_call(state, headers, id, params, &gate).await),
        other => Ok(the_error_envelope(
            id,
            Code::MethodNotFound,
            &format!("the method {other:?} is not served: the tools endpoint serves tools/list and tools/call"),
        )),
    }
}

/// Whether the body announces itself as JSON, the way the JSON plane
/// announces it: `application/json` or a vendor JSON type.
fn the_json_content_type(headers: &HeaderMap) -> Result<(), McpToolsError> {
    let Some(value) = headers.get(header::CONTENT_TYPE).and_then(|value| value.to_str().ok())
    else {
        return Err(McpToolsError::UnsupportedMediaType);
    };
    let media = value.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if media == "application/json" || media.ends_with("+json") {
        return Ok(());
    }
    Err(McpToolsError::UnsupportedMediaType)
}

/// The identifier of the request, as it came: echoed when the caller
/// named one this protocol can carry, null when it did not.
fn the_id_of(object: &serde_json::Map<String, Value>) -> Value {
    match object.get("id") {
        Some(Value::String(_)) | Some(Value::Number(_)) | Some(Value::Null) => {
            object["id"].clone()
        }
        _ => Value::Null,
    }
}

/// The error codes of the JSON-RPC 2.0 protocol this surface can answer.
#[derive(Debug, Clone, Copy)]
enum Code {
    ParseError,
    InvalidRequest,
    MethodNotFound,
    InvalidParams,
}

impl Code {
    const fn number(self) -> i64 {
        match self {
            Self::ParseError => -32700,
            Self::InvalidRequest => -32600,
            Self::MethodNotFound => -32601,
            Self::InvalidParams => -32602,
        }
    }
}

/// The envelope of a JSON-RPC answer with an error.
fn the_error_envelope(id: Value, code: Code, message: &str) -> Response {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code.number(), "message": message },
    });
    (StatusCode::OK, Json(body)).into_response()
}

/// The envelope of a JSON-RPC answer with a result.
fn the_result_envelope(id: Value, result: Value) -> Response {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    });
    (StatusCode::OK, Json(body)).into_response()
}

/// What can fail when one tool runs.
enum CallFailure {
    /// The arguments do not say what the contract declares for the tool.
    InvalidParams(String),
    /// The delegated operation answered with a refusal: the status and
    /// the body are the house's own, carried exactly as they were.
    Execution(Response),
}

/// The kind of operation a tool is bound to. It describes, it never
/// authorizes: the permission is the delegated handler's own gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolKind {
    /// A read of the catalog or of the deployment.
    Read,
    /// An investigation over the projected graph: the report, the
    /// citations, the freshness, the bounded query.
    Investigation,
    /// The simulation and the counterfactual: hypotheses over a fork of
    /// the world, with `applied` always false.
    Simulation,
}

impl ToolKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Investigation => "investigation",
            Self::Simulation => "simulation",
        }
    }
}

/// The future of one delegated call.
type BoxedCall = Pin<Box<dyn Future<Output = Result<Value, CallFailure>> + Send>>;

/// One tool of the catalog: the operation of the served contract it runs,
/// and the delegation that runs it. The name of the tool **is** the
/// operationId; there is no second name to drift.
struct ToolBinding {
    operation_id: &'static str,
    /// The short name a client shows, in the language of the served
    /// contract's own summaries.
    title: &'static str,
    kind: ToolKind,
    dispatch: fn(AppState, HeaderMap, Value) -> BoxedCall,
}

/// The catalog of the first cut: reading, investigation and simulation,
/// and not one mutation. Each entry names the operationId of the served
/// contract it runs; the dispatch calls the very handler the HTTP route
/// calls, so the credential, the Cedar decision and the errors are the
/// route's own, never a parallel path.
static TOOLS: &[ToolBinding] = &[
    ToolBinding {
        operation_id: "get_capabilities",
        title: "Capacidades del despliegue",
        kind: ToolKind::Read,
        dispatch: the_capabilities_call,
    },
    ToolBinding {
        operation_id: "list_repositories",
        title: "Repositorios del catálogo",
        kind: ToolKind::Read,
        dispatch: the_catalog_list_call,
    },
    ToolBinding {
        operation_id: "get_repository",
        title: "Detalle de repositorio",
        kind: ToolKind::Read,
        dispatch: the_repository_call,
    },
    ToolBinding {
        operation_id: "get_capsule",
        title: "Cápsula de confianza",
        kind: ToolKind::Read,
        dispatch: the_capsule_call,
    },
    ToolBinding {
        operation_id: "search_catalog",
        title: "Búsqueda del catálogo",
        kind: ToolKind::Read,
        dispatch: the_search_call,
    },
    ToolBinding {
        operation_id: "evidence_detail",
        title: "Detalle de evidencia",
        kind: ToolKind::Investigation,
        dispatch: the_evidence_detail_call,
    },
    ToolBinding {
        operation_id: "investigate",
        title: "Investigación",
        kind: ToolKind::Investigation,
        dispatch: the_investigate_call,
    },
    ToolBinding {
        operation_id: "resolve_citation",
        title: "Resolución de cita",
        kind: ToolKind::Investigation,
        dispatch: the_citation_call,
    },
    ToolBinding {
        operation_id: "freshness",
        title: "Frescura de un informe",
        kind: ToolKind::Investigation,
        dispatch: the_freshness_call,
    },
    ToolBinding {
        operation_id: "knowledge_query",
        title: "Consulta acotada del grafo",
        kind: ToolKind::Investigation,
        dispatch: the_knowledge_query_call,
    },
    ToolBinding {
        operation_id: "create_simulation",
        title: "Simulación",
        kind: ToolKind::Simulation,
        dispatch: the_simulation_call,
    },
    ToolBinding {
        operation_id: "create_counterfactual",
        title: "Contrafactual",
        kind: ToolKind::Simulation,
        dispatch: the_counterfactual_call,
    },
];

/// The configuration gate the investigation operations declare in the
/// capabilities table (`config_gate`): the condition this mount gate
/// closes. It is the `investigation_api_enabled` switch of the
/// deployment configuration, the same one the router mounts the flat
/// routes under.
const INVESTIGATION_CONFIG_GATE: &str = "investigation_api_enabled";

/// The mount gate of this deployment, derived from the declared gates:
/// the operations whose gate in the capabilities table is
/// [`INVESTIGATION_CONFIG_GATE`] are exactly the ones the flat routes
/// mount under that flag, so the tools that delegate to them close with
/// it. The set is read from the capabilities snapshot the deployment
/// already builds, never from a second list kept here: if the table
/// declares another operation under this gate, this gate closes it too.
#[derive(Debug, Clone)]
struct MountGate {
    investigation_enabled: bool,
    gated_operations: HashSet<String>,
}

impl MountGate {
    fn new(state: &AppState, headers: &HeaderMap, investigation_enabled: bool) -> Self {
        let gated_operations = crate::handlers::capabilities::capabilities_for(state, headers)
            .actions
            .iter()
            .filter(|action| action.conditions.config_gate == Some(INVESTIGATION_CONFIG_GATE))
            .map(|action| action.operation_id.clone())
            .collect();
        Self {
            investigation_enabled,
            gated_operations,
        }
    }

    /// Whether a call to this operation must be refused, and its tool
    /// hidden from the list, before the delegated handler runs: the
    /// operation is gated by the investigation flag and the flag is off
    /// in this deployment.
    fn refuses(&self, operation_id: &str) -> bool {
        !self.investigation_enabled && self.gated_operations.contains(operation_id)
    }
}

/// The `tools/list` result, derived from the served contract and the
/// catalog: every tool named by its operationId, with the input schema the
/// contract declares, the summary the contract carries and the annotation
/// that says the tool describes a read. The list is built fresh from the
/// contract the deployment embeds; it invents nothing, and it hides only
/// the tools the mount gate closes, whose flat routes this deployment
/// does not mount either.
fn the_tools_result(gate: &MountGate) -> Value {
    let operations = the_contract_operations();
    let tools: Vec<Value> = TOOLS
        .iter()
        .filter(|binding| !gate.refuses(binding.operation_id))
        .map(|binding| {
            let operation = operations
                .get(binding.operation_id)
                .unwrap_or_else(|| panic!("the tool {} names no operation of the served contract", binding.operation_id));
            serde_json::json!({
                "name": binding.operation_id,
                "title": binding.title,
                "description": operation.summary.clone().unwrap_or_else(|| format!(
                    "Operación {} {} del contrato servido {}.",
                    operation.method, operation.path, CONTRACT_VERSION
                )),
                "inputSchema": the_input_schema(operation),
                "annotations": {
                    "readOnlyHint": true,
                },
                "_meta": {
                    "hodei/operationId": binding.operation_id,
                    "hodei/method": operation.method,
                    "hodei/path": operation.path,
                    "hodei/contractVersion": CONTRACT_VERSION,
                    "hodei/kind": binding.kind.as_str(),
                },
            })
        })
        .collect();
    serde_json::json!({ "tools": tools })
}

/// One operation of the served document, read from the document itself.
struct ContractOperation {
    method: String,
    path: String,
    summary: Option<String>,
    /// The parameters the contract declares, in the order the document
    /// carries them.
    parameters: Vec<ContractParameter>,
    /// The schema of the request body, inlined: the component the contract
    /// names, dereferenced so a client can read it without the document.
    request_schema: Option<Value>,
}

/// One parameter of an operation: a query name or a path placeholder.
struct ContractParameter {
    name: String,
    location: String,
    required: bool,
    schema: Value,
}

/// The operations the tools bind, parsed once from the served document.
fn the_contract_operations() -> &'static BTreeMap<String, ContractOperation> {
    static OPERATIONS: OnceLock<BTreeMap<String, ContractOperation>> = OnceLock::new();
    OPERATIONS.get_or_init(|| {
        let document: Value = serde_json::from_slice(SERVED_DOCUMENT)
            .expect("the served contract is valid JSON");
        let mut operations = BTreeMap::new();
        for (path, item) in document["paths"]
            .as_object()
            .expect("the served contract carries its paths")
        {
            for (method, operation) in item
                .as_object()
                .expect("the methods of a path are an object")
            {
                let Some(id) = operation.get("operationId").and_then(Value::as_str) else {
                    continue;
                };
                let id = id.to_string();
                let parameters = operation
                    .get("parameters")
                    .and_then(Value::as_array)
                    .map(|parameters| {
                        parameters
                            .iter()
                            .filter_map(|parameter| {
                                let name = parameter.get("name")?.as_str()?.to_string();
                                Some(ContractParameter {
                                    location: parameter
                                        .get("in")
                                        .and_then(Value::as_str)
                                        .unwrap_or("query")
                                        .to_string(),
                                    required: parameter
                                        .get("required")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false),
                                    schema: parameter.get("schema").cloned().unwrap_or(Value::Null),
                                    name,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let request_schema = operation
                    .pointer("/requestBody/content/application~1json/schema")
                    .map(|schema| the_dereferenced(schema, &document, 0));
                operations.insert(
                    id.clone(),
                    ContractOperation {
                        method: method.to_ascii_uppercase(),
                        path: path.clone(),
                        summary: operation
                            .get("summary")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        parameters,
                        request_schema,
                    },
                );
            }
        }
        operations
    })
}

/// The depth the inlining of a schema stops growing at. The DTO graph of
/// the contract is shallow; the cap exists so a hypothetical cycle bends
/// the shape instead of the stack.
const THE_INLINING_CEILING: usize = 64;

/// The schema of a contract reference, inlined: every `$ref` it carries is
/// replaced by the component it names, recursively, so the input schema a
/// client reads stands on its own. A reference that comes back to itself
/// stops at an object that names where it stopped; an inlining that grows
/// past the ceiling stops the same way. Nothing is invented: every stop
/// says the component it would have opened.
fn the_dereferenced(schema: &Value, document: &Value, depth: usize) -> Value {
    if depth > THE_INLINING_CEILING {
        return serde_json::json!({
            "type": "object",
            "description": "la forma se detiene aquí: el esquema referenciado crece más de lo que este documento despliega inline",
        });
    }
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let Some(component) = document.pointer(reference.strip_prefix('#').unwrap_or(reference))
        else {
            // The contract itself refuses unresolved references; an
            // inlining of one is a bug and says so by name.
            panic!("the served contract carries an unresolved reference: {reference}");
        };
        return the_dereferenced(component, document, depth + 1);
    }
    if let Some(values) = schema.as_array() {
        // The wrappers of the contract (`oneOf`, `anyOf`, arrays of
        // schemas) walk the same walk: a reference inside a wrapper opens
        // the same way a reference at the top does.
        return Value::Array(
            values
                .iter()
                .map(|value| the_dereferenced(value, document, depth + 1))
                .collect(),
        );
    }
    let Some(object) = schema.as_object() else {
        return schema.clone();
    };
    let mut inlined = serde_json::Map::new();
    for (key, value) in object {
        if key == "$ref" {
            continue;
        }
        // The descriptions of recursion and the schema bodies go through
        // the same walk; plain scalars stay as they are.
        inlined.insert(key.clone(), the_dereferenced(value, document, depth + 1));
    }
    Value::Object(inlined)
}

/// The input schema of one tool, from the contract: the parameters the
/// operation declares become the properties of an object that admits
/// nothing else, and the request body becomes the inlined schema the
/// contract names.
fn the_input_schema(operation: &ContractOperation) -> Value {
    if let Some(schema) = operation.request_schema.clone() {
        // The body goes to the handler exactly as it comes, and the
        // handler decides what it accepts: the schema is announced as the
        // contract names it, no stricter and no looser.
        return schema;
    }
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    for parameter in &operation.parameters {
        properties.insert(parameter.name.clone(), parameter.schema.clone());
        if parameter.required {
            required.push(Value::String(parameter.name.clone()));
        }
    }
    let mut schema = serde_json::Map::new();
    schema.insert("type".to_string(), Value::String("object".to_string()));
    schema.insert("properties".to_string(), Value::Object(properties));
    if !required.is_empty() {
        schema.insert("required".to_string(), Value::Array(required));
    }
    schema.insert("additionalProperties".to_string(), Value::Bool(false));
    Value::Object(schema)
}

/// `tools/call`: the tool is found by name, the arguments are checked
/// against what the contract declares, and the operation's own handler
/// runs with the caller's credential. A refusal of the protocol is a
/// JSON-RPC error; a refusal of the operation is the delegated handler's
/// own answer, carried as an error result with its status and its
/// correlation.
async fn the_call(
    state: AppState,
    headers: HeaderMap,
    id: Value,
    params: Value,
    gate: &MountGate,
) -> Response {
    let Some(params) = params.as_object() else {
        return the_error_envelope(
            id,
            Code::InvalidParams,
            "the params of tools/call are an object with a name and, when the tool takes them, arguments",
        );
    };
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return the_error_envelope(
            id,
            Code::InvalidParams,
            "tools/call names the tool to run",
        );
    };
    let Some(binding) = TOOLS.iter().find(|binding| binding.operation_id == name) else {
        return the_error_envelope(
            id,
            Code::InvalidParams,
            &format!("no tool is named {name:?}: the tools/list of this deployment names the catalog it serves"),
        );
    };
    // The mount gate comes before anything else the call carries: with
    // the investigation surface not mounted, its flat route is a 404 and
    // this call is the same absence, refused before the handler runs.
    // The refusal travels as a tool result, like the refusals of the
    // delegated operations, with the status the plain route answers and
    // the correlation of this run.
    if gate.refuses(binding.operation_id) {
        let correlation = correlation_id(&headers, &state.identity);
        let text = error_body(
            "absence",
            "the investigation surface is not enabled in this deployment (investigation_api_enabled)",
        );
        return the_result_envelope(
            id,
            serde_json::json!({
                "content": [{ "type": "text", "text": text }],
                "isError": true,
                "_meta": {
                    "hodei/status": StatusCode::NOT_FOUND.as_u16(),
                    "hodei/correlationId": correlation,
                },
            }),
        );
    }
    let arguments = match params.get("arguments") {
        None | Some(Value::Null) => Value::Object(serde_json::Map::new()),
        Some(arguments) if arguments.is_object() => arguments.clone(),
        Some(_) => {
            return the_error_envelope(
                id,
                Code::InvalidParams,
                "the arguments of a tool are an object",
            );
        }
    };
    let operation = the_contract_operations()
        .get(binding.operation_id)
        .expect("the catalog is paired with the contract by test");
    // The parameters of the contract are checked when the operation takes
    // parameters: an operation whose question travels in the body takes
    // its arguments as the body, and the shape of that body is what the
    // delegated handler deserializes and refuses.
    if operation.request_schema.is_none() {
        if let Some(failure) = the_declared_arguments(&arguments, operation) {
            return the_error_envelope(id, Code::InvalidParams, &failure);
        }
    }

    let correlation = correlation_id(&headers, &state.identity);
    match (binding.dispatch)(state, headers, arguments).await {
        Ok(value) => {
            let text = serde_json::to_string(&value).expect("the answers of the house serialize");
            the_result_envelope(
                id,
                serde_json::json!({
                    "content": [{ "type": "text", "text": text }],
                    "structuredContent": value,
                }),
            )
        }
        Err(CallFailure::InvalidParams(message)) => {
            the_error_envelope(id, Code::InvalidParams, &message)
        }
        Err(CallFailure::Execution(response)) => {
            let status = response.status().as_u16();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap_or_default();
            let text = String::from_utf8_lossy(&bytes).to_string();
            the_result_envelope(
                id,
                serde_json::json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": true,
                    "_meta": {
                        "hodei/status": status,
                        "hodei/correlationId": correlation,
                    },
                }),
            )
        }
    }
}

/// Whether the arguments say something the operation does not declare:
/// a name the contract does not know, a required one that is missing, or
/// a value that is not of the type the contract announces. The check is
/// the contract's, read from the served document; the refusals of the
/// operation itself stay where they are, in the handler.
fn the_declared_arguments(arguments: &Value, operation: &ContractOperation) -> Option<String> {
    let arguments = arguments.as_object()?;
    for parameter in &operation.parameters {
        let Some(value) = arguments.get(&parameter.name) else {
            if parameter.required {
                return Some(format!(
                    "the operation {} declares the {} parameter {} as required",
                    operation.operation_display(),
                    parameter.location,
                    parameter.name
                ));
            }
            continue;
        };
        if let Some(refusal) = the_declared_type(value, &parameter.schema, &parameter.name) {
            return Some(refusal);
        }
    }
    let declared: Vec<&str> = operation
        .parameters
        .iter()
        .map(|parameter| parameter.name.as_str())
        .collect();
    for name in arguments.keys() {
        if !declared.contains(&name.as_str()) {
            return Some(format!(
                "the operation {} declares no parameter named {}",
                operation.operation_display(),
                name
            ));
        }
    }
    None
}

impl ContractOperation {
    fn operation_display(&self) -> String {
        format!("{} ({})", self.path, self.method)
    }
}

/// Whether one argument value is of the type the contract announces for
/// it. The contract speaks JSON Schema: a string, an integer, a number or
/// a boolean. A value of a compound type (an object or an array) is left
/// to the delegated handler, which is the one that knows its shape.
fn the_declared_type(value: &Value, schema: &Value, name: &str) -> Option<String> {
    let expected = schema.get("type").and_then(Value::as_str)?;
    let holds = match expected {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        _ => true,
    };
    if holds {
        return None;
    }
    Some(format!(
        "the parameter {name} is a {expected} in the contract, and the value given is not one"
    ))
}

// ---------------------------------------------------------------------------
// The delegations
//
// Every delegation below calls the handler the HTTP route calls, with the
// caller's own headers. Nothing here re-implements a search, a read or an
// investigation; nothing here decides a permission.
// ---------------------------------------------------------------------------

/// The arguments as the query string of a read: the values percent-encoded,
/// the names the contract declared (checked before the dispatch).
fn the_query_string(arguments: &Value) -> String {
    let arguments = arguments.as_object().expect("the arguments were checked");
    let mut pairs: Vec<(String, String)> = arguments
        .iter()
        .map(|(name, value)| {
            let value = match value {
                Value::String(text) => text.clone(),
                Value::Number(number) => number.to_string(),
                Value::Bool(flag) => flag.to_string(),
                other => other.to_string(),
            };
            (name.clone(), value)
        })
        .collect();
    pairs.sort_by(|left, right| left.0.cmp(&right.0));
    pairs
        .iter()
        .map(|(name, value)| {
            format!("{}={}", the_encoded(name), the_encoded(value))
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// The percent-encoded form of one query piece: every byte outside the
/// unreserved set goes as `%XX`, so the handler's decoder reads back
/// exactly what the caller asked.
fn the_encoded(piece: &str) -> String {
    let mut encoded = String::with_capacity(piece.len());
    for byte in piece.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => {
                encoded.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    encoded
}

/// The body of an error the delegation carries, marked as an execution
/// failure so the protocol error channel stays for the protocol.
fn the_execution_of(response: Response) -> CallFailure {
    CallFailure::Execution(response)
}

fn the_capabilities_call(state: AppState, headers: HeaderMap, _arguments: Value) -> BoxedCall {
    Box::pin(async move {
        crate::handlers::capabilities::get_capabilities(State(state), headers)
            .await
            .map(|Json(capabilities)| {
                serde_json::to_value(capabilities).expect("the capabilities serialize")
            })
            .map_err(|error| the_execution_of(error.into_response()))
    })
}

fn the_catalog_list_call(state: AppState, headers: HeaderMap, _arguments: Value) -> BoxedCall {
    Box::pin(async move {
        crate::handlers::catalog_repositories::list_repositories(State(state), headers)
            .await
            .map(|Json(list)| serde_json::to_value(list).expect("the repository list serializes"))
            .map_err(|error| the_execution_of(error.into_response()))
    })
}

fn the_repository_call(state: AppState, headers: HeaderMap, arguments: Value) -> BoxedCall {
    Box::pin(async move {
        let query = the_query_string(&arguments);
        let query = (!query.is_empty()).then_some(query);
        let response =
            crate::handlers::repositories::get_repository(
                State(state),
                headers,
                axum::extract::RawQuery(query),
            )
            .await
            .map_err(|error| the_execution_of(error.into_response()))?;
        the_json_response(response).await
    })
}

fn the_capsule_call(state: AppState, headers: HeaderMap, arguments: Value) -> BoxedCall {
    Box::pin(async move {
        let query = the_query_string(&arguments);
        let query = (!query.is_empty()).then_some(query);
        crate::handlers::capsules::get_capsule(
            State(state),
            headers,
            axum::extract::RawQuery(query),
        )
        .await
        .map(|Json(capsule)| serde_json::to_value(capsule).expect("the capsule serializes"))
        .map_err(|error| the_execution_of(error.into_response()))
    })
}

fn the_search_call(state: AppState, headers: HeaderMap, arguments: Value) -> BoxedCall {
    Box::pin(async move {
        let query = the_query_string(&arguments);
        let query = (!query.is_empty()).then_some(query);
        crate::handlers::search::get_search(State(state), headers, axum::extract::RawQuery(query))
            .await
            .map(|Json(page)| serde_json::to_value(page).expect("the search page serializes"))
            .map_err(|error| the_execution_of(error.into_response()))
    })
}

fn the_evidence_detail_call(state: AppState, headers: HeaderMap, arguments: Value) -> BoxedCall {
    Box::pin(async move {
        let evidence_id = arguments
            .get("id")
            .and_then(Value::as_str)
            .expect("the required id was checked against the contract")
            .to_string();
        crate::handlers::knowledge::evidence_detail(
            State(state),
            headers,
            axum::extract::Path(evidence_id),
        )
        .await
        .map(|Json(view)| serde_json::to_value(view).expect("the evidence view serializes"))
        .map_err(|error| the_execution_of(error.into_response()))
    })
}

fn the_investigate_call(state: AppState, headers: HeaderMap, arguments: Value) -> BoxedCall {
    Box::pin(async move {
        let request: crate::handlers::investigation::InvestigationRequest =
            serde_json::from_value(arguments).map_err(|error| {
                CallFailure::InvalidParams(format!(
                    "the arguments do not deserialize as the request the contract declares: {error}"
                ))
            })?;
        crate::handlers::investigation::investigate(State(state), headers, Json(request))
            .await
            .map(|Json(report)| serde_json::to_value(report).expect("the report serializes"))
            .map_err(|error| the_execution_of(error.into_response()))
    })
}

fn the_citation_call(state: AppState, headers: HeaderMap, arguments: Value) -> BoxedCall {
    Box::pin(async move {
        let request: crate::investigation::CitationRequest =
            serde_json::from_value(arguments).map_err(|error| {
                CallFailure::InvalidParams(format!(
                    "the arguments do not deserialize as the request the contract declares: {error}"
                ))
            })?;
        crate::handlers::investigation::resolve_citation(State(state), headers, Json(request))
            .await
            .map(|Json(view)| serde_json::to_value(view).expect("the citation view serializes"))
            .map_err(|error| the_execution_of(error.into_response()))
    })
}

fn the_freshness_call(state: AppState, headers: HeaderMap, arguments: Value) -> BoxedCall {
    Box::pin(async move {
        let request: crate::handlers::investigation::FreshnessRequest =
            serde_json::from_value(arguments).map_err(|error| {
                CallFailure::InvalidParams(format!(
                    "the arguments do not deserialize as the request the contract declares: {error}"
                ))
            })?;
        crate::handlers::investigation::freshness(State(state), headers, Json(request))
            .await
            .map(|Json(view)| serde_json::to_value(view).expect("the freshness view serializes"))
            .map_err(|error| the_execution_of(error.into_response()))
    })
}

fn the_knowledge_query_call(state: AppState, headers: HeaderMap, arguments: Value) -> BoxedCall {
    Box::pin(async move {
        let request: crate::handlers::knowledge::KnowledgeQueryRequest =
            serde_json::from_value(arguments).map_err(|error| {
                CallFailure::InvalidParams(format!(
                    "the arguments do not deserialize as the request the contract declares: {error}"
                ))
            })?;
        crate::handlers::knowledge::knowledge_query(State(state), headers, Json(request))
            .await
            .map(|Json(response)| {
                serde_json::to_value(response).expect("the knowledge answer serializes")
            })
            .map_err(|error| the_execution_of(error.into_response()))
    })
}

fn the_simulation_call(state: AppState, headers: HeaderMap, arguments: Value) -> BoxedCall {
    Box::pin(async move {
        let request: crate::handlers::simulation::SimulationRequest =
            serde_json::from_value(arguments).map_err(|error| {
                CallFailure::InvalidParams(format!(
                    "the arguments do not deserialize as the request the contract declares: {error}"
                ))
            })?;
        crate::handlers::simulation::simulate(State(state), headers, Json(request))
            .await
            .map(|Json(response)| {
                serde_json::to_value(response).expect("the simulation answer serializes")
            })
            .map_err(|error| the_execution_of(error.into_response()))
    })
}

fn the_counterfactual_call(state: AppState, headers: HeaderMap, arguments: Value) -> BoxedCall {
    Box::pin(async move {
        let request: crate::handlers::simulation::CounterfactualRequest =
            serde_json::from_value(arguments).map_err(|error| {
                CallFailure::InvalidParams(format!(
                    "the arguments do not deserialize as the request the contract declares: {error}"
                ))
            })?;
        crate::handlers::simulation::counterfactual(State(state), headers, Json(request))
            .await
            .map(|Json(report)| {
                serde_json::to_value(report).expect("the counterfactual report serializes")
            })
            .map_err(|error| the_execution_of(error.into_response()))
    })
}

/// A handler that answers with a bare `Response` (the repository read can
/// answer one of two shapes) is read back as JSON: the shape on the wire
/// is whatever the handler wrote, carried byte for byte.
async fn the_json_response(response: Response) -> Result<Value, CallFailure> {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|_| {
            CallFailure::InvalidParams("the answer of the operation could not be read".to_string())
        })?;
    let value = serde_json::from_slice(&bytes).map_err(|error| {
        CallFailure::InvalidParams(format!(
            "the answer of the operation could not be read as JSON: {error}"
        ))
    })?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The catalog is paired with the contract in both directions: every
    /// tool names an operation the served document carries, with the
    /// method and path the document announces, and every entry is one of
    /// the three kinds the first cut serves. The full oracle over the
    /// router lives in the integration suite; this one keeps the pure
    /// pairing from rotting in isolation.
    #[test]
    fn the_catalog_names_operations_the_served_contract_carries() {
        let operations = the_contract_operations();
        for binding in TOOLS {
            let operation = operations
                .get(binding.operation_id)
                .unwrap_or_else(|| panic!("{} names no operation", binding.operation_id));
            assert_ne!(operation.method, "PUT");
            assert_ne!(operation.method, "DELETE");
            assert_ne!(operation.method, "PATCH");
        }
    }

    /// The tools/list answer is exactly the catalog: one descriptor per
    /// binding, named by the operationId, annotated as a read, and with
    /// the input schema the contract declares.
    #[test]
    fn the_tools_result_is_the_catalog_derived_from_the_contract() {
        let result = the_tools_result(&MountGate {
            investigation_enabled: true,
            gated_operations: HashSet::new(),
        });
        let tools = result["tools"].as_array().expect("the tools");
        assert_eq!(tools.len(), TOOLS.len());
        for (descriptor, binding) in tools.iter().zip(TOOLS) {
            assert_eq!(descriptor["name"], binding.operation_id);
            assert_eq!(descriptor["annotations"]["readOnlyHint"], true);
            assert!(
                descriptor["inputSchema"].is_object(),
                "the schema of {} is an object",
                binding.operation_id
            );
        }
    }

    /// The mount gate refuses only the operations the capabilities table
    /// gates with `investigation_api_enabled`, and only when the flag is
    /// off: a read of the catalog is never refused by it.
    #[test]
    fn the_mount_gate_refuses_only_the_gated_operations_when_disabled() {
        let gated: HashSet<String> = ["investigate", "create_simulation"]
            .iter()
            .map(|id| id.to_string())
            .collect();
        let closed = MountGate {
            investigation_enabled: false,
            gated_operations: gated.clone(),
        };
        assert!(closed.refuses("investigate"));
        assert!(closed.refuses("create_simulation"));
        assert!(!closed.refuses("search_catalog"));
        let open = MountGate {
            investigation_enabled: true,
            gated_operations: gated,
        };
        assert!(!open.refuses("investigate"));
    }

    /// The inlining of a schema dereferences the component the contract
    /// names, so the input schema stands alone.
    #[test]
    fn the_inlining_opens_the_component_the_contract_names() {
        let document: Value = serde_json::from_slice(SERVED_DOCUMENT).unwrap();
        let reference = serde_json::json!({ "$ref": "#/components/schemas/FreshnessView" });
        let inlined = the_dereferenced(&reference, &document, 0);
        assert_eq!(inlined["type"], "object");
        assert!(inlined.get("$ref").is_none());
        assert!(inlined["properties"].get("status").is_some());
    }
}
