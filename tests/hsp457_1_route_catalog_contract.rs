//! The served route plan and the derived contract must agree in both directions.
//!
//! The plan is extracted from the production source of `src/router.rs` by
//! slicing every route-builder function and reading each `.route` call with
//! the methods it declares, applying the prefix the mount carries. The
//! extractor fails closed: a route it cannot interpret, a mount it does not
//! know, a second nest or a route served by a mechanism it does not model
//! turns the suite red instead of guessing. A `.fallback` inside a `.route`
//! call belongs to the route the extractor already read; a fallback applied
//! to the router itself is a mechanism of its own, and the only one the
//! source pins is the web console, by its exact handler expression. Two
//! routed paths are constants
//! defined in other source files (`DOCUMENT_URL`, `TOKEN_PATH`); the
//! extractor reads their values from their own files and refuses an unknown
//! constant. Commented-out route declarations do not exist: comments are
//! stripped before parsing, so a rejected route is neither served nor
//! announced until someone wires it for real.
//!
//! The comparison runs against the derived authority, the document served at
//! the documentation URL (`docs/openapi/served.json`):
//!
//! - every route the router serves must be announced by the document or be
//!   declared unannounced here, each with its written justification;
//! - every operation the document announces must be served by the router: a
//!   phantom catalog entry is as red as a hidden route.
//!
//! The plan is the declared surface of the source. Conditional surfaces (raw
//! content, packslip, the OCI distribution pull surface, the investigations)
//! are extracted whole and their exclusions cover them entirely, so the
//! comparison does not depend on which deployments enable them. The HEAD
//! requests that axum answers automatically for a GET route are runtime
//! behavior, not a declared operation, and they are not extracted.

use std::collections::{BTreeMap, BTreeSet};

const ROUTER_SOURCE: &str = include_str!("../src/router.rs");
const LOGIN_SOURCE: &str = include_str!("../src/login.rs");
const BOOTSTRAP_SOURCE: &str = include_str!("../src/bootstrap.rs");
const OPENAPI_SOURCE: &str = include_str!("../src/openapi/mod.rs");
const OCI_TOKEN_SOURCE: &str = include_str!("../src/oci/token.rs");
const SERVED_CONTRACT_SOURCE: &str = include_str!("../docs/openapi/served.json");

/// The methods a route can declare and the document can announce.
const HTTP_METHODS: [&str; 8] = [
    "delete", "get", "head", "options", "patch", "post", "put", "trace",
];

/// The prefix the administrative surface is nested under.
const ADMIN_PREFIX: &str = "/api/v1";

/// The route-builder functions of the production source, the prefix their
/// routes are mounted under, and the exact number of `.route` calls the
/// extractor must find in each one. A builder whose routes mount through a
/// merge into a nested builder carries the prefix of its host. A drift in any
/// count is red: either the extractor lost routes while slicing, or the
/// served surface changed, and both demand a conscious update here.
const ROUTE_BUILDERS: &[(&str, &str, usize)] = &[
    ("build_router", "", 5),
    ("documentation_routes", "", 1),
    ("admin_v1_routes", ADMIN_PREFIX, 28),
    ("policy_studio_routes", ADMIN_PREFIX, 7),
    ("oci_routes", "", 3),
    ("packslip_routes", "", 2),
    ("raw_routes", "", 14),
    ("mcp_routes", "", 6),
    ("repository_v1_routes", ADMIN_PREFIX, 39),
    ("investigation_route", ADMIN_PREFIX, 3),
    ("knowledge_route", ADMIN_PREFIX, 3),
    ("simulation_route", ADMIN_PREFIX, 2),
    // The conditional IAM administration surface: extracted whole like
    // every other conditional surface, so the comparison does not
    // depend on whether this deployment wires the authority.
    ("iam_admin_routes", ADMIN_PREFIX, 14),
    // The browser login mount: it declares no `.route` call of its
    // own (the routes belong to the pinned `hodei-authn` crate,
    // handed over as an opaque router), so its count is zero and the
    // extractor pins the mount and declares the crate's four routes
    // in the plan, exactly as it pins the Swagger UI mount.
    ("browser_login_routes", "", 0),
];

/// The mounts each builder performs, as the extractor reads the argument of
/// every `.merge` call. A name without a parenthesis must match the argument
/// exactly (a variable of the builder); a name with one must prefix it (a
/// direct call). An unknown merge is red: the extractor cannot vouch for the
/// routes of a builder it does not slice.
const EXPECTED_MERGES: &[(&str, &[&str])] = &[
    (
        "build_router",
        &[
            "health",
            "login",
            "raw",
            "packslip",
            "mcp",
            "oci",
            "documentation_routes(",
            "repositories",
        ],
    ),
    ("documentation_routes", &["SwaggerUi::new("]),
    (
        "admin_v1_routes",
        &["policy_studio_routes(", "iam_admin_routes("],
    ),
    (
        "repository_v1_routes",
        &[
            "investigation_route(",
            "knowledge_route(",
            "simulation_route(",
        ],
    ),
    ("policy_studio_routes", &[]),
    ("oci_routes", &[]),
    ("packslip_routes", &[]),
    ("raw_routes", &[]),
    ("mcp_routes", &[]),
    ("investigation_route", &[]),
    ("knowledge_route", &[]),
    // Leaf builders: a merge appearing inside either body is red,
    // because the extractor does not slice whatever it would mount.
    ("iam_admin_routes", &[]),
    ("browser_login_routes", &[]),
];

