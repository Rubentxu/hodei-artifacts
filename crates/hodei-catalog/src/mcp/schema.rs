//! The fixed schema of `server.json`, and a validator that reads it.
//!
//! The schema is **not written here**: it is the one of the MCP Registry
//! contract v0.1, published by the upstream project, and it is embedded
//! verbatim ([`SERVER_SCHEMA`]). The contract says what a `server.json` is,
//! and a registry that validates against a schema of its own invention is
//! validating against nothing: a client that speaks the contract would be
//! refused for a reason the client cannot know.
//!
//! The embedded file is the released schema `2025-12-11`, the one the
//! contract itself points at:
//! `https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json`
//! (SHA-256 `3fba0959...`, recorded in [`SERVER_SCHEMA_SHA256`]).
//!
//! # The validator is a subset, and it says so
//!
//! [`validate`] implements the JSON Schema draft-07 keywords that the
//! embedded schema actually uses: `type`, `required`, `properties`,
//! `additionalProperties`, `items`, `enum`, `const`, `not`, `allOf`,
//! `anyOf`, `pattern`, `minLength`, `maxLength` and `format`. A keyword
//! that the schema does not use is not implemented, and a keyword that
//! appears in the schema and is not implemented is a **hard error** at
//! validation time rather than a silent pass: a schema that grows a keyword
//! this validator ignores would let anything through, and the failure would
//! be discovered by a client that trusted the answer.
//!
//! `format` is an annotation in draft-07 and not an assertion, but the
//! contract uses `format: uri` for the addresses it publishes, and an
//! address that is not an address is not a server. It is checked.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

/// The identifier of the schema this validator reads.
pub const SERVER_SCHEMA_ID: &str =
    "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json";

/// The SHA-256 of the embedded schema file.
///
/// It is recorded so that a reviewer can prove that the schema is the one
/// of the contract and not a rewrite of it.
pub const SERVER_SCHEMA_SHA256: &str =
    "3fba09590c99f61735d234822279f4223fab9e300c0a81e81c91ab62a4114de0";

/// The schema of the contract, verbatim.
const SERVER_SCHEMA: &str = include_str!("server.schema.json");

/// The parsed schema.
pub fn schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        serde_json::from_str(SERVER_SCHEMA).expect("the embedded server schema is a JSON document")
    })
}

/// One problem found in a document.
///
/// The shape is the one of the contract's validation result: a type, the
/// path where the problem is, a message, a severity and the reference of
/// the rule that refused it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Issue {
    /// The kind of the problem.
    pub kind: String,
    /// The path of the offending value, in JSON pointer form.
    pub path: String,
    /// What is wrong, in words.
    pub message: String,
    /// How serious it is. Only `error` is emitted: a document with a
    /// warning is a document that is valid.
    pub severity: String,
    /// The rule that refused it.
    pub reference: String,
}

impl Issue {
    fn new(path: &str, message: impl Into<String>, reference: impl Into<String>) -> Self {
        Self {
            kind: "schema".to_string(),
            path: path.to_string(),
            message: message.into(),
            severity: "error".to_string(),
            reference: reference.into(),
        }
    }
}

/// The problems against the fixed schema and the registry credential policy.
///
/// An empty answer means the document passes both checks. The policy cannot
/// identify arbitrary secrets disguised as ordinary content.
pub fn validate(document: &Value) -> Vec<Issue> {
    let root = schema();
    let mut issues = Vec::new();
    let unsupported = unsupported_keywords(root);
    if !unsupported.is_empty() {
        issues.push(Issue::new(
            "",
            format!(
                "the embedded schema uses keywords this validator does not implement: {}",
                unsupported.join(", ")
            ),
            SERVER_SCHEMA_ID,
        ));
        return issues;
    }
    issues.extend(check(document, root, "", root));
    issues.extend(check_the_root_is_closed(document));
    check_credentials(document, "", false, &mut issues);
    issues
}

