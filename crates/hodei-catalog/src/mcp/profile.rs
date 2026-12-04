//! The **closed profile** of the publication of a descriptor.
//!
//! The registry of descriptors publishes **documents**, and a document that
//! the registry accepts has to be provable: it has to be said, in advance
//! and in writing, what a publisher can put in it and what it cannot. A
//! guarantee of the kind "this registry does not keep credentials" is
//! only worth something when the set of things a publisher can write is
//! **closed** and **enumerated**: with a free field, the registry would
//! have to guess whether the text it is given is a secret, and a guess is
//! not a guarantee.
//!
//! # What the profile accepts
//!
//! Two kinds of value, and nothing else:
//!
//! - **Controlled values**: the name and the version, which are the ones
//!   of the path of the publication; the description, which the registry
//!   composes; and the transport types, which come from the enumeration
//!   of the contract.
//! - **Reference slots**: a package, which is a reference to an artifact
//!   that exists (with its version and its digest) or to a registry that
//!   is not this one; and a remote, which is an address served by
//!   somebody else.
//!
//! # What the profile refuses
//!
//! Everything else, and it refuses it **before** anything is written:
//! a property that is not part of the profile, a description that is not
//! the composed one, a transport with headers, a package with environment
//! variables, arguments or a runtime hint, a remote with variables, an
//! address with credentials in it. The refusal says what was refused and
//! where, and **nothing is stored**: not a row, not an attribute, not a
//! byte.
//!
//! The slots of a package are closed too, because they are the slots
//! where a free text would hide:
//!
//! - the **registry type** is one of the enumeration of the deployment;
//! - the **identifier** is a name of that ecosystem, with the grammar
//!   that ecosystem gives to its names, or an address when the ecosystem
//!   is the bundle (MCPB);
//! - the **version** is a version and not a range;
//! - the **base URL** of the registry is an address, and an address of
//!   this profile has no userinfo, no query and no fragment;
//! - the **digest** is a digest.
//!
//! # What this costs
//!
//! The publication is a **subset** of the contract of the upstream
//! registry: a publisher of the upstream contract may carry prose, icons,
//! source metadata and publisher annotations, and this registry does not
//! accept them. The reading side is not a subset: it speaks the dialect
//! of the contract and serves what it has.

use serde_json::Value;

use crate::mcp::schema::{self, Issue, SERVER_SCHEMA_ID};

/// The reference of the rules of the profile in a refusal.
///
/// It is the reference of the issue, and it is what tells a client that
/// the refusal comes from the profile of this registry and not from the
/// contract of the upstream one.
pub const PROFILE_REFERENCE: &str = "mcp-closed-profile";

/// The properties a publisher may set at the root of a descriptor.
///
/// The list is closed: a property that is not here is refused. Every
/// property of the list is either a controlled value or a reference slot,
/// and there is no slot where free text can be written.
pub const ACCEPTED_PROPERTIES: &[&str] = &[
    "$schema",
    "name",
    "version",
    "description",
    "websiteUrl",
    "packages",
    "remotes",
];

/// The properties a package may carry.
///
/// The slots of the contract that carry a value the publisher writes
/// freely (`environmentVariables`, `packageArguments`,
/// `runtimeArguments`, `runtimeHint`) are not here: they are the slots
/// where a credential would live.
pub const ACCEPTED_PACKAGE_PROPERTIES: &[&str] = &[
    "registryType",
    "identifier",
    "version",
    "fileSha256",
    "registryBaseUrl",
    "transport",
];

/// The properties the transport of a package may carry.
///
/// A package is run locally: its transport is the enumeration of the
/// contract and nothing else. The headers and the arguments of the
/// contract are not here.
pub const ACCEPTED_PACKAGE_TRANSPORT_PROPERTIES: &[&str] = &["type"];

/// The properties a remote may carry.
///
/// The variables of the contract are not here: a variable is a slot
/// where a publisher writes a value.
pub const ACCEPTED_REMOTE_PROPERTIES: &[&str] = &["type", "url"];

/// The transport of a package: the only one that does not carry an address.
pub const PACKAGE_TRANSPORT_TYPE: &str = "stdio";