const DATA_PLANE_GRAMMAR: &str = "the data plane of a format dialect: the grammar of the ecosystem travels on catch-all paths and is not an administrative operation of this catalog";
const OCI_PROTOCOL: &str = "the OCI distribution protocol: container clients speak its own specification, served by a surface of its own";
const MCP_DIALECT: &str = "the descriptor registry dialect: the upstream contract of the MCP registry, which a client written for it expects verbatim";
const WELL_KNOWN_CONTRACT: &str =
    "a well-known document of its own contract, read by clients that never consult this catalog";
const BROWSER_LOGIN: &str = "the browser OIDC login surface of the pinned hodei-authn crate (LOGIN_PATH, CALLBACK_PATH, ME_PATH and LOGOUT_PATH), mounted only when security.authentication is declared and wired: redirects and session cookies, not JSON operations of this catalog";

/// A route the router serves and the derived document does not announce,
/// with the written justification for the absence.
struct UnannouncedRoute {
    path: &'static str,
    methods: &'static [&'static str],
    reason: &'static str,
}

const UNANNOUNCED: &[UnannouncedRoute] = &[
    // The served contract itself and the documentation UI.
    UnannouncedRoute {
        path: "/api-docs/openapi.json",
        methods: &["get"],
        reason: "the served contract document itself: its bytes are the authority this suite compares against",
    },
    UnannouncedRoute {
        path: "/swagger-ui",
        methods: &["get"],
        reason: "the documentation UI mounted by SwaggerUi at its prefix, not an API operation",
    },
    UnannouncedRoute {
        path: "/metrics",
        methods: &["get"],
        reason: "the Prometheus text exposition scraped in-cluster at the root (DIST-06 / HSP-541): a scrape surface of its own contract, not an API operation; the detailed snapshot remains the gated /api/v1/metrics",
    },
    // The well-known documents of their own contracts.
    UnannouncedRoute {
        path: "/.well-known/terraform.json",
        methods: &["get"],
        reason: WELL_KNOWN_CONTRACT,
    },
    UnannouncedRoute {
        path: "/.well-known/packslip.json",
        methods: &["get"],
        reason: WELL_KNOWN_CONTRACT,
    },
    UnannouncedRoute {
        path: "/.well-known/packslip/{*project}",
        methods: &["get"],
        reason: WELL_KNOWN_CONTRACT,
    },
    // The data plane of the format dialects.
    UnannouncedRoute {
        path: "/repository/{*target}",
        methods: &["put", "get", "head", "delete"],
        reason: DATA_PLANE_GRAMMAR,
    },
    UnannouncedRoute {
        path: "/npm/{*target}",
        methods: &["get", "head", "put", "delete"],
        reason: DATA_PLANE_GRAMMAR,
    },
    UnannouncedRoute {
        path: "/pypi/{*target}",
        methods: &["get", "head", "post"],
        reason: DATA_PLANE_GRAMMAR,
    },
    UnannouncedRoute {
        path: "/cargo/{*target}",
        methods: &["get", "put"],
        reason: DATA_PLANE_GRAMMAR,
    },
    UnannouncedRoute {
        path: "/apt/{*target}",
        methods: &["get", "put"],
        reason: DATA_PLANE_GRAMMAR,
    },
    UnannouncedRoute {
        path: "/yum/{*target}",
        methods: &["get", "put"],
        reason: DATA_PLANE_GRAMMAR,
    },
    UnannouncedRoute {
        path: "/terraform/{*target}",
        methods: &["get"],
        reason: DATA_PLANE_GRAMMAR,
    },
    UnannouncedRoute {
        path: "/conan/{*target}",
        methods: &["get", "head", "put"],
        reason: DATA_PLANE_GRAMMAR,
    },
    UnannouncedRoute {
        path: "/galaxy/{*target}",
        methods: &["get", "head", "post"],
        reason: DATA_PLANE_GRAMMAR,
    },
    UnannouncedRoute {
        path: "/go/{*target}",
        methods: &["get", "put"],
        reason: DATA_PLANE_GRAMMAR,
    },
    UnannouncedRoute {
        path: "/hf/{*target}",
        methods: &["get", "head", "post", "put"],
        reason: DATA_PLANE_GRAMMAR,
    },
    UnannouncedRoute {
        path: "/apm/{*target}",
        methods: &["get", "head", "put"],
        reason: DATA_PLANE_GRAMMAR,
    },
    UnannouncedRoute {
        path: "/nuget/{*target}",
        methods: &["get", "put"],
        reason: DATA_PLANE_GRAMMAR,
    },
    UnannouncedRoute {
        path: "/helm/{*target}",
        methods: &["get", "head", "put"],
        reason: DATA_PLANE_GRAMMAR,
    },
    // The OCI distribution surface.
    UnannouncedRoute {
        path: "/v2/",
        methods: &["get"],
        reason: OCI_PROTOCOL,
    },
    UnannouncedRoute {
        path: "/v2/{*target}",
        methods: &["get", "head", "post", "patch", "put", "delete"],
        reason: OCI_PROTOCOL,
    },
    UnannouncedRoute {
        path: "/token",
        methods: &["get", "post"],
        reason: "the credential endpoint of the distribution surface: part of its protocol, opened and closed with it",
    },
    // The read dialect of the MCP descriptor registry.
    UnannouncedRoute {
        path: "/v0.1/ping",
        methods: &["get"],
        reason: MCP_DIALECT,
    },
    UnannouncedRoute {
        path: "/v0.1/version",
        methods: &["get"],
        reason: MCP_DIALECT,
    },
    UnannouncedRoute {
        path: "/v0.1/servers",
        methods: &["get"],
        reason: MCP_DIALECT,
    },
    UnannouncedRoute {
        path: "/v0.1/servers/{name}/versions",
        methods: &["get"],
        reason: MCP_DIALECT,
    },
    UnannouncedRoute {
        path: "/v0.1/servers/{name}/versions/{version}",
        methods: &["get"],
        reason: MCP_DIALECT,
    },
    UnannouncedRoute {
        path: "/v0.1/validate",
        methods: &["post"],
        reason: MCP_DIALECT,
    },
    // The publication and the private view of MCP descriptors.
    UnannouncedRoute {
        path: "/api/v1/mcp/servers/{name}/versions/{version}",
        methods: &["put", "get"],
        reason: MCP_DIALECT,
    },
    UnannouncedRoute {
        path: "/api/v1/mcp/mirror/sync",
        methods: &["post"],
        reason: MCP_DIALECT,
    },
    UnannouncedRoute {
        path: "/api/v1/mcp/mirror/descriptors/{name}/versions/{version}",
        methods: &["put"],
        reason: MCP_DIALECT,
    },
    UnannouncedRoute {
        path: "/api/v1/mcp/mirror/servers",
        methods: &["get"],
        reason: MCP_DIALECT,
    },
    UnannouncedRoute {
        path: "/api/v1/mcp/mirror/servers/{name}/versions/{version}",
        methods: &["get"],
        reason: MCP_DIALECT,
    },
    // The bytes of one frozen path: raw octet-stream content, not a JSON
    // operation of the administrative plane.
    UnannouncedRoute {
        path: "/api/v1/freezes/{id}/content/{*path}",
        methods: &["get"],
        reason: "the bytes of one frozen path: raw octet-stream content, not a JSON operation with a stable schema",
    },
    // The browser login surface of the pinned hodei-authn crate,
    // mounted through browser_login_routes only when the deployment
    // declares and wires security.authentication.
    UnannouncedRoute {
        path: "/auth/login",
        methods: &["get"],
        reason: BROWSER_LOGIN,
    },
    UnannouncedRoute {
        path: "/auth/callback",
        methods: &["get"],
        reason: BROWSER_LOGIN,
    },
    UnannouncedRoute {
        path: "/me",
        methods: &["get"],
        reason: BROWSER_LOGIN,
    },
    UnannouncedRoute {
        path: "/auth/logout",
        methods: &["post"],
        reason: BROWSER_LOGIN,
    },
];