// The schema allows values in inputs and arbitrary annotations. This policy
// rejects credentials in identifiable slots, not secrets hidden in arbitrary prose.
fn check_credentials(node: &Value, path: &str, sensitive: bool, issues: &mut Vec<Issue>) {
    match node {
        Value::Object(fields) => {
            let secret_input = sensitive
                || fields.get("isSecret").and_then(Value::as_bool) == Some(true)
                || fields.get("name").and_then(Value::as_str).is_some_and(credential_name);
            for (key, value) in fields {
                let child = join(path, &key.replace('~', "~0").replace('/', "~1"));
                if key == "variables" && secret_input && let Some(variables) = value.as_object() {
                    for (name, input) in variables {
                        let variable_path = join(&child, &name.replace('~', "~0").replace('/', "~1"));
                        check_credentials(input, &variable_path, true, issues);
                    }
                    continue;
                }
                let secret_value = (secret_input && matches!(key.as_str(), "value" | "default" | "choices"))
                    || credential_name(key);
                check_credentials(value, &child, secret_value, issues);
            }
        }
        Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                check_credentials(value, &format!("{path}/{index}"), sensitive, issues);
            }
        }
        Value::String(value) => {
            if sensitive && !credential_template(value) {
                issues.push(Issue::new(path, "literal credentials are not allowed; use a variable reference", "credential-policy"));
            }
            if let Ok(url) = url::Url::parse(value) {
                let userinfo = (!url.username().is_empty() && !encoded_credential_template(url.username()))
                    || url.password().is_some_and(|password| !encoded_credential_template(password));
                let secret_query = url.query_pairs().any(|(key, value)| credential_name(&key) && !credential_template(&value));
                if userinfo || secret_query {
                    issues.push(Issue::new(path, "URLs must not contain literal credentials", "credential-policy"));
                }
            }
        }
        _ => {}
    }
}

fn credential_name(name: &str) -> bool {
    let normalized = name.to_ascii_lowercase().replace(['-', '.', ' '], "_");
    let words: Vec<_> = normalized.split('_').filter(|part| !part.is_empty()).collect();
    words.iter().any(|word| matches!(*word, "authorization" | "cookie" | "password" | "passwd" | "secret" | "token" | "credential" | "credentials"))
        || words.windows(2).any(|pair| matches!(pair, ["api", "key"] | ["access", "key"] | ["private", "key"]))
        || matches!(normalized.as_str(), "apikey" | "accesstoken" | "clientsecret" | "xapikey")
}

fn encoded_credential_template(value: &str) -> bool {
    let encoded = format!("value={value}");
    url::form_urlencoded::parse(encoded.as_bytes())
        .next()
        .is_some_and(|(_, decoded)| credential_template(&decoded))
}

fn credential_template(value: &str) -> bool {
    static TEMPLATE: OnceLock<Regex> = OnceLock::new();
    TEMPLATE.get_or_init(|| Regex::new(r"^(?i:(?:bearer|basic)\s+)?\{[A-Za-z_][A-Za-z0-9_]*\}$").unwrap()).is_match(value)
}

/// The properties the contract knows at the root of a document.
///
/// The format schema leaves the root open, so that a publisher can carry
/// its own annotations. The **API** of the contract does not: the
/// `ServerJSON` of the upstream OpenAPI declares
/// `additionalProperties: false`, and the body a registry accepts is the
/// body of that API. The list is read from the embedded schema, so there
/// is no second truth about what the properties are.
fn the_properties_of_the_contract() -> Vec<String> {
    let Some(root) = resolve("#/definitions/ServerDetail", schema()) else {
        return Vec::new();
    };
    root.get("properties")
        .and_then(Value::as_object)
        .map(|properties| properties.keys().cloned().collect())
        .unwrap_or_default()
}

/// The refusal of a property the contract does not know.
fn check_the_root_is_closed(document: &Value) -> Vec<Issue> {
    let Some(fields) = document.as_object() else {
        return Vec::new();
    };
    let known = the_properties_of_the_contract();
    fields
        .keys()
        .filter(|name| !known.contains(name))
        .map(|name| {
            Issue::new(
                &format!("/{name}"),
                format!("the property {name} is not part of the contract"),
                SERVER_SCHEMA_ID,
            )
        })
        .collect()
}