/// The transports a remote may declare.
///
/// They are the two of the contract for a remote context.
pub const REMOTE_TRANSPORT_TYPES: &[&str] = &["streamable-http", "sse"];

/// The maximum length of the description of the contract.
///
/// The schema of the contract limits the description to a hundred
/// characters, and the name of a server can be longer than that.
pub const MAX_DESCRIPTION_LEN: usize = 100;

/// The description the registry composes for a descriptor.
///
/// The publisher does not write it: a description is prose, and prose is
/// the slot where a credential would be written. The composed description
/// is a function of the name, so the same descriptor published twice is
/// the same document with the same digest, and a descriptor that is read
/// back can be published again unchanged.
///
/// The name can be longer than the description the contract admits, and
/// the registry composes a description that **fits** the contract: the
/// name is truncated (with an ellipsis) when it does not. A valid name
/// is never a reason to refuse a publication with the blame on the
/// publisher's document, and the text that the registry composes is
/// never the text that breaks the contract.
pub fn the_description(name: &str) -> String {
    const PREFIX: &str = "MCP server ";
    const SUFFIX: &str = ", published in this registry.";
    let budget = MAX_DESCRIPTION_LEN - PREFIX.chars().count() - SUFFIX.chars().count();
    if name.chars().count() <= budget {
        return format!("{PREFIX}{name}{SUFFIX}");
    }
    let truncated: String = name.chars().take(budget - 1).collect();
    format!("{PREFIX}{truncated}…{SUFFIX}")
}

/// The document the registry composes from the accepted slots.
///
/// It is the document that is stored and the document that is served: the
/// publisher's bytes are never stored, only the values the profile
/// accepts, in the order the contract declares.
pub fn the_document(
    name: &str,
    version: &str,
    description: &str,
    website_url: Option<&str>,
    packages: &[Value],
    remotes: &[Value],
) -> Value {
    let mut document = serde_json::Map::new();
    document.insert(
        "$schema".to_string(),
        Value::String(SERVER_SCHEMA_ID.to_string()),
    );
    document.insert("name".to_string(), Value::String(name.to_string()));
    document.insert(
        "description".to_string(),
        Value::String(description.to_string()),
    );
    document.insert("version".to_string(), Value::String(version.to_string()));
    if let Some(website_url) = website_url {
        document.insert(
            "websiteUrl".to_string(),
            Value::String(website_url.to_string()),
        );
    }
    if !packages.is_empty() {
        document.insert("packages".to_string(), Value::Array(packages.to_vec()));
    }
    if !remotes.is_empty() {
        document.insert("remotes".to_string(), Value::Array(remotes.to_vec()));
    }
    Value::Object(document)
}
/// The problems of a document against the closed profile.
///
/// An empty answer means the document is a document this registry
/// accepts: every property is a controlled value or a reference slot,
/// and nothing is written before this answer is empty.
///
/// The name and the version of the **path** are not part of this check:
/// whether the document says the same thing is a question about the
/// publication and not about the shape of the document, and it is
/// answered with a different refusal.
///
/// The paths of the refusals are written as the contract writes them
/// (`packages[0].identifier`), so that a client that reads them does not
/// have to learn a second dialect.
pub fn check(document: &Value) -> Vec<Issue> {
    let mut issues = Vec::new();
    let Some(fields) = document.as_object() else {
        issues.push(Issue::linter(
            "",
            "the document is not an object of properties",
            PROFILE_REFERENCE,
        ));
        return issues;
    };

    for property in fields.keys() {
        if !ACCEPTED_PROPERTIES.contains(&property.as_str()) {
            issues.push(Issue::linter(
                property,
                format!(
                    "the property {property} is not part of the closed publication profile; \
                     the registry composes the descriptor from controlled values and \
                     reference slots"
                ),
                PROFILE_REFERENCE,
            ));
        }
    }

    // The name is a controlled value: it has to have the shape of the
    // contract, because it is what the path of the asset is built from.
    let name = match fields.get("name") {
        Some(Value::String(found)) => {
            if super::ServerName::parse(found).is_err() {
                issues.push(Issue::linter(
                    "name",
                    "the name of the document is not the name of a server",
                    PROFILE_REFERENCE,
                ));
            }
            Some(found.clone())
        }
        Some(_) => {
            issues.push(Issue::linter(
                "name",
                "the name of the document is not a text",
                PROFILE_REFERENCE,
            ));
            None
        }
        None => {
            issues.push(Issue::linter(
                "name",
                "the name of the document is required",
                PROFILE_REFERENCE,
            ));
            None
        }
    };

    // The version is a controlled value too: a version, not a range.
    match fields.get("version") {
        Some(Value::String(found)) => {
            if !super::version_is_sane(found) {
                issues.push(Issue::linter(
                    "version",
                    "the version of the document is a range and not a version",
                    PROFILE_REFERENCE,
                ));
            }
        }
        Some(_) => issues.push(Issue::linter(
            "version",
            "the version of the document is not a text",
            PROFILE_REFERENCE,
        )),
        None => issues.push(Issue::linter(
            "version",
            "the version of the document is required",
            PROFILE_REFERENCE,
        )),
    }

    // The description is composed: it is accepted only when it is the
    // composed one, which is what a descriptor read back from this
    // registry carries.
    match fields.get("description") {
        None => {}
        Some(Value::String(found)) => {
            if let Some(name) = &name {
                let composed = the_description(name);
                if *found != composed {
                    issues.push(Issue::linter(
                        "description",
                        format!(
                            "the description is composed by the registry; the publisher does \
                             not write prose (the composed description is {composed:?})"
                        ),
                        PROFILE_REFERENCE,
                    ));
                }
            }
        }
        Some(_) => issues.push(Issue::linter(
            "description",
            "the description of the document is not a text",
            PROFILE_REFERENCE,
        )),
    }

    // The schema of the contract is a controlled value: the one of the
    // contract that this registry validates against.
    match fields.get("$schema") {
        None => {}
        Some(Value::String(found)) if found == SERVER_SCHEMA_ID => {}
        Some(_) => issues.push(Issue::linter(
            "$schema",
            "the schema of the document is not the schema of the contract",
            PROFILE_REFERENCE,
        )),
    }

    match fields.get("websiteUrl") {
        Some(Value::String(website_url)) => {
            check_an_address(website_url, "websiteUrl", &mut issues)
        }
        Some(_) => issues.push(Issue::linter(
            "websiteUrl",
            "the address is not a text",
            PROFILE_REFERENCE,
        )),
        None => {}
    }

    if let Some(packages) = fields.get("packages") {
        check_packages(packages, &mut issues);
    }

    if let Some(remotes) = fields.get("remotes") {
        check_remotes(remotes, &mut issues);
    }

    issues
}