/// The source of one route-builder function, from its signature to the line
/// its body closes at column zero, the way rustfmt lays a top-level item out.
fn function_source(builder: &str) -> String {
    let marker = format!("fn {builder}(");
    let start = ROUTER_SOURCE
        .find(&marker)
        .unwrap_or_else(|| panic!("the route builder {builder} is not defined in src/router.rs"));
    let body = &ROUTER_SOURCE[start..];
    let end = body.find("\n}").unwrap_or_else(|| {
        panic!(
            "the body of {builder} does not close at column zero; the extractor refuses to slice it"
        )
    });
    body[..end].to_string()
}

/// Removes line and block comments without touching string literals.
fn strip_comments(source: &str) -> String {
    let mut clean = String::with_capacity(source.len());
    let mut chars = source.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            clean.push(c);
            match c {
                '\\' => {
                    if let Some(escaped) = chars.next() {
                        clean.push(escaped);
                    }
                }
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                clean.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                while let Some(next) = chars.peek() {
                    if *next == '\n' {
                        break;
                    }
                    chars.next();
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '*' && chars.peek() == Some(&'/') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => clean.push(c),
        }
    }
    clean
}

/// Reads one call: the text inside its parentheses and the offset after the
/// closing one, honouring string literals and nested calls.
fn balanced_inner<'a>(body: &'a str, builder: &str, what: &str) -> (&'a str, usize) {
    let mut depth = 1usize;
    let mut in_string = false;
    for (offset, c) in body.char_indices() {
        if in_string {
            match c {
                '\\' => {}
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return (&body[..offset], offset + 1);
                }
            }
            _ => {}
        }
    }
    panic!("the {what} call of {builder} never closes; the extractor refuses to guess");
}

/// Splits the two arguments of a `.route` call at its top-level comma.
fn split_route_call<'a>(body: &'a str, builder: &str) -> (&'a str, &'a str, usize) {
    let mut depth = 1usize;
    let mut in_string = false;
    let mut comma = None;
    for (offset, c) in body.char_indices() {
        if in_string {
            match c {
                '\\' => {}
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    let end = comma.unwrap_or_else(|| {
                        panic!("the .route call of {builder} has one argument; the extractor refuses to guess")
                    });
                    return (&body[..end], body[end + 1..offset].trim(), offset + 1);
                }
            }
            ',' if depth == 1 && comma.is_none() => comma = Some(offset),
            _ => {}
        }
    }
    panic!("the .route call of {builder} never closes; the extractor refuses to guess");
}

