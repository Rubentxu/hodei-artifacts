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
///
/// The vocabulary is the one of the contract too, with the exception of
/// the class `json`: the `type` is one of `schema`, `semantic` and
/// `linter`. The upstream has a fourth class (`json`) for a document that
/// cannot be read as JSON, and this registry never emits it: a body that
/// is not JSON is refused with a `400` before the validation runs. The
/// `path` is written as the contract writes it
/// (`packages[0].transport.url`), so that a client that reads the answer
/// of this registry reads it the way it reads the answer of the upstream
/// one.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Issue {
    /// The kind of the problem, in the vocabulary of the contract.
    #[serde(rename = "type")]
    pub r#type: String,
    /// The path of the offending value, in the form of the contract.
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
    /// A problem of a document, with the path where it is and the rule
    /// that refused it.
    ///
    /// It is a problem of the **schema** of the contract.
    pub fn new(path: &str, message: impl Into<String>, reference: impl Into<String>) -> Self {
        Self {
            r#type: "schema".to_string(),
            path: path.to_string(),
            message: message.into(),
            severity: "error".to_string(),
            reference: reference.into(),
        }
    }

    /// A problem of the **meaning** of a document.
    ///
    /// It is a problem that the schema cannot see: a version that is a
    /// range is a text that satisfies the schema and does not name a
    /// version.
    pub fn semantic(path: &str, message: impl Into<String>, reference: impl Into<String>) -> Self {
        Self {
            r#type: "semantic".to_string(),
            path: path.to_string(),
            message: message.into(),
            severity: "error".to_string(),
            reference: reference.into(),
        }
    }

    /// A problem of the **rules of this registry**.
    ///
    /// The closed profile of the publication is not the schema of the
    /// contract: it is a rule of the deployment. It is reported with the
    /// `linter` kind, which is part of the vocabulary of the contract
    /// (see `ValidationIssueType` upstream) and is the one that tells a
    /// client "this comes from a rule of the registry, not from the
    /// contract". The validators of the upstream registry that this
    /// registry read do not emit that kind themselves: the choice of it
    /// for the rules of the profile is of this registry, and it is
    /// declared in its document.
    pub fn linter(path: &str, message: impl Into<String>, reference: impl Into<String>) -> Self {
        Self {
            r#type: "linter".to_string(),
            path: path.to_string(),
            message: message.into(),
            severity: "error".to_string(),
            reference: reference.into(),
        }
    }
}

/// The path of a field of a value, in the form of the contract.
///
/// The contract writes the path of a property with a dot and the path of
/// an element of a list with brackets: `packages[0].transport.url`.
pub fn field(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_string()
    } else {
        format!("{path}.{name}")
    }
}

/// The path of an element of a list, in the form of the contract.
pub fn index(path: &str, position: usize) -> String {
    format!("{path}[{position}]")
}

/// The problems against the fixed schema.
///
/// An empty answer means the document is a `server.json` of the contract.
/// The rules of the **publication** are not here: they are the closed
/// profile of the registry ([`crate::mcp::profile`]), and they are a
/// stricter thing than the contract of the upstream registry.
///
/// The answer is the **verdict of the contract**, and not the verdict of
/// this registry: the schema of the contract does not close the root, so
/// a document with a property the contract does not know is a document
/// the contract admits, and it is the closed profile of the publication
/// that refuses it. The two verdicts are told apart in the answer of the
/// validation surface.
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
    issues.extend(the_semantic_issues(document));
    issues
}

/// The problems of the **meaning** of a document.
///
/// The schema cannot see them: a version that is a range and a version
/// that is the word `latest` are texts that satisfy the schema and do
/// not name a version.
///
/// The rules are the ones of the upstream registry, with the references
/// it uses, so that a client that reads the verdict of this registry
/// reads it the way it reads the verdict of the upstream one.
fn the_semantic_issues(document: &Value) -> Vec<Issue> {
    let mut issues = Vec::new();
    let Some(fields) = document.as_object() else {
        return issues;
    };

    // The name of the server: a namespace and a name, and nothing else.
    if let Some(name) = fields.get("name").and_then(Value::as_str)
        && super::ServerName::parse(name).is_err()
    {
        issues.push(Issue::semantic(
            "name",
            format!("the name {name:?} is not the name of a server"),
            "invalid-server-name",
        ));
    }

    // The version of the server: a version, and not a range.
    if let Some(version) = fields.get("version").and_then(Value::as_str) {
        if version == "latest" {
            issues.push(Issue::semantic(
                "version",
                "the version string 'latest' is reserved and cannot be used",
                "reserved-version-string",
            ));
        } else if looks_like_a_range(version) {
            issues.push(Issue::semantic(
                "version",
                format!("the version must be a specific version, not a range: {version:?}"),
                "version-looks-like-range",
            ));
        }
    }

    issues
}