/// The packages of a document against the profile.
///
/// Every slot of a package is checked, and none of them is free text:
///
/// - the **registry type** is one of the enumeration of the deployment;
/// - the **identifier** is a name of that ecosystem, or an address when
///   the ecosystem is the bundle (MCPB);
/// - the **version** is a version and not a range;
/// - the **base URL** of the registry is an address, and an address has
///   no userinfo, no query and no fragment: those are the three places
///   where a credential is written;
/// - the **digest** is a digest.
fn check_packages(packages: &Value, issues: &mut Vec<Issue>) {
    let Some(entries) = packages.as_array() else {
        issues.push(Issue::linter(
            "packages",
            "the packages of the document are not a list",
            PROFILE_REFERENCE,
        ));
        return;
    };
    for (position, entry) in entries.iter().enumerate() {
        let path = schema::index("packages", position);
        let Some(fields) = entry.as_object() else {
            issues.push(Issue::linter(
                &path,
                "the package is not an object of properties",
                PROFILE_REFERENCE,
            ));
            continue;
        };
        for property in fields.keys() {
            if !ACCEPTED_PACKAGE_PROPERTIES.contains(&property.as_str()) {
                issues.push(Issue::linter(
                    &schema::field(&path, property),
                    format!(
                        "the property {property} is not part of the closed publication \
                         profile of a package"
                    ),
                    PROFILE_REFERENCE,
                ));
            }
        }

        // The registry type decides what the other slots mean, so it is
        // checked first: an unknown type has no grammar to check the
        // identifier against.
        let registry_type = match fields.get("registryType") {
            Some(Value::String(found)) if super::REGISTRY_TYPES.contains(&found.as_str()) => {
                Some(found.clone())
            }
            Some(Value::String(found)) => {
                issues.push(Issue::linter(
                    &schema::field(&path, "registryType"),
                    format!(
                        "the registry type {found:?} is not one of the registries of this \
                         deployment ({})",
                        super::REGISTRY_TYPES.join(", ")
                    ),
                    PROFILE_REFERENCE,
                ));
                None
            }
            Some(_) => {
                issues.push(Issue::linter(
                    &schema::field(&path, "registryType"),
                    "the registry type of the package is not a text",
                    PROFILE_REFERENCE,
                ));
                None
            }
            None => {
                issues.push(Issue::linter(
                    &schema::field(&path, "registryType"),
                    "the registry type of the package is required by the contract",
                    PROFILE_REFERENCE,
                ));
                None
            }
        };

        // The identifier is a reference slot: it names a package, and a
        // name has a grammar. The bundle is the exception: it is an
        // address, and it is checked as one.
        match fields.get("identifier") {
            Some(Value::String(found)) => match registry_type.as_deref() {
                Some("mcpb") => {
                    check_an_address(found, &schema::field(&path, "identifier"), issues)
                }
                Some(registry_type) if !super::the_identifier_is_sane(registry_type, found) => {
                    issues.push(Issue::linter(
                        &schema::field(&path, "identifier"),
                        format!(
                            "the identifier {found:?} is not a name of a package of the \
                             registry {registry_type}"
                        ),
                        PROFILE_REFERENCE,
                    ));
                }
                _ => {}
            },
            Some(_) => issues.push(Issue::linter(
                &schema::field(&path, "identifier"),
                "the identifier of the package is not a text",
                PROFILE_REFERENCE,
            )),
            None => issues.push(Issue::linter(
                &schema::field(&path, "identifier"),
                "the identifier of the package is required by the contract",
                PROFILE_REFERENCE,
            )),
        }

        // The version of the package is a version and not a range.
        match fields.get("version") {
            None => {}
            Some(Value::String(found)) => {
                if !super::version_is_sane(found) {
                    issues.push(Issue::linter(
                        &schema::field(&path, "version"),
                        format!(
                            "the version {found:?} of the package is a range and not a version"
                        ),
                        PROFILE_REFERENCE,
                    ));
                }
            }
            Some(_) => issues.push(Issue::linter(
                &schema::field(&path, "version"),
                "the version of the package is not a text",
                PROFILE_REFERENCE,
            )),
        }

        // The base URL of the registry is an address.
        match fields.get("registryBaseUrl") {
            Some(Value::String(base_url)) => {
                check_an_address(base_url, &schema::field(&path, "registryBaseUrl"), issues)
            }
            Some(_) => issues.push(Issue::linter(
                &schema::field(&path, "registryBaseUrl"),
                "the base URL of the registry is not a text",
                PROFILE_REFERENCE,
            )),
            None => {}
        }

        // The digest is a digest.
        if let Some(digest) = fields.get("fileSha256") {
            match digest.as_str() {
                Some(text) if is_a_sha256(text) => {}
                Some(_) => issues.push(Issue::linter(
                    &schema::field(&path, "fileSha256"),
                    "the digest of the package is not a SHA-256 digest",
                    PROFILE_REFERENCE,
                )),
                None => issues.push(Issue::linter(
                    &schema::field(&path, "fileSha256"),
                    "the digest of the package is not a text",
                    PROFILE_REFERENCE,
                )),
            }
        }

        match fields.get("transport") {
            Some(transport) => {
                let Some(transport_fields) = transport.as_object() else {
                    issues.push(Issue::linter(
                        &schema::field(&path, "transport"),
                        "the transport of the package is not an object of properties",
                        PROFILE_REFERENCE,
                    ));
                    continue;
                };
                for property in transport_fields.keys() {
                    if !ACCEPTED_PACKAGE_TRANSPORT_PROPERTIES.contains(&property.as_str()) {
                        issues.push(Issue::linter(
                            &schema::field(&schema::field(&path, "transport"), property),
                            format!(
                                "the property {property} is not part of the closed \
                                 publication profile of a transport"
                            ),
                            PROFILE_REFERENCE,
                        ));
                    }
                }
                if transport_fields.get("type").and_then(Value::as_str)
                    != Some(PACKAGE_TRANSPORT_TYPE)
                {
                    issues.push(Issue::linter(
                        &schema::field(&schema::field(&path, "transport"), "type"),
                        format!(
                            "the transport of a package is {PACKAGE_TRANSPORT_TYPE:?} in \
                             this profile"
                        ),
                        PROFILE_REFERENCE,
                    ));
                }
            }
            None => issues.push(Issue::linter(
                &schema::field(&path, "transport"),
                "the transport of the package is required by the contract",
                PROFILE_REFERENCE,
            )),
        }
    }
}