/// The value of a `const NAME: &str = "..."` definition in a source file.
fn const_string_value(source: &str, name: &str, file: &str) -> String {
    let marker = format!("const {name}: &str = ");
    let start = source
        .find(&marker)
        .unwrap_or_else(|| panic!("the constant {name} is not defined as a string in {file}"));
    let rest = source[start + marker.len()..].trim_start();
    let rest = rest
        .strip_prefix('"')
        .unwrap_or_else(|| panic!("the constant {name} of {file} does not start a string literal"));
    let end = rest.find('"').unwrap_or_else(|| {
        panic!("the constant {name} of {file} does not close its string literal")
    });
    let value = &rest[..end];
    assert!(
        !value.contains('\\'),
        "the constant {name} of {file} carries escapes; the extractor refuses to unescape it"
    );
    value.to_string()
}

/// The path of one route: a literal, or a constant the extractor resolves
/// from the file that defines it. Anything else is red.
fn route_path(expression: &str, builder: &str) -> String {
    let expression = expression.trim();
    if let Some(rest) = expression.strip_prefix('"') {
        let end = rest.find('"').unwrap_or_else(|| {
            panic!("the path of a route of {builder} does not close its literal")
        });
        let literal = &rest[..end];
        assert!(
            !literal.contains('\\'),
            "the path \"{literal}\" of {builder} carries escapes; the extractor refuses to unescape it"
        );
        return normalize_path(literal);
    }
    let identifier: String = expression
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == ':')
        .collect();
    assert!(
        !identifier.is_empty() && identifier.len() == expression.len(),
        "the path expression \"{expression}\" of {builder} is neither a literal nor a plain constant; the extractor refuses to guess"
    );
    let name = identifier.rsplit("::").next().unwrap_or(&identifier);
    let value = match name {
        "DOCUMENT_URL" => const_string_value(OPENAPI_SOURCE, "DOCUMENT_URL", "src/openapi/mod.rs"),
        "TOKEN_PATH" => const_string_value(OCI_TOKEN_SOURCE, "TOKEN_PATH", "src/oci/token.rs"),
        other => panic!(
            "the path constant {other} of {builder} is not one the extractor resolves; teach it or use a literal"
        ),
    };
    normalize_path(&value)
}

/// Converts the legacy `:name` parameter style to the `{name}` style the
/// derived document uses, so both sides compare equal. It also drops the
/// `*` of an axum catch-all (`{*path}`): the router's terminal wildcard
/// and the contract's plain terminal path parameter name the same
/// multi-segment capture, because a templating variable cannot carry the
/// marker (validators refuse it) — the operation description says the
/// parameter keeps every remaining segment.
fn normalize_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut chars = path.chars().peekable();
    while let Some(c) = chars.next() {
        let after_slash = out.chars().next_back().map_or(false, |last| last == '/');
        if c == ':' && after_slash {
            let mut name = String::new();
            while let Some(&next) = chars.peek() {
                if next.is_ascii_alphanumeric() || next == '_' {
                    name.push(next);
                    chars.next();
                } else {
                    break;
                }
            }
            if name.is_empty() {
                out.push(':');
            } else {
                out.push('{');
                out.push_str(&name);
                out.push('}');
            }
        } else if c == '*' && out.ends_with('{') {
            // The catch-all marker: `{*path}` and `{path}` compare equal.
            continue;
        } else {
            out.push(c);
        }
    }
    out
}

/// The HTTP methods one method chain declares. A chain call whose name is a
/// known method registers it; `fallback`, `layer` and friends register
/// nothing. A route without methods is refused.
fn chain_methods(chain: &str, builder: &str, path: &str) -> BTreeSet<String> {
    let mut methods = BTreeSet::new();
    let mut identifier = String::new();
    let mut depth = 0usize;
    for c in chain.chars() {
        match c {
            '(' => {
                if depth == 0 {
                    let name = identifier.rsplit("::").next().unwrap_or(&identifier);
                    if HTTP_METHODS.contains(&name) {
                        methods.insert(name.to_owned());
                    }
                }
                depth += 1;
                identifier.clear();
            }
            ')' => {
                depth -= 1;
                identifier.clear();
            }
            _ if depth > 0 => {}
            c if c.is_ascii_alphanumeric() || c == '_' || c == ':' => identifier.push(c),
            _ => identifier.clear(),
        }
    }
    assert!(
        !methods.is_empty(),
        "the route {path} of {builder} declares no HTTP method; the extractor refuses to guess"
    );
    methods
}

