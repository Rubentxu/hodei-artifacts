//! `hodei-artifacts-cli`: a thin terminal client over the served read
//! profile of Hodei Artifacts.
//!
//! The argument parser is hand-written on purpose: the whole surface is
//! six read subcommands, and a parser framework would cost more than the
//! surface it parses. The contract is the one the server serves; this
//! binary adds an invocation shape and nothing else.
//!
//! Output discipline: on success `stdout` carries the response body
//! exactly as the server sent it and nothing else. On failure `stdout`
//! stays empty and `stderr` carries one JSON object with `error`,
//! `message`, `correlation_id` and `status`. Progress lines go to
//! `stderr` only, and only with `--verbose`.
//!
//! The credential travels in the environment variable
//! `HODEI_ARTIFACTS_TOKEN` and nowhere else: an argument would be
//! visible in the process list of every other tool on the machine.

use hodei_artifacts_cli::{Client, ClientError, DEFAULT_BASE_URL};
use std::io::{Read, Write};

const USAGE: &str = "\
Usage: hodei-artifacts-cli [--base-url <url>] [--verbose] <command> [args]

Commands (read surface, served REST contract):
  capabilities            GET  /api/v1/capabilities
  search key=value ...    GET  /api/v1/search with passthrough query pairs
  repositories            GET  /api/v1/catalog/repositories
  repository <name>       GET  /api/v1/catalog/repositories/<name>/configuration
  evidence <id>           GET  /api/v1/evidence/<id>
  investigate [file]      POST /api/v1/investigations, JSON body from file or
                               stdin (a file named \"-\" also reads stdin)

Environment:
  HODEI_ARTIFACTS_TOKEN   Bearer credential (required; never an argument)
  HODEI_ARTIFACTS_BASE_URL  Base URL when --base-url is not given

Exit codes: 0 ok, 1 usage/transport, 2 HTTP 4xx, 3 HTTP 5xx.
";

/// One parsed subcommand, carrying exactly what the served route needs.
enum Command {
    Capabilities,
    Search(Vec<(String, String)>),
    Repositories,
    Repository(String),
    Evidence(String),
    Investigate(Option<String>),
}

impl Command {
    /// The method and path shown in a `--verbose` progress line.
    fn method_path(&self) -> (&'static str, String) {
        match self {
            Command::Capabilities => ("GET", "/api/v1/capabilities".to_string()),
            Command::Search(_) => ("GET", "/api/v1/search".to_string()),
            Command::Repositories => ("GET", "/api/v1/catalog/repositories".to_string()),
            Command::Repository(name) => (
                "GET",
                format!("/api/v1/catalog/repositories/{name}/configuration"),
            ),
            Command::Evidence(id) => ("GET", format!("/api/v1/evidence/{id}")),
            Command::Investigate(_) => ("POST", "/api/v1/investigations".to_string()),
        }
    }
}

/// What a coherent invocation names: where to talk, how loudly, and what
/// to ask for.
struct Invocation {
    base_url: String,
    verbose: bool,
    command: Command,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(run().await as u8)
}

async fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let invocation = match parse(&args) {
        Ok(Some(invocation)) => invocation,
        Ok(None) => return 0,
        Err(error) => return fail(&error),
    };

    let token = std::env::var("HODEI_ARTIFACTS_TOKEN").unwrap_or_default();
    let client = match Client::new(&invocation.base_url, &token) {
        Ok(client) => client,
        Err(error) => return fail(&error),
    };

    let (method, path) = invocation.command.method_path();
    if invocation.verbose {
        eprintln!(
            "> {method} {}{path} (x-request-id: {})",
            client.base_url(),
            client.request_id()
        );
    }

    let result = dispatch(&client, &invocation.command).await;
    match result {
        Ok(body) => {
            let stdout = std::io::stdout();
            let mut lock = stdout.lock();
            if lock.write_all(body.as_bytes()).is_err() {
                return fail(&ClientError::Transport(
                    "cannot write the response body to stdout".to_string(),
                ));
            }
            0
        }
        Err(error) => fail(&error),
    }
}

/// Send the one request the invocation names and return the served body
/// untouched.
async fn dispatch(client: &Client, command: &Command) -> Result<String, ClientError> {
    match command {
        Command::Capabilities => client.capabilities().await,
        Command::Search(params) => client.search(params).await,
        Command::Repositories => client.repositories().await,
        Command::Repository(name) => client.repository(name).await,
        Command::Evidence(id) => client.evidence(id).await,
        Command::Investigate(source) => {
            let body = read_investigate_body(source.as_deref())?;
            client.investigate(&body).await
        }
    }
}

/// Read the investigation body from its file, or from stdin when no file
/// (or `-`) is named. The bytes are returned as they are.
fn read_investigate_body(source: Option<&str>) -> Result<String, ClientError> {
    match source {
        Some("-") | None => {
            let mut body = String::new();
            std::io::stdin()
                .read_to_string(&mut body)
                .map_err(|error| {
                    ClientError::Usage(format!("cannot read the investigate body: {error}"))
                })?;
            Ok(body)
        }
        Some(path) => std::fs::read_to_string(path).map_err(|error| {
            ClientError::Usage(format!("cannot read the investigate body file: {error}"))
        }),
    }
}

/// Report a failure as one JSON object on `stderr` and return its exit
/// code. `stdout` is never touched here.
fn fail(error: &ClientError) -> i32 {
    let body = serde_json::json!({
        "error": error.kind(),
        "message": error.message(),
        "correlation_id": error.correlation_id(),
        "status": error.status(),
    });
    eprintln!("{body}");
    error.exit_code()
}