/// Whether a text is a SHA-256 digest.
fn is_a_sha256(text: &str) -> bool {
    text.len() == 64 && text.chars().all(|character| character.is_ascii_hexdigit())
}

/// The remotes of a document against the profile.
fn check_remotes(remotes: &Value, issues: &mut Vec<Issue>) {
    let Some(entries) = remotes.as_array() else {
        issues.push(Issue::linter(
            "remotes",
            "the remotes of the document are not a list",
            PROFILE_REFERENCE,
        ));
        return;
    };
    for (position, entry) in entries.iter().enumerate() {
        let path = schema::index("remotes", position);
        let Some(fields) = entry.as_object() else {
            issues.push(Issue::linter(
                &path,
                "the remote is not an object of properties",
                PROFILE_REFERENCE,
            ));
            continue;
        };
        for property in fields.keys() {
            if !ACCEPTED_REMOTE_PROPERTIES.contains(&property.as_str()) {
                issues.push(Issue::linter(
                    &schema::field(&path, property),
                    format!(
                        "the property {property} is not part of the closed publication \
                         profile of a remote"
                    ),
                    PROFILE_REFERENCE,
                ));
            }
        }
        match fields.get("type").and_then(Value::as_str) {
            Some(found) if REMOTE_TRANSPORT_TYPES.contains(&found) => {}
            Some(found) => issues.push(Issue::linter(
                &schema::field(&path, "type"),
                format!("the transport {found:?} of a remote is not part of the contract"),
                PROFILE_REFERENCE,
            )),
            None => issues.push(Issue::linter(
                &schema::field(&path, "type"),
                "the type of the remote is required by the contract",
                PROFILE_REFERENCE,
            )),
        }
        match fields.get("url") {
            Some(Value::String(url)) => check_an_address(url, &schema::field(&path, "url"), issues),
            Some(_) => issues.push(Issue::linter(
                &schema::field(&path, "url"),
                "the address of the remote is not a text",
                PROFILE_REFERENCE,
            )),
            None => issues.push(Issue::linter(
                &schema::field(&path, "url"),
                "the address of the remote is required by the contract",
                PROFILE_REFERENCE,
            )),
        }
    }
}