/// The served plan: every path the production source routes, with the methods
/// it declares, under the prefix its mount carries.
fn the_served_plan() -> BTreeMap<String, BTreeSet<String>> {
    let mut plan: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (builder, prefix, expected_count) in ROUTE_BUILDERS {
        let body = strip_comments(&function_source(builder));
        let mut found = 0usize;
        let mut cursor = 0usize;
        while let Some(at) = body[cursor..].find(".route(") {
            let call = cursor + at + ".route(".len();
            let (path_expression, chain, consumed) = split_route_call(&body[call..], builder);
            cursor = call + consumed;
            let path = format!("{prefix}{}", route_path(path_expression, builder));
            let methods = chain_methods(chain, builder, &path);
            for method in methods {
                let previous = plan.entry(path.clone()).or_default().insert(method.clone());
                assert!(
                    previous,
                    "the operation {method} {path} is declared twice: {builder} and another builder"
                );
            }
            found += 1;
        }
        assert_eq!(
            found, *expected_count,
            "the builder {builder} declares {found} routes and the extractor expects {expected_count}; either the surface changed or the slice is wrong"
        );
        // The documentation UI is mounted by a merge of the SwaggerUi type,
        // which carries no `.route` call of its own: the extractor pins the
        // mount and declares the prefix of the UI as a served route.
        if *builder == "documentation_routes" {
            assert!(
                body.contains("SwaggerUi::new(\"/swagger-ui\")"),
                "the documentation UI is not mounted at /swagger-ui where the extractor expects it"
            );
            plan.entry("/swagger-ui".to_string())
                .or_default()
                .insert("get".to_owned());
        }
        // The browser login surface is mounted as an opaque router
        // built by the pinned hodei-authn crate: browser_login_routes
        // carries no `.route` call of its own, so the extractor pins
        // the mount expression, the wiring that hands the router over
        // (login.rs builds it, bootstrap.rs installs it) and declares
        // the crate's four routes in the plan. A drift in any pin is
        // red instead of a silently blessed merge: the routes behind
        // `login` are visible here and justified in UNANNOUNCED.
        if *builder == "browser_login_routes" {
            assert!(
                body.contains("app_state.login_routes.clone().unwrap_or_default()"),
                "the browser login mount is not the pinned login_routes expression the extractor expects"
            );
            assert!(
                LOGIN_SOURCE.contains(
                    "oidc_login_router_with_sessions(flow, transactions, sink, sessions.clone(), web)"
                ),
                "src/login.rs does not build the pinned with-sessions login router the extractor expects"
            );
            assert!(
                BOOTSTRAP_SOURCE.contains(".with_login_routes(wiring.router)")
                    && BOOTSTRAP_SOURCE
                        .contains("crate::login::wire_oidc_login_with_sessions("),
                "bootstrap does not install the with-sessions login router where the extractor expects it"
            );
            for (path, method) in [
                ("/auth/login", "get"),
                ("/auth/callback", "get"),
                ("/me", "get"),
                ("/auth/logout", "post"),
            ] {
                plan.entry(path.to_string())
                    .or_default()
                    .insert(method.to_owned());
            }
        }
    }
    assert!(!plan.is_empty(), "the extracted plan is empty");
    plan
}

/// The mounts the builders perform, pinned against the source.
fn assert_mounts(plan_builders: &[(String, String, usize)]) {
    let _ = plan_builders;
    let build = strip_comments(&function_source("build_router"));
    let nest_at = build.find(".nest(\"/api/v1\", api)").unwrap_or_else(|| {
        panic!("the administrative API is not nested under {ADMIN_PREFIX}; the extractor refuses to guess the prefixes")
    });
    assert!(
        build.contains("let admin_api = admin_v1_routes(app_state.clone())"),
        "the administrative surface is not built by admin_v1_routes where the extractor expects it"
    );
    assert!(
        build.contains("let repositories")
            && build.contains("repository_v1_routes(app_state.clone()"),
        "the repository surface is not built by repository_v1_routes where the extractor expects it"
    );
    assert!(
        build.contains("let api = admin_api.merge(repositories)"),
        "the two surfaces under the nest are not the administrative and the repository one"
    );
    for pinned in [
        ".merge(raw)",
        ".merge(packslip)",
        ".merge(mcp)",
        ".merge(oci)",
    ] {
        let at = build
            .find(pinned)
            .unwrap_or_else(|| panic!("the mount {pinned} is missing from build_router"));
        assert!(
            at > nest_at,
            "the mount {pinned} moved before the nest; the prefix model no longer holds"
        );
    }
    // Exactly one nest across the whole production source, and it is the
    // administrative one: a second nest would change the prefixes.
    let mut nests = 0usize;
    for (builder, _, _) in ROUTE_BUILDERS {
        let body = strip_comments(&function_source(builder));
        nests += body.matches(".nest(").count();
    }
    assert_eq!(
        nests, 1,
        "the production source performs {nests} nests and the extractor models one"
    );
}

/// The merge targets of one builder, as the extractor reads them.
fn merge_targets(builder: &str) -> Vec<String> {
    let body = strip_comments(&function_source(builder));
    let mut targets = Vec::new();
    let mut cursor = 0usize;
    while let Some(at) = body[cursor..].find(".merge(") {
        let call = cursor + at + ".merge(".len();
        let (inner, consumed) = balanced_inner(&body[call..], builder, ".merge");
        cursor = call + consumed;
        targets.push(inner.trim().to_string());
    }
    targets
}

/// Every builder merges exactly what the extractor knows about: an unknown
/// merge would mount routes the extractor cannot see.
fn assert_known_merges_only() {
    for (builder, expected) in EXPECTED_MERGES {
        let targets = merge_targets(builder);
        assert_eq!(
            targets.len(),
            expected.len(),
            "the builder {builder} performs {} merges and the extractor knows {}",
            targets.len(),
            expected.len()
        );
        let mut matched = vec![false; expected.len()];
        for target in &targets {
            let hit = expected.iter().position(|name| {
                if name.ends_with('(') {
                    target.starts_with(name)
                } else {
                    target == name
                }
            });
            assert!(
                hit.map_or(false, |at| !matched[at]),
                "the builder {builder} merges \"{target}\" and the extractor does not know it"
            );
            if let Some(at) = hit {
                matched[at] = true;
            }
        }
    }
}