/// Parse the invocation.
///
/// `Ok(None)` means help was asked and already printed. A `--token`
/// argument is refused wherever it appears: the credential belongs to
/// the environment, and an invocation that names it as an argument is
/// incoherent before it is anything else.
fn parse(args: &[String]) -> Result<Option<Invocation>, ClientError> {
    if args
        .iter()
        .any(|arg| arg == "--token" || arg.starts_with("--token="))
    {
        return Err(ClientError::Usage(
            "the token is never accepted as an argument: set HODEI_ARTIFACTS_TOKEN".to_string(),
        ));
    }

    let mut base_url: Option<String> = None;
    let mut verbose = false;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "--help" | "-h" => {
                print!("{USAGE}");
                return Ok(None);
            }
            "--verbose" => {
                if verbose {
                    return Err(ClientError::Usage(
                        "--verbose given more than once".to_string(),
                    ));
                }
                verbose = true;
                index += 1;
            }
            "--base-url" => {
                if base_url.is_some() {
                    return Err(ClientError::Usage(
                        "--base-url given more than once".to_string(),
                    ));
                }
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| ClientError::Usage("--base-url needs a value".to_string()))?;
                base_url = Some(value.clone());
                index += 2;
            }
            _ if arg.starts_with("--base-url=") => {
                if base_url.is_some() {
                    return Err(ClientError::Usage(
                        "--base-url given more than once".to_string(),
                    ));
                }
                base_url = Some(arg["--base-url=".len()..].to_string());
                index += 1;
            }
            _ => break,
        }
    }

    let Some(subcommand) = args.get(index) else {
        return Err(ClientError::Usage(format!(
            "a subcommand is required\n{USAGE}"
        )));
    };
    let mut rest: Vec<String> = args[index + 1..].to_vec();
    // --verbose is also accepted after the subcommand; it is the only
    // global flag with that courtesy, and search pairs keep their
    // passthrough shape because a pair always contains '='. Like
    // --base-url, it may appear once in total: a second occurrence,
    // before or after the subcommand, is a usage error.
    let verbose_after = rest.iter().filter(|arg| *arg == "--verbose").count();
    if verbose_after > 0 {
        if verbose || verbose_after > 1 {
            return Err(ClientError::Usage(
                "--verbose given more than once".to_string(),
            ));
        }
        verbose = true;
        rest.retain(|arg| arg != "--verbose");
    }

    let command = match subcommand.as_str() {
        "capabilities" => {
            reject_extra(subcommand, &rest)?;
            Command::Capabilities
        }
        "repositories" => {
            reject_extra(subcommand, &rest)?;
            Command::Repositories
        }
        "search" => Command::Search(search_params(&rest)?),
        "repository" => Command::Repository(one_argument(subcommand, &rest, "repository name")?),
        "evidence" => Command::Evidence(one_argument(subcommand, &rest, "evidence identifier")?),
        "investigate" => Command::Investigate(investigate_source(&rest)?),
        other => {
            return Err(ClientError::Usage(format!(
                "unknown subcommand `{other}`\n{USAGE}"
            )));
        }
    };

    let base_url = base_url
        .or_else(|| std::env::var("HODEI_ARTIFACTS_BASE_URL").ok())
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
    Ok(Some(Invocation {
        base_url,
        verbose,
        command,
    }))
}

fn reject_extra(subcommand: &str, rest: &[String]) -> Result<(), ClientError> {
    if rest.is_empty() {
        Ok(())
    } else {
        Err(ClientError::Usage(format!(
            "subcommand `{subcommand}` takes no argument: {}",
            rest.join(" ")
        )))
    }
}

fn one_argument(subcommand: &str, rest: &[String], what: &str) -> Result<String, ClientError> {
    match rest {
        [value] if !value.trim().is_empty() => Ok(value.clone()),
        [_] => Err(ClientError::Usage(format!(
            "subcommand `{subcommand}` needs a non-empty {what}"
        ))),
        [] => Err(ClientError::Usage(format!(
            "subcommand `{subcommand}` needs a {what}"
        ))),
        _ => Err(ClientError::Usage(format!(
            "subcommand `{subcommand}` takes exactly one argument: {}",
            rest.join(" ")
        ))),
    }
}

fn investigate_source(rest: &[String]) -> Result<Option<String>, ClientError> {
    match rest {
        [] => Ok(None),
        [source] => Ok(Some(source.clone())),
        _ => Err(ClientError::Usage(format!(
            "subcommand `investigate` takes at most one file: {}",
            rest.join(" ")
        ))),
    }
}

/// The search pairs are passed through as `key=value` tokens. A token
/// without `=` (or with an empty key) does not say what it says, and the
/// invocation is refused before anything is sent.
fn search_params(rest: &[String]) -> Result<Vec<(String, String)>, ClientError> {
    let mut params = Vec::with_capacity(rest.len());
    for token in rest {
        let Some((key, value)) = token.split_once('=') else {
            return Err(ClientError::Usage(format!(
                "search parameter `{token}` is not a key=value pair"
            )));
        };
        if key.is_empty() {
            return Err(ClientError::Usage(format!(
                "search parameter `{token}` has an empty key"
            )));
        }
        params.push((key.to_string(), value.to_string()));
    }
    Ok(params)
}