/// An address against the rules of the profile.
///
/// The address is a reference slot, and a reference slot that carries
/// credentials is not a reference: the address has to be an address, and
/// nothing else. A userinfo, a query and a fragment are refused, and
/// with them the three places where a credential is usually written.
fn check_an_address(text: &str, path: &str, issues: &mut Vec<Issue>) {
    if text.chars().any(char::is_whitespace) {
        issues.push(Issue::linter(
            path,
            "the address has whitespace in it",
            PROFILE_REFERENCE,
        ));
        return;
    }
    let Ok(url) = url::Url::parse(text) else {
        issues.push(Issue::linter(
            path,
            "the address is not an address",
            PROFILE_REFERENCE,
        ));
        return;
    };
    if !matches!(url.scheme(), "http" | "https") {
        issues.push(Issue::linter(
            path,
            "the address is not an HTTP address",
            PROFILE_REFERENCE,
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        issues.push(Issue::linter(
            path,
            "the address carries credentials in it",
            PROFILE_REFERENCE,
        ));
    }
    if url.query().is_some() {
        issues.push(Issue::linter(
            path,
            "the address carries a query in it",
            PROFILE_REFERENCE,
        ));
    }
    if url.fragment().is_some() {
        issues.push(Issue::linter(
            path,
            "the address carries a fragment in it",
            PROFILE_REFERENCE,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A document the profile accepts.
    fn a_document() -> Value {
        json!({
            "name": "acme/weather",
            "version": "1.0.0",
            "description": the_description("acme/weather"),
            "remotes": [{ "type": "streamable-http", "url": "https://weather.example.com/mcp" }]
        })
    }

    #[test]
    fn a_document_of_the_profile_is_accepted() {
        assert_eq!(check(&a_document()), Vec::new());
    }

    /// The composed description fits the contract, even with the longest
    /// name the contract admits.
    ///
    /// The name of a server can be two hundred characters, and the
    /// description of the contract admits a hundred. The registry composes
    /// a description that fits: it truncates the name.
    #[test]
    fn the_composed_description_fits_the_contract_with_the_longest_name() {
        // The longest name the contract admits: a namespace of ninety-nine
        // characters, a slash, and a name of a hundred.
        let longest = format!("{}/{}", "n".repeat(99), "w".repeat(100));
        assert_eq!(longest.len(), 200, "the longest name of the contract");
        let description = the_description(&longest);
        assert!(
            description.chars().count() <= MAX_DESCRIPTION_LEN,
            "the composed description fits the contract: {} characters",
            description.chars().count()
        );
        assert!(
            description.starts_with("MCP server nnn"),
            "the description carries the name: {description}"
        );
        assert!(
            description.ends_with("…, published in this registry."),
            "the truncated name is marked: {description}"
        );

        // And a name that fits is not truncated.
        let short = the_description("acme/weather");
        assert_eq!(
            short,
            "MCP server acme/weather, published in this registry."
        );

        // The document of that name passes the profile and the schema.
        let mut document = a_document();
        document["name"] = json!(longest);
        document["description"] = json!(the_description(&longest));
        assert_eq!(check(&document), Vec::new());
        assert_eq!(
            crate::mcp::schema::validate(&document),
            Vec::new(),
            "the document of the longest name is a server.json of the contract"
        );
    }

    #[test]
    fn a_property_that_is_not_part_of_the_profile_is_refused() {
        for property in ["title", "_meta", "icons", "repository", "surprise"] {
            let mut document = a_document();
            document[property] = json!("anything");
            let issues = check(&document);
            assert!(
                issues.iter().any(|issue| issue.path == property),
                "the property {property} is reported: {issues:?}"
            );
        }
    }

    #[test]
    fn a_prose_description_is_refused() {
        let mut document = a_document();
        document["description"] = json!("Configure the token in your client, never publish it.");
        let issues = check(&document);
        assert!(
            issues.iter().any(|issue| issue.path == "description"),
            "the description is reported: {issues:?}"
        );
    }

    #[test]
    fn a_credential_slot_is_refused() {
        let mut document = a_document();
        document["remotes"][0]["headers"] = json!([{
            "name": "Authorization", "value": "Bearer a-secret"
        }]);
        let issues = check(&document);
        assert!(
            issues
                .iter()
                .any(|issue| issue.path == "remotes[0].headers"),
            "the headers are reported: {issues:?}"
        );
    }

    #[test]
    fn an_environment_variable_is_refused() {
        let mut document = a_document();
        document["packages"] = json!([{
            "registryType": "npm",
            "identifier": "weather-mcp",
            "version": "1.0.0",
            "fileSha256": "a".repeat(64),
            "transport": { "type": "stdio" },
            "environmentVariables": [{ "name": "API_KEY", "value": "a-secret" }]
        }]);
        let issues = check(&document);
        assert!(
            issues
                .iter()
                .any(|issue| issue.path == "packages[0].environmentVariables"),
            "the environment variables are reported: {issues:?}"
        );
    }

    #[test]
    fn an_address_with_credentials_in_it_is_refused() {
        for address in [
            "https://user:secret@example.com/mcp",
            "https://example.com/mcp?token=secret",
            "https://example.com/mcp#secret",
        ] {
            let mut document = a_document();
            document["remotes"][0]["url"] = json!(address);
            let issues = check(&document);
            assert!(
                issues.iter().any(|issue| issue.path == "remotes[0].url"),
                "the address {address} is reported: {issues:?}"
            );
        }
    }

    #[test]
    fn a_name_that_is_not_a_name_and_a_range_that_is_not_a_version_are_refused() {
        let mut document = a_document();
        document["name"] = json!("not a name of a server");
        let issues = check(&document);
        assert!(
            issues.iter().any(|issue| issue.path == "name"),
            "the name is reported: {issues:?}"
        );
        let mut document = a_document();
        document["version"] = json!("^1.0.0");
        let issues = check(&document);
        assert!(
            issues.iter().any(|issue| issue.path == "version"),
            "the version is reported: {issues:?}"
        );
    }

    #[test]
    fn the_composed_document_carries_the_composed_description() {
        let document = the_document(
            "acme/weather",
            "1.0.0",
            &the_description("acme/weather"),
            None,
            &[],
            &[],
        );
        assert_eq!(
            document["description"],
            json!(the_description("acme/weather"))
        );
        assert_eq!(
            check(&document),
            Vec::new(),
            "the composed document is accepted by its own profile"
        );
    }

    #[test]
    fn the_composed_description_is_a_function_of_the_name() {
        assert_eq!(
            the_description("acme/weather"),
            the_description("acme/weather")
        );
        assert_ne!(
            the_description("acme/weather"),
            the_description("acme/other")
        );
    }

    /// A document with a package, as the profile accepts it.
    fn a_document_with_a_package() -> Value {
        let mut document = a_document();
        document["packages"] = json!([{
            "registryType": "npm",
            "identifier": "weather-mcp",
            "version": "1.0.0",
            "fileSha256": "a".repeat(64),
            "registryBaseUrl": "https://artifacts.example.com/npm/libs",
            "transport": { "type": "stdio" }
        }]);
        document
    }

    #[test]
    fn a_package_of_the_profile_is_accepted() {
        assert_eq!(check(&a_document_with_a_package()), Vec::new());
    }

    #[test]
    fn a_registry_type_that_is_not_of_the_deployment_is_refused() {
        let mut document = a_document_with_a_package();
        document["packages"][0]["registryType"] = json!("cargo-registry-with-a-credential");
        let issues = check(&document);
        assert!(
            issues
                .iter()
                .any(|issue| issue.path == "packages[0].registryType"),
            "the registry type is reported: {issues:?}"
        );
    }

    #[test]
    fn an_identifier_that_is_not_a_name_is_refused() {
        for identifier in [
            "weather-mcp?token=a-secret",
            "weather mcp",
            "weather-mcp:hunter2-secret",
        ] {
            let mut document = a_document_with_a_package();
            document["packages"][0]["identifier"] = json!(identifier);
            let issues = check(&document);
            assert!(
                issues
                    .iter()
                    .any(|issue| issue.path == "packages[0].identifier"),
                "the identifier {identifier} is reported: {issues:?}"
            );
        }
    }

    #[test]
    fn an_identifier_of_a_bundle_is_an_address_and_not_a_name() {
        let mut document = a_document_with_a_package();
        document["packages"][0]["registryType"] = json!("mcpb");
        document["packages"][0]["identifier"] =
            json!("https://user:hunter2-secret@example.com/weather.mcpb");
        let issues = check(&document);
        assert!(
            issues
                .iter()
                .any(|issue| issue.path == "packages[0].identifier"),
            "the address of the bundle is reported: {issues:?}"
        );

        let mut document = a_document_with_a_package();
        document["packages"][0]["registryType"] = json!("mcpb");
        document["packages"][0]["identifier"] = json!("https://example.com/weather.mcpb");
        assert_eq!(
            check(&document),
            Vec::new(),
            "the address of a bundle without credentials is accepted"
        );
    }

    #[test]
    fn a_base_url_with_credentials_in_it_is_refused() {
        for address in [
            "https://user:secret@example.com/npm",
            "https://example.com/npm?token=secret",
            "https://example.com/npm#secret",
        ] {
            let mut document = a_document_with_a_package();
            document["packages"][0]["registryBaseUrl"] = json!(address);
            let issues = check(&document);
            assert!(
                issues
                    .iter()
                    .any(|issue| issue.path == "packages[0].registryBaseUrl"),
                "the base URL {address} is reported: {issues:?}"
            );
        }
    }

    #[test]
    fn a_version_of_a_package_that_is_a_range_is_refused() {
        for version in [
            "^1.0.0",
            "~1.0.0",
            ">=1.0.0",
            "1.x",
            "latest",
            "1.0.0 || 2.0.0",
        ] {
            let mut document = a_document_with_a_package();
            document["packages"][0]["version"] = json!(version);
            let issues = check(&document);
            assert!(
                issues
                    .iter()
                    .any(|issue| issue.path == "packages[0].version"),
                "the version {version} is reported: {issues:?}"
            );
        }
    }

    #[test]
    fn a_digest_that_is_not_a_digest_is_refused() {
        let mut document = a_document_with_a_package();
        document["packages"][0]["fileSha256"] = json!("not-a-digest");
        let issues = check(&document);
        assert!(
            issues
                .iter()
                .any(|issue| issue.path == "packages[0].fileSha256"),
            "the digest is reported: {issues:?}"
        );
    }

    #[test]
    fn the_accepted_properties_are_properties_of_the_contract() {
        let known = crate::mcp::schema::the_properties_of_the_contract();
        for property in ACCEPTED_PROPERTIES {
            assert!(
                known.contains(&property.to_string()),
                "{property} is a property of the contract"
            );
        }
    }

    /// The registry type is a controlled value: it is one of the
    /// enumeration, written exactly as the enumeration writes it. A type
    /// in capitals or padded would be stored and served as written, and
    /// a client compares it as written.
    #[test]
    fn a_registry_type_that_is_not_written_exactly_is_refused() {
        for registry_type in ["NPM", "Npm", "npm ", " npm"] {
            let mut document = a_document_with_a_package();
            document["packages"][0]["registryType"] = json!(registry_type);
            let issues = check(&document);
            assert!(
                issues
                    .iter()
                    .any(|issue| issue.path == "packages[0].registryType"
                        && issue.r#type == "linter"
                        && issue.reference == PROFILE_REFERENCE),
                "{registry_type:?} is reported: {issues:?}"
            );
        }
    }

    #[test]
    fn an_identifier_of_every_ecosystem_with_a_credential_in_it_is_refused() {
        for (registry_type, identifier) in [
            ("npm", "weather mcp"),
            ("npm", "weather-mcp?token=hunter2-secret"),
            ("pypi", "demo?token=hunter2-secret"),
            ("cargo", "demo:hunter2-secret"),
            ("nuget", "Demo.Token=hunter2-secret"),
            ("oci", "registry:5000/image"),
            ("oci", "image?token=hunter2-secret"),
        ] {
            let mut document = a_document_with_a_package();
            document["packages"][0]["registryType"] = json!(registry_type);
            document["packages"][0]["identifier"] = json!(identifier);
            let issues = check(&document);
            assert!(
                issues
                    .iter()
                    .any(|issue| issue.path == "packages[0].identifier"),
                "the identifier {identifier:?} of {registry_type} is reported: {issues:?}"
            );
        }
    }

    /// An image is the repository that holds it: its identifier is a key
    /// of this deployment, and a key may carry capitals and underscores.
    #[test]
    fn an_image_is_named_after_its_repository() {
        for identifier in ["private-image", "My_Image", "team.image"] {
            let mut document = a_document_with_a_package();
            document["packages"][0]["registryType"] = json!("oci");
            document["packages"][0]["identifier"] = json!(identifier);
            assert_eq!(
                check(&document),
                Vec::new(),
                "{identifier} is a key of a repository"
            );
        }
    }

    /// A name that arrives padded is not stored padded: some grammars
    /// read around the whitespace, and the profile does not.
    #[test]
    fn an_identifier_that_arrives_padded_is_refused() {
        for (registry_type, identifier) in [("pypi", " demo"), ("oci", " image")] {
            let mut document = a_document_with_a_package();
            document["packages"][0]["registryType"] = json!(registry_type);
            document["packages"][0]["identifier"] = json!(identifier);
            let issues = check(&document);
            assert!(
                issues
                    .iter()
                    .any(|issue| issue.path == "packages[0].identifier"),
                "the identifier {identifier:?} of {registry_type} is reported: {issues:?}"
            );
        }
    }
}