/// The keywords of the schema that this validator does not implement.
///
/// The list is computed from the schema itself, so a schema that grows a
/// keyword is caught here and not by a client.
fn unsupported_keywords(root: &Value) -> Vec<String> {
    const IMPLEMENTED: &[&str] = &[
        "$ref",
        "$schema",
        "$id",
        "$comment",
        "title",
        "description",
        "default",
        "example",
        "examples",
        "type",
        "required",
        "properties",
        "additionalProperties",
        "items",
        "enum",
        "const",
        "not",
        "allOf",
        "anyOf",
        "pattern",
        "minLength",
        "maxLength",
        "format",
        "definitions",
    ];
    let mut found = std::collections::BTreeSet::new();
    collect_keywords(root, &mut found);
    found
        .into_iter()
        .filter(|keyword| !IMPLEMENTED.contains(&keyword.as_str()))
        .collect()
}

fn collect_keywords(node: &Value, found: &mut std::collections::BTreeSet<String>) {
    match node {
        Value::Object(object) => {
            for (key, value) in object {
                if key == "properties" || key == "definitions" {
                    if let Value::Object(children) = value {
                        for child in children.values() {
                            collect_keywords(child, found);
                        }
                    }
                    continue;
                }
                // The annotations carry values, not rules: the keys of an
                // example are the keys of the example and not keywords of
                // the schema.
                if matches!(
                    key.as_str(),
                    "example" | "examples" | "default" | "description" | "title" | "$comment"
                ) {
                    continue;
                }
                found.insert(key.clone());
                collect_keywords(value, found);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_keywords(item, found);
            }
        }
        _ => {}
    }
}

/// The problems of an instance against a schema.
fn check(instance: &Value, schema: &Value, path: &str, root: &Value) -> Vec<Issue> {
    let Some(object) = schema.as_object() else {
        return Vec::new();
    };

    if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
        let Some(target) = resolve(reference, root) else {
            return vec![Issue::new(
                path,
                format!("the schema reference {reference} does not resolve"),
                reference.to_string(),
            )];
        };
        return check(instance, target, path, root);
    }

    let mut issues = Vec::new();

    if let Some(expected) = object.get("type") {
        if !matches_type(instance, expected) {
            issues.push(Issue::new(
                path,
                format!(
                    "the value must be of the type {}",
                    expected
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| expected.to_string())
                ),
                format!("{path}/type"),
            ));
            // A value of the wrong type cannot be checked against the rest
            // of the rules: the rules speak about a value of that type.
            return issues;
        }
    }

    if let Some(expected) = object.get("const")
        && instance != expected
    {
        issues.push(Issue::new(
            path,
            format!("the value must be {expected}"),
            format!("{path}/const"),
        ));
    }

    if let Some(Value::Array(allowed)) = object.get("enum")
        && !allowed.contains(instance)
    {
        issues.push(Issue::new(
            path,
            format!("the value must be one of {allowed:?}"),
            format!("{path}/enum"),
        ));
    }

    if let Some(forbidden) = object.get("not") {
        let inner = check(instance, forbidden, path, root);
        if inner.is_empty() {
            issues.push(Issue::new(
                path,
                "the value matches a forbidden shape",
                format!("{path}/not"),
            ));
        }
    }

    if let Some(Value::Array(subschemas)) = object.get("allOf") {
        for subschema in subschemas {
            issues.extend(check(instance, subschema, path, root));
        }
    }

    if let Some(Value::Array(subschemas)) = object.get("anyOf") {
        let matched = subschemas
            .iter()
            .any(|subschema| check(instance, subschema, path, root).is_empty());
        if !matched {
            issues.push(Issue::new(
                path,
                "the value matches none of the accepted shapes",
                format!("{path}/anyOf"),
            ));
        }
    }

    match instance {
        Value::Object(fields) => {
            if let Some(Value::Array(required)) = object.get("required") {
                for name in required.iter().filter_map(Value::as_str) {
                    if !fields.contains_key(name) {
                        issues.push(Issue::new(
                            &join(path, name),
                            format!("the property {name} is required"),
                            format!("{path}/required"),
                        ));
                    }
                }
            }
            let properties = object.get("properties").and_then(Value::as_object);
            for (name, value) in fields {
                let child = join(path, name);
                if let Some(subschema) = properties.and_then(|all| all.get(name)) {
                    issues.extend(check(value, subschema, &child, root));
                    continue;
                }
                match object.get("additionalProperties") {
                    Some(Value::Bool(false)) => issues.push(Issue::new(
                        &child,
                        format!("the property {name} is not part of the schema"),
                        format!("{path}/additionalProperties"),
                    )),
                    Some(subschema) if !subschema.is_boolean() => {
                        issues.extend(check(value, subschema, &child, root));
                    }
                    _ => {}
                }
            }
        }
        Value::Array(items) => {
            if let Some(subschema) = object.get("items") {
                for (index, item) in items.iter().enumerate() {
                    issues.extend(check(item, subschema, &format!("{path}/{index}"), root));
                }
            }
        }
        Value::String(text) => {
            if let Some(pattern) = object.get("pattern").and_then(Value::as_str) {
                let regex = Regex::new(pattern).expect("the schema patterns compile");
                if !regex.is_match(text) {
                    issues.push(Issue::new(
                        path,
                        format!("the value does not match the pattern {pattern}"),
                        format!("{path}/pattern"),
                    ));
                }
            }
            if let Some(minimum) = object.get("minLength").and_then(Value::as_u64)
                && (text.chars().count() as u64) < minimum
            {
                issues.push(Issue::new(
                    path,
                    format!("the value is shorter than {minimum} characters"),
                    format!("{path}/minLength"),
                ));
            }
            if let Some(maximum) = object.get("maxLength").and_then(Value::as_u64)
                && (text.chars().count() as u64) > maximum
            {
                issues.push(Issue::new(
                    path,
                    format!("the value is longer than {maximum} characters"),
                    format!("{path}/maxLength"),
                ));
            }
        }
        _ => {}
    }

    if let Some(format) = object.get("format").and_then(Value::as_str)
        && format == "uri"
        && let Value::String(text) = instance
        && url::Url::parse(text).is_err()
    {
        issues.push(Issue::new(
            path,
            "the value is not an absolute address",
            format!("{path}/format"),
        ));
    }

    issues
}