/// Whether a version is a range and not a version.
///
/// The rules are the ones of the upstream registry: a comparator, a
/// hyphen range, an `or` range and a wildcard in a dotted version are
/// all ranges, and a range names several versions at once.
fn looks_like_a_range(version: &str) -> bool {
    static COMPARATOR: OnceLock<Regex> = OnceLock::new();
    static HYPHEN: OnceLock<Regex> = OnceLock::new();
    static OR: OnceLock<Regex> = OnceLock::new();
    static DOTTED: OnceLock<Regex> = OnceLock::new();

    let trimmed = version.trim();
    if trimmed.is_empty() {
        return false;
    }
    let comparator = COMPARATOR.get_or_init(|| {
        Regex::new(r"^\s*(?:\^|~|>=|<=|>|<|=)\s*v?\d+(?:\.\d+){0,3}(?:-[0-9A-Za-z.-]+)?\s*$")
            .expect("the comparator range pattern compiles")
    });
    if comparator.is_match(trimmed) {
        return true;
    }
    let hyphen = HYPHEN.get_or_init(|| {
        Regex::new(
            r"^\s*v?\d+(?:\.\d+){0,3}(?:-[0-9A-Za-z.-]+)?\s-\s*v?\d+(?:\.\d+){0,3}(?:-[0-9A-Za-z.-]+)?\s*$",
        )
        .expect("the hyphen range pattern compiles")
    });
    if hyphen.is_match(trimmed) {
        return true;
    }
    let or_range = OR.get_or_init(|| {
        Regex::new(
            r"^\s*(?:v?\d+(?:\.\d+){0,3}(?:-[0-9A-Za-z.-]+)?\s*)(?:\|\|\s*v?\d+(?:\.\d+){0,3}(?:-[0-9A-Za-z.-]+)?\s*)+$",
        )
        .expect("the or range pattern compiles")
    });
    if or_range.is_match(trimmed) {
        return true;
    }
    let dotted = DOTTED.get_or_init(|| {
        Regex::new(r"^\s*(?:v?\d+|x|X|\*)(?:\.(?:\d+|x|X|\*)){1,2}(?:-[0-9A-Za-z.-]+)?\s*$")
            .expect("the dotted version pattern compiles")
    });
    if dotted.is_match(trimmed)
        && (trimmed.contains('x') || trimmed.contains('X') || trimmed.contains('*'))
    {
        return true;
    }
    false
}

/// The properties the contract knows at the root of a document.
///
/// Neither the format schema nor the API of the contract closes the root:
/// the `ServerDetail` of the upstream OpenAPI does not declare
/// `additionalProperties: false`, so a publisher can carry its own
/// annotations. The list is read from the embedded schema, so there is no
/// second truth about what the properties are.
pub fn the_properties_of_the_contract() -> Vec<String> {
    let Some(root) = resolve("#/definitions/ServerDetail", schema()) else {
        return Vec::new();
    };
    root.get("properties")
        .and_then(Value::as_object)
        .map(|properties| properties.keys().cloned().collect())
        .unwrap_or_default()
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

    if let Some(expected) = object.get("type")
        && !matches_type(instance, expected)
    {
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
                            &field(path, name),
                            format!("the property {name} is required"),
                            format!("{path}/required"),
                        ));
                    }
                }
            }
            let properties = object.get("properties").and_then(Value::as_object);
            for (name, value) in fields {
                let child = field(path, name);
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
                for (position, item) in items.iter().enumerate() {
                    issues.extend(check(item, subschema, &index(path, position), root));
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
        assert_eq!(
            schema().get("$id").and_then(Value::as_str),
            Some(SERVER_SCHEMA_ID)
        );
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
            issues.iter().any(|issue| issue.path == "name"),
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
            issues.iter().any(|issue| issue.path == "name"),
            "the bad name is reported: {issues:?}"
        );
    }

    #[test]
    fn the_schema_of_the_contract_does_not_close_the_root() {
        // The contract leaves the root open: a publisher may carry its
        // own annotations. It is the closed profile of the publication
        // that refuses them, and the two verdicts are told apart.
        let document = json!({
            "name": "io.github.user/weather",
            "description": "Weather data",
            "version": "1.0.2",
            "surprise": true
        });
        assert_eq!(
            validate(&document),
            Vec::new(),
            "the contract admits a property it does not know"
        );
        assert!(
            crate::mcp::profile::check(&document)
                .iter()
                .any(|issue| issue.path == "surprise"),
            "the closed profile refuses it"
        );
    }

    #[test]
    fn a_version_that_is_a_range_is_refused_as_a_semantic_problem() {
        for version in ["^1.0.0", "~1.0.0", ">=1.0.0", "1.x", "1.0.0 || 2.0.0"] {
            let document = json!({
                "name": "io.github.user/weather",
                "description": "Weather data",
                "version": version
            });
            let issues = validate(&document);
            assert!(
                issues.iter().any(|issue| issue.path == "version"
                    && issue.r#type == "semantic"
                    && issue.reference == "version-looks-like-range"),
                "the range {version} is reported: {issues:?}"
            );
        }
    }

    #[test]
    fn the_reserved_version_string_is_refused_as_a_semantic_problem() {
        let document = json!({
            "name": "io.github.user/weather",
            "description": "Weather data",
            "version": "latest"
        });
        let issues = validate(&document);
        assert!(
            issues.iter().any(|issue| issue.path == "version"
                && issue.r#type == "semantic"
                && issue.reference == "reserved-version-string"),
            "the reserved version is reported: {issues:?}"
        );
    }

    #[test]
    fn a_name_that_is_not_a_name_is_refused_as_a_semantic_problem() {
        let document = json!({
            "name": "not/a/name/with/slashes",
            "description": "Weather data",
            "version": "1.0.2"
        });
        let issues = validate(&document);
        assert!(
            issues.iter().any(|issue| issue.path == "name"
                && issue.r#type == "semantic"
                && issue.reference == "invalid-server-name"),
            "the name is reported: {issues:?}"
        );
    }

    #[test]
    fn the_properties_of_the_contract_are_the_ones_of_the_schema() {
        let known = the_properties_of_the_contract();
        for name in [
            "name",
            "description",
            "version",
            "packages",
            "remotes",
            "_meta",
        ] {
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
            issues
                .iter()
                .any(|issue| issue.path == "packages[0].transport"),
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
            issues
                .iter()
                .any(|issue| issue.path == "packages[0].fileSha256"),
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
            issues.iter().any(|issue| issue.path == "websiteUrl"),
            "the bad address is reported: {issues:?}"
        );
    }
}