/// The mechanisms that serve routes the extractor does not model.
fn assert_no_unmodelled_mechanism() {
    // The one fallback applied to the router itself that the source pins:
    // the web console, which answers the paths that belong to no surface
    // of the service. Its handler is pinned by its exact expression; a
    // drift there, a second application or any other router-level
    // fallback is red.
    const PINNED_CONSOLE_FALLBACK: &str = "crate::console::ConsoleFallback::new(assets)";
    for (builder, _, _) in ROUTE_BUILDERS {
        let body = strip_comments(&function_source(builder));
        for forbidden in [".route_layer(", ".nest_service(", "MethodRouter::new"] {
            assert!(
                !body.contains(forbidden),
                "the builder {builder} uses {forbidden}; the extractor does not model it and refuses to guess"
            );
        }
        // A fallback answers the requests no declared route matched. Inside
        // a `.route` call it belongs to a route the extractor already read
        // (the method-level fallback of the format dialects, which the
        // route's own methods cover); anywhere else it is a serving
        // mechanism of its own, and a route it served would be neither
        // announced nor declared unannounced.
        let mut route_spans = Vec::new();
        let mut cursor = 0usize;
        while let Some(at) = body[cursor..].find(".route(") {
            let start = cursor + at;
            let call = start + ".route(".len();
            let (_, consumed) = balanced_inner(&body[call..], builder, ".route");
            let end = call + consumed;
            route_spans.push((start, end));
            cursor = end;
        }
        let mut console_fallbacks = 0usize;
        for token in [".fallback(", ".fallback_service("] {
            let mut cursor = 0usize;
            while let Some(step) = body[cursor..].find(token) {
                let at = cursor + step;
                cursor = at + token.len();
                if route_spans
                    .iter()
                    .any(|(start, end)| at >= *start && at < *end)
                {
                    continue;
                }
                if *builder == "build_router"
                    && body[at + token.len()..].starts_with(PINNED_CONSOLE_FALLBACK)
                {
                    console_fallbacks += 1;
                    continue;
                }
                panic!(
                    "the builder {builder} serves a {token} outside the `.route` calls the extractor interprets; a route it serves would be neither announced nor declared unannounced, and the extractor refuses to guess"
                );
            }
        }
        if *builder == "build_router" {
            assert_eq!(
                console_fallbacks, 1,
                "the source applies the pinned console fallback {console_fallbacks} times in build_router and the extractor pins exactly one; teach the extractor what changed"
            );
        }
    }
}

/// The operations one contract document announces: path to methods.
fn the_announced_plan_of(document: &serde_json::Value) -> BTreeMap<String, BTreeSet<String>> {
    let paths = document
        .get("paths")
        .and_then(|paths| paths.as_object())
        .expect("the contract document declares paths");
    let mut announced: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (path, item) in paths {
        for method in HTTP_METHODS {
            if item.get(method).is_some() {
                announced
                    .entry(normalize_path(path))
                    .or_default()
                    .insert(method.to_owned());
            }
        }
    }
    announced
}

/// The document the binary serves, as the extracted plan models it: path to
/// the operations it announces.
fn the_announced_plan() -> BTreeMap<String, BTreeSet<String>> {
    let document: serde_json::Value = serde_json::from_str(SERVED_CONTRACT_SOURCE)
        .expect("docs/openapi/served.json is a JSON document");
    let announced = the_announced_plan_of(&document);
    assert!(
        !announced.is_empty(),
        "the served contract announces nothing"
    );
    announced
}

fn declared_unannounced(path: &str, method: &str) -> bool {
    UNANNOUNCED.iter().any(|entry| {
        normalize_path(entry.path) == normalize_path(path) && entry.methods.contains(&method)
    })
}

#[test]
fn the_extractor_reads_the_whole_declared_surface() {
    let plan = the_served_plan();
    assert_mounts(&[]);
    assert_known_merges_only();
    assert_no_unmodelled_mechanism();
    // The announced subset must agree with the plan in shape: the document
    // only announces paths the router serves under the same normalization.
    let announced = the_announced_plan();
    for path in announced.keys() {
        assert!(
            plan.contains_key(path),
            "the document announces {path} and the extractor did not extract it"
        );
    }
}

#[test]
fn every_served_route_is_announced_or_declared_unannounced() {
    let plan = the_served_plan();
    let announced = the_announced_plan();
    let mut hidden = Vec::new();
    for (path, methods) in &plan {
        for method in methods {
            let is_announced = announced
                .get(path)
                .map_or(false, |operations| operations.contains(method));
            if !is_announced && !declared_unannounced(path, method) {
                hidden.push(format!("{method} {path}"));
            }
        }
    }
    assert!(
        hidden.is_empty(),
        "routes served by the router are neither announced in docs/openapi/served.json nor declared unannounced with a justification: {}",
        hidden.join(", ")
    );
}

#[test]
fn every_announced_operation_is_served_by_the_router() {
    let plan = the_served_plan();
    let announced = the_announced_plan();
    let mut phantom = Vec::new();
    for (path, operations) in &announced {
        match plan.get(path) {
            None => {
                for method in operations {
                    phantom.push(format!("{method} {path}"));
                }
            }
            Some(served) => {
                for method in operations {
                    if !served.contains(method) {
                        phantom.push(format!("{method} {path}"));
                    }
                }
            }
        }
    }
    assert!(
        phantom.is_empty(),
        "the served contract announces operations the router does not declare: {}",
        phantom.join(", ")
    );
}

#[test]
fn every_declared_unannounced_route_is_still_served() {
    let plan = the_served_plan();
    let mut stale = Vec::new();
    for entry in UNANNOUNCED {
        let served = plan.get(&normalize_path(entry.path));
        let covered = entry
            .methods
            .iter()
            .any(|method| served.map_or(false, |methods| methods.contains(*method)));
        if !covered {
            stale.push(entry.path);
        }
    }
    assert!(
        stale.is_empty(),
        "declared unannounced entries cover no served route anymore; remove them from the list: {}",
        stale.join(", ")
    );
}