/// Whether the value is of the declared type.
fn matches_type(instance: &Value, expected: &Value) -> bool {
    match expected {
        Value::String(name) => matches_single_type(instance, name),
        Value::Array(names) => names
            .iter()
            .filter_map(Value::as_str)
            .any(|name| matches_single_type(instance, name)),
        _ => true,
    }
}

fn matches_single_type(instance: &Value, name: &str) -> bool {
    match name {
        "object" => instance.is_object(),
        "array" => instance.is_array(),
        "string" => instance.is_string(),
        "number" => instance.is_number(),
        "integer" => instance.is_i64() || instance.is_u64(),
        "boolean" => instance.is_boolean(),
        "null" => instance.is_null(),
        _ => true,
    }
}

/// The path of a child of a value.
fn join(path: &str, name: &str) -> String {
    if path.is_empty() {
        format!("/{name}")
    } else {
        format!("{path}/{name}")
    }
}

/// The subschema a reference points at.
///
/// Only the local references of the schema are resolved (`#/definitions/X`):
/// the embedded schema has no remote reference, and a remote one would be a
/// document fetched at validation time, which is not something a registry
/// does while it validates a publication.
fn resolve<'a>(reference: &str, root: &'a Value) -> Option<&'a Value> {
    let pointer = reference.strip_prefix('#')?;
    if pointer.is_empty() {
        return Some(root);
    }
    let mut current = root;
    for segment in pointer.trim_start_matches('/').split('/') {
        let segment = segment.replace("~1", "/").replace("~0", "~");
        current = current.get(&segment)?;
    }
    Some(current)
}