#[test]
fn every_unannounced_entry_carries_a_written_justification() {
    let mut empty = Vec::new();
    for entry in UNANNOUNCED {
        if entry.reason.trim().is_empty() {
            empty.push(entry.path);
        }
    }
    assert!(
        empty.is_empty(),
        "unannounced entries without a written justification: {}",
        empty.join(", ")
    );
}

#[test]
fn the_embedded_contract_is_the_fresh_derivation() {
    let fresh: serde_json::Value = serde_json::from_slice(
        &hodei_artifacts_api::openapi::export_api_doc().expect("the catalog derives"),
    )
    .expect("the fresh derivation is a JSON document");
    let embedded: serde_json::Value = serde_json::from_str(SERVED_CONTRACT_SOURCE)
        .expect("docs/openapi/served.json is a JSON document");
    let fresh_operations = the_announced_plan_of(&fresh);
    let embedded_operations = the_announced_plan_of(&embedded);
    assert!(
        !fresh_operations.is_empty(),
        "the fresh derivation announces nothing"
    );
    let mut stale = Vec::new();
    for (path, operations) in &embedded_operations {
        for method in operations {
            if fresh_operations
                .get(path)
                .map_or(true, |served| !served.contains(method))
            {
                stale.push(format!("{method} {path}"));
            }
        }
    }
    let mut missing = Vec::new();
    for (path, operations) in &fresh_operations {
        for method in operations {
            if embedded_operations
                .get(path)
                .map_or(true, |served| !served.contains(method))
            {
                missing.push(format!("{method} {path}"));
            }
        }
    }
    assert!(
        stale.is_empty(),
        "the embedded contract announces operations the derivation no longer declares; regenerate docs/openapi/served.json: {}",
        stale.join(", ")
    );
    assert!(
        missing.is_empty(),
        "the derivation declares operations the embedded contract does not announce; regenerate docs/openapi/served.json: {}",
        missing.join(", ")
    );
}