/// The schema of the contract, as the map of its definitions.
///
/// It exists for the callers that want to read the schema without parsing
/// it again, and to keep the parsed form in one place.
pub fn definitions() -> BTreeMap<String, Value> {
    schema()
        .get("definitions")
        .and_then(Value::as_object)
        .map(|definitions| {
            definitions
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_embedded_schema_is_the_one_of_the_contract() {
        assert_eq!(schema().get("$id").and_then(Value::as_str), Some(SERVER_SCHEMA_ID));
        assert_eq!(
            schema().get("$schema").and_then(Value::as_str),
            Some("http://json-schema.org/draft-07/schema#")
        );
        assert!(
            schema()
                .get("definitions")
                .and_then(Value::as_object)
                .is_some_and(|definitions| definitions.contains_key("ServerDetail"))
        );
    }

    #[test]
    fn the_validator_implements_every_keyword_the_schema_uses() {
        assert!(
            unsupported_keywords(schema()).is_empty(),
            "the schema grew a keyword the validator does not implement"
        );
    }

    #[test]
    fn a_document_of_the_contract_validates() {
        let document = json!({
            "name": "io.github.user/weather",
            "description": "Weather data",
            "version": "1.0.2",
            "remotes": [{ "type": "streamable-http", "url": "https://example.com/mcp" }]
        });
        assert_eq!(validate(&document), Vec::new());
    }

    #[test]
    fn a_document_without_the_required_properties_is_refused() {
        let document = json!({ "description": "no name", "version": "1.0.0" });
        let issues = validate(&document);
        assert!(
            issues.iter().any(|issue| issue.path == "/name"),
            "the missing name is reported: {issues:?}"
        );
    }

    #[test]
    fn a_name_that_is_not_reverse_dns_is_refused() {
        let document = json!({
            "name": "not-a-valid/name/with/slashes",
            "description": "bad name",
            "version": "1.0.0"
        });
        let issues = validate(&document);
        assert!(
            issues.iter().any(|issue| issue.path == "/name"),
            "the bad name is reported: {issues:?}"
        );
    }

    #[test]
    fn a_property_that_is_not_part_of_the_contract_is_refused() {
        let document = json!({
            "name": "io.github.user/weather",
            "description": "Weather data",
            "version": "1.0.2",
            "surprise": true
        });
        let issues = validate(&document);
        assert!(
            issues.iter().any(|issue| issue.path == "/surprise"),
            "the unknown property is reported: {issues:?}"
        );
    }

    #[test]
    fn the_properties_of_the_contract_are_the_ones_of_the_schema() {
        let known = the_properties_of_the_contract();
        for name in ["name", "description", "version", "packages", "remotes", "_meta"] {
            assert!(known.contains(&name.to_string()), "{name} is a property");
        }
        assert!(!known.contains(&"surprise".to_string()));
    }

    #[test]
    fn a_package_without_a_transport_is_refused() {
        let document = json!({
            "name": "io.github.user/weather",
            "description": "Weather data",
            "version": "1.0.2",
            "packages": [{ "registryType": "npm", "identifier": "weather" }]
        });
        let issues = validate(&document);
        assert!(
            issues.iter().any(|issue| issue.path == "/packages/0/transport"),
            "the missing transport is reported: {issues:?}"
        );
    }

    #[test]
    fn a_file_sha256_that_is_not_a_digest_is_refused() {
        let document = json!({
            "name": "io.github.user/weather",
            "description": "Weather data",
            "version": "1.0.2",
            "packages": [{
                "registryType": "mcpb",
                "identifier": "https://example.com/weather.mcpb",
                "fileSha256": "not-a-digest",
                "transport": { "type": "stdio" }
            }]
        });
        let issues = validate(&document);
        assert!(
            issues.iter().any(|issue| issue.path == "/packages/0/fileSha256"),
            "the bad digest is reported: {issues:?}"
        );
    }

    #[test]
    fn an_address_that_is_not_an_address_is_refused() {
        let document = json!({
            "name": "io.github.user/weather",
            "description": "Weather data",
            "version": "1.0.2",
            "websiteUrl": "not an address"
        });
        let issues = validate(&document);
        assert!(
            issues.iter().any(|issue| issue.path == "/websiteUrl"),
            "the bad address is reported: {issues:?}"
        );
    }
}