/// The package detail is a JSON metadata operation, announced as such.
///
/// The handler of `GET /api/v1/packages/{repository}/{*path}` answers
/// `Json<PackageView>`: the bytes travel on the content surfaces the view
/// names in its `download` action, never on this route. The route was once
/// declared unannounced with the justification that it "serves bytes",
/// which hid a served JSON operation from every contract comparison. This
/// test rejects that justification if it ever returns: the operation must
/// be announced, no unannounced entry may cover the route, and the served
/// 200 response must be the `PackageView` JSON schema with both path
/// parameters declared, the terminal wildcard keeping every segment of a
/// nested asset path.
#[test]
fn the_package_detail_is_announced_as_a_json_metadata_operation() {
    // The announced form drops the catch-all marker `normalize_path`
    // equates with the router's `{*path}`.
    const PATH: &str = "/api/v1/packages/{repository}/{path}";
    const ROUTER_PATH: &str = "/api/v1/packages/{repository}/{*path}";
    let announced = the_announced_plan();
    assert!(
        announced
            .get(PATH)
            .map_or(false, |operations| operations.contains("get")),
        "the served contract must announce GET {PATH} as a JSON operation"
    );
    assert!(
        !declared_unannounced(ROUTER_PATH, "get"),
        "the package detail must not be declared unannounced: it answers Json<PackageView>, it does not serve bytes"
    );
    for entry in UNANNOUNCED {
        assert!(
            !entry.path.contains("/packages/"),
            "an unannounced entry covers a packages route again: {} ({})",
            entry.path,
            entry.reason
        );
    }
    let document: serde_json::Value = serde_json::from_str(SERVED_CONTRACT_SOURCE)
        .expect("docs/openapi/served.json is a JSON document");
    let operation = &document["paths"][PATH]["get"];
    assert_eq!(
        operation["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/PackageView",
        "the 200 response must be the PackageView JSON schema, not a byte transport"
    );
    let parameters = operation["parameters"]
        .as_array()
        .expect("the package detail declares its path parameters");
    for name in ["repository", "path"] {
        let parameter = parameters
            .iter()
            .find(|parameter| parameter["name"] == name && parameter["in"] == "path")
            .unwrap_or_else(|| panic!("the parameter {name} is declared as a path parameter"));
        assert_eq!(
            parameter["required"], true,
            "the parameter {name} is required: a nested path keeps every segment"
        );
    }
}

/// The ephemeral registry is retired: neither the router nor the served
/// contract carries `/api/v1/repositories` any more, so the path answers
/// the `404` of a route that does not exist. Re-adding the route without
/// the announcement turns the comparator red; re-adding both moves the
/// operation pins of the capabilities and MCP suites.
#[test]
fn the_ephemeral_repository_registry_is_retired() {
    let router = strip_comments(ROUTER_SOURCE);
    assert!(
        !router.contains("\".route(\n            \"/repositories\"")
            && !router.contains(".route(\"/repositories\""),
        "the ephemeral registry route is served again"
    );
    let announced = the_announced_plan();
    assert!(
        !announced.contains_key("/api/v1/repositories"),
        "the served contract announces the retired ephemeral registry again"
    );
    assert!(
        announced.contains_key("/api/v1/catalog/repositories"),
        "the catalog repositories surface survives the retirement"
    );
}

/// The conditional IAM administration surface is announced as the
/// contract a wired deployment serves (HSP-582).
///
/// The router mounts these 14 operations only when the IAM authority
/// is wired (`security.iam_admin_enabled` with bootstrap); unwired,
/// they answer 404. The announcement must therefore carry all of
/// them — a route the extractor now reads can no longer hide behind
/// the conditional — with the mutation contract the handlers enforce:
/// the 13 POST mutations require the `Idempotency-Key` and
/// `X-Expected-Revision` headers and answer `MutationResponse`, and
/// the audit read requires neither and answers `AuditTrailResponse`.
/// No unannounced entry may cover any of them: their absence from the
/// document was the defect, not a justified exclusion.
#[test]
fn the_iam_admin_surface_is_announced_as_a_conditional_contract() {
    const MUTATIONS: [(&str, &str); 13] = [
        ("/api/v1/iam-admin/identities", "CreateIdentityRequest"),
        ("/api/v1/iam-admin/identities/link", "LinkIdentityRequest"),
        (
            "/api/v1/iam-admin/identities/suspend",
            "SetIdentityStatusRequest",
        ),
        (
            "/api/v1/iam-admin/identities/reinstate",
            "SetIdentityStatusRequest",
        ),
        ("/api/v1/iam-admin/groups", "CreateGroupRequest"),
        ("/api/v1/iam-admin/memberships", "MembershipRequest"),
        ("/api/v1/iam-admin/memberships/remove", "MembershipRequest"),
        ("/api/v1/iam-admin/assignments", "AssignmentRequest"),
        ("/api/v1/iam-admin/assignments/remove", "AssignmentRequest"),
        ("/api/v1/iam-admin/roles", "DefineRoleRequest"),
        ("/api/v1/iam-admin/roles/assign", "RoleAssignmentRequest"),
        ("/api/v1/iam-admin/roles/unassign", "RoleAssignmentRequest"),
        (
            "/api/v1/iam-admin/roles/deactivate",
            "DeactivateRoleRequest",
        ),
    ];
    let document: serde_json::Value = serde_json::from_str(SERVED_CONTRACT_SOURCE)
        .expect("docs/openapi/served.json is a JSON document");
    for (path, request_schema) in MUTATIONS {
        let operation = &document["paths"][path]["post"];
        assert!(
            operation.is_object(),
            "the served contract must announce POST {path}"
        );
        assert!(
            !declared_unannounced(path, "post"),
            "POST {path} must not be declared unannounced: it is a JSON operation of the administrative plane"
        );
        assert_eq!(
            operation["requestBody"]["content"]["application/json"]["schema"]["$ref"],
            format!("#/components/schemas/{request_schema}"),
            "POST {path} must announce its {request_schema} body"
        );
        assert_eq!(
            operation["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/MutationResponse",
            "POST {path} must answer the MutationResponse schema"
        );
        let parameters = operation["parameters"]
            .as_array()
            .unwrap_or_else(|| panic!("POST {path} declares its mutation headers"));
        for name in ["Idempotency-Key", "X-Expected-Revision"] {
            let parameter = parameters
                .iter()
                .find(|parameter| parameter["name"] == name && parameter["in"] == "header")
                .unwrap_or_else(|| panic!("POST {path} declares the {name} header"));
            assert_eq!(
                parameter["required"], true,
                "POST {path}: {name} is required by the mutation contract the handler enforces"
            );
        }
    }
    let audit = &document["paths"]["/api/v1/iam-admin/audit"]["get"];
    assert!(
        audit.is_object(),
        "the served contract must announce GET /api/v1/iam-admin/audit"
    );
    assert!(
        !declared_unannounced("/api/v1/iam-admin/audit", "get"),
        "GET /api/v1/iam-admin/audit must not be declared unannounced"
    );
    assert_eq!(
        audit["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/AuditTrailResponse",
        "GET /api/v1/iam-admin/audit must answer the AuditTrailResponse schema"
    );
    let audit_parameters = audit["parameters"].as_array().cloned().unwrap_or_default();
    for name in ["Idempotency-Key", "X-Expected-Revision"] {
        assert!(
            !audit_parameters
                .iter()
                .any(|parameter| { parameter["name"] == name && parameter["required"] == true }),
            "the audit read must not require the {name} mutation header"
        );
    }
}

/// A fabricated operation that no builder serves and no entry
/// declares is visible to the comparison: the announced plan carries
/// it, the served plan does not, and no unannounced entry covers it —
/// the exact inputs under which `every_announced_operation_is_served`
/// and `every_served_route_is_announced_or_declared` turn red. This
/// keeps the helpers honest against a path nobody taught them.
#[test]
fn a_fabricated_undeclared_route_is_detected_by_the_comparison_inputs() {
    const FAKE_PATH: &str = "/api/v1/zz-undeclared-probe";
    let mut document: serde_json::Value =
        serde_json::from_str(SERVED_CONTRACT_SOURCE).expect("the served contract parses");
    document["paths"]
        .as_object_mut()
        .expect("the contract paths object")
        .insert(
            FAKE_PATH.to_string(),
            serde_json::json!({ "post": { "operationId": "zz_undeclared_probe" } }),
        );
    let announced = the_announced_plan_of(&document);
    assert!(
        announced
            .get(FAKE_PATH)
            .map_or(false, |operations| operations.contains("post")),
        "the fabricated operation must be read as announced"
    );
    let plan = the_served_plan();
    assert!(
        !plan.contains_key(FAKE_PATH),
        "no builder serves the fabricated path"
    );
    assert!(
        !declared_unannounced(FAKE_PATH, "post"),
        "no unannounced entry covers the fabricated path"
    );
}
