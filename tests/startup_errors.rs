//! First-boot diagnostics of the binary: a missing configuration and an
//! unusable content directory must say what is expected and what to do,
//! and never print a secret.
//!
//! Every message asserted here comes out of the real binary, with the real
//! loader: nothing is a hand-made error.
//!
//! HSP-314 F2: these run on the graph profile (`RUN_MODE=dgraph`), the
//! productive one, so they need no `legacy` feature. Every diagnostic here is
//! raised before the Alpha is contacted, which is why no Dgraph is needed.
//!
//! The last section is the exception: the TLS material of the graph profile
//! is read when the Alpha IS contacted, so those cases put a local TLS peer
//! (an OpenSSL server) in front of the boot. There is still no Dgraph and no
//! cluster: the peer is a process of this machine.

use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_hodei-artifacts-api");

/// The graph profile, with a credential and an endpoint that are never dialed
/// because every case stops earlier. Nothing here is a real secret.
fn the_graph_profile(command: &mut Command) -> &mut Command {
    command
        .env("RUN_MODE", "dgraph")
        .env("HODEI_GRAPH__ENDPOINT", "127.0.0.1:1")
        .env("HODEI_GRAPH__TLS__ENABLED", "false")
        .env("HODEI_GRAPH__TLS__CA_CERT_PATH", "")
        .env("HODEI_GRAPH__TLS__SERVER_NAME", "")
        .env(
            "HODEI_GRAPH__CREDENTIALS__PASSWORD",
            "placeholder-not-a-secret",
        )
}

fn the_clean_command(dir: &std::path::Path) -> Command {
    let mut command = Command::new(BIN);
    command.current_dir(dir).env_clear();
    command
}

/// A clean command on the graph profile.
fn the_graph_command(dir: &std::path::Path) -> Command {
    let mut command = the_clean_command(dir);
    the_graph_profile(&mut command);
    command
}

#[test]
fn a_missing_config_file_exits_with_the_expected_path_and_the_action() {
    let tmp = tempfile::tempdir().unwrap();
    let output = the_clean_command(tmp.path()).output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected = tmp.path().join("config/default.toml");
    assert!(stderr.contains(&expected.display().to_string()), "{stderr}");
    assert!(stderr.contains("Action:"), "{stderr}");
}

#[test]
fn an_unusable_content_directory_exits_with_the_path_and_never_prints_secrets() {
    let tmp = tempfile::tempdir().unwrap();
    let blocker = tmp.path().join("file");
    std::fs::write(&blocker, "x").unwrap();
    let tmp = the_directory_with_config(&the_shipped_config(), tmp);
    let output = the_graph_command(tmp.path())
        .env("HODEI_CONTENT__BACKEND", "filesystem")
        .env("HODEI_CONTENT__CAS_PATH", blocker.join("cas"))
        .env("HODEI_SECURITY__JWT_SECRET", "super-secret-value-123")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&blocker.display().to_string()), "{stderr}");
    assert!(stderr.contains("HODEI_CONTENT__CAS_PATH"), "{stderr}");
    assert!(!stderr.contains("super-secret-value-123"), "{stderr}");
}

const PEM_BODY: &str = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7VJTUt9Us8cKj";

fn the_shipped_config() -> String {
    std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config/default.toml"),
    )
    .unwrap()
}

/// A working directory whose `config/default.toml` is `contents` and whose
/// `config/dgraph.toml` is the shipped graph profile, in `tmp`.
fn the_directory_with_config(contents: &str, tmp: tempfile::TempDir) -> tempfile::TempDir {
    std::fs::create_dir(tmp.path().join("config")).unwrap();
    std::fs::write(tmp.path().join("config/default.toml"), contents).unwrap();
    std::fs::copy(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config/dgraph.toml"),
        tmp.path().join("config/dgraph.toml"),
    )
    .unwrap();
    tmp
}

/// The same, in a fresh directory.
fn a_fresh_directory_with_config(contents: &str) -> tempfile::TempDir {
    the_directory_with_config(contents, tempfile::tempdir().unwrap())
}

#[test]
fn a_config_without_the_server_section_names_the_section_and_its_variables() {
    let shipped = the_shipped_config();
    let start = shipped
        .find("[server]")
        .expect("the shipped config has [server]");
    let end = shipped[start + 1..]
        .find("\n[")
        .map(|offset| start + 1 + offset)
        .expect("a section follows [server]");
    let without_server = format!("{}{}", &shipped[..start], &shipped[end..]);
    assert!(!without_server.contains("[server]"));
    // Only `default.toml`: the graph profile file would bring its own
    // `[server]` and mask the very section this case removes.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join("config")).unwrap();
    std::fs::write(tmp.path().join("config/default.toml"), &without_server).unwrap();
    let output = the_clean_command(tmp.path()).output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("missing field `server`"), "{stderr}");
    assert!(
        stderr.contains("Required section missing: '[server]'"),
        "{stderr}"
    );
    assert!(stderr.contains("HODEI_SERVER__PORT"), "{stderr}");
    assert!(stderr.contains("config/default.toml"), "{stderr}");
    assert!(!stderr.contains("No configuration file found"), "{stderr}");
}

#[test]
fn a_partial_production_auth_bundle_names_the_variables_and_the_action() {
    let tmp = a_fresh_directory_with_config(&the_shipped_config());
    let output = the_graph_command(tmp.path())
        .env("HODEI_CONTENT__CAS_PATH", tmp.path().join("cas"))
        .env("HODEI_SECURITY__AUTH_JWT_SECRET", "super-secret-value-123")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("HODEI_SECURITY__AUTH_ISSUER"), "{stderr}");
    assert!(
        stderr.contains("HODEI_SECURITY__AUTHORIZATION_SCHEMA_PATH"),
        "{stderr}"
    );
    assert!(!stderr.contains("super-secret-value-123"), "{stderr}");
}

#[test]
fn a_private_key_pasted_into_a_value_never_reaches_the_output() {
    let tmp = a_fresh_directory_with_config(&the_shipped_config());
    let pem = format!("-----BEGIN PRIVATE KEY-----\n{PEM_BODY}\n-----END PRIVATE KEY-----");
    let output = the_graph_command(tmp.path())
        .env("HODEI_SERVER__PORT", &pem)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("Configuration error"), "{text}");
    for leaked in ["BEGIN", "-----", PEM_BODY] {
        assert!(!text.contains(leaked), "{leaked} leaked: {text}");
    }
}

/// Runs the binary and gives it `seconds` to stop on its own; a service that
/// boots would never stop, and the test must not wait for it.
fn the_output_within(mut command: Command, seconds: u64) -> Option<std::process::Output> {
    use std::process::Stdio;
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    loop {
        if child.try_wait().unwrap().is_some() {
            return Some(child.wait_with_output().unwrap());
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[test]
fn a_malformed_signing_ring_names_the_section_and_never_prints_the_secret() {
    let tmp = a_fresh_directory_with_config(&the_shipped_config());
    let mut command = the_graph_command(tmp.path());
    command
        .env("HODEI_CONTENT__CAS_PATH", tmp.path().join("cas"))
        .env("HODEI_SIGNING__KEYS__0__ID", "k1")
        .env("HODEI_SIGNING__KEYS__0__SECRET_ENV", "THE_KEY")
        .env("HODEI_SIGNING__KEYS__0__SECRET_FILE", "/run/secrets/k1")
        .env("THE_KEY", "a-secret-that-must-not-be-printed-0123456789");
    let output = the_output_within(command, 60).expect("the boot is refused, not served");
    assert!(!output.status.success());
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("signing configuration"), "{text}");
    assert!(text.contains("exactly one"), "{text}");
    assert!(
        !text.contains("a-secret-that-must-not-be-printed"),
        "{text}"
    );
}

#[test]
fn a_short_hs256_jwt_secret_refuses_boot_and_never_prints_the_secret() {
    let tmp = a_fresh_directory_with_config(&the_shipped_config());
    let short_secret = "weak-hs256-secret-31-bytes-1234";
    assert_eq!(short_secret.len(), 31);
    let output = the_graph_command(tmp.path())
        .env("HODEI_CONTENT__CAS_PATH", tmp.path().join("cas"))
        .env("HODEI_SECURITY__AUTH_JWT_SECRET", short_secret)
        .env("HODEI_SECURITY__AUTH_ISSUER", "https://issuer.example")
        .env("HODEI_SECURITY__AUTH_AUDIENCE", "hodei-artifacts")
        .env(
            "HODEI_SECURITY__AUTHORIZATION_POLICY_PATH",
            "config/examples/policies.cedar",
        )
        .env(
            "HODEI_SECURITY__AUTHORIZATION_SCHEMA_PATH",
            "config/examples/schema.json",
        )
        .output()
        .unwrap();
    assert!(!output.status.success());
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("at least 32 bytes"), "{text}");
    assert!(text.contains("HODEI_SECURITY__AUTH_JWT_SECRET"), "{text}");
    assert!(!text.contains(short_secret), "secret leaked: {text}");
}

/// The TLS material of the graph profile, read by the boot.
///
/// The chart mounts the CA of the Alpha and declares its path in the
/// environment; the boot has to open that file and use it as the root of
/// trust of the handshake. These cases run the real binary, with the real
/// loader and the same environment names the chart renders, against a local
/// TLS peer: an OpenSSL server of this machine. There is no Dgraph and no
/// cluster anywhere in this section.
mod graph_tls_material {
    use std::net::{TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::{BIN, a_fresh_directory_with_config, the_shipped_config};

    /// NOT_RUN: visible reason, and a failure unless explicitly accepted.
    fn not_run(reason: &str) {
        eprintln!("NOT_RUN: startup_errors (graph TLS material): {reason}");
        assert!(
            std::env::var("HODEI_ALLOW_NOT_RUN").as_deref() == Ok("1"),
            "the graph TLS material cases are NOT_RUN ({reason}); set \
             HODEI_ALLOW_NOT_RUN=1 to accept"
        );
    }

    /// The text of a path, for the command line of OpenSSL.
    fn text_path(value: &Path) -> &str {
        value.to_str().expect("the temporary path is text")
    }

    fn openssl_is_installed() -> bool {
        Command::new("openssl")
            .arg("version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
    }

    /// Runs OpenSSL and fails the case when the tool refuses the arguments.
    fn openssl(arguments: &[&str]) {
        let output = Command::new("openssl")
            .args(arguments)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .expect("openssl runs");
        assert!(
            output.status.success(),
            "openssl: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// The TLS material of the peer: a CA, the certificate it signs and a
    /// second CA that signs nothing of ours.
    struct CaMaterial {
        /// The root of trust a client is expected to accept.
        ca_cert: PathBuf,
        /// The certificate the peer presents.
        server_cert: PathBuf,
        /// The key of that certificate.
        server_key: PathBuf,
        /// A root of trust that does NOT sign the certificate of the peer.
        other_ca_cert: PathBuf,
    }

    fn the_tls_material(root: &Path) -> CaMaterial {
        std::fs::create_dir_all(root).expect("the material directory");
        let ca_key = root.join("ca.key");
        let ca_cert = root.join("ca.crt");
        let server_key = root.join("server.key");
        let server_csr = root.join("server.csr");
        let server_cert = root.join("server.crt");
        let other_ca_key = root.join("other-ca.key");
        let other_ca_cert = root.join("other-ca.crt");
        let extension = root.join("server.ext");

        // The key never travels in a command line: it is written to a file
        // that only exists inside the temporary directory of the case.
        std::fs::write(
            &extension,
            "subjectAltName=DNS:localhost\nbasicConstraints=CA:FALSE\n",
        )
        .expect("the extension file");

        let path = text_path;

        openssl(&[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=hodei-test-ca",
            "-keyout",
            path(&ca_key),
            "-out",
            path(&ca_cert),
        ]);
        openssl(&[
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-subj",
            "/CN=localhost",
            "-keyout",
            path(&server_key),
            "-out",
            path(&server_csr),
        ]);
        openssl(&[
            "x509",
            "-req",
            "-in",
            path(&server_csr),
            "-CA",
            path(&ca_cert),
            "-CAkey",
            path(&ca_key),
            "-CAcreateserial",
            "-days",
            "1",
            "-extfile",
            path(&extension),
            "-out",
            path(&server_cert),
        ]);
        openssl(&[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=hodei-other-test-ca",
            "-keyout",
            path(&other_ca_key),
            "-out",
            path(&other_ca_cert),
        ]);

        CaMaterial {
            ca_cert,
            server_cert,
            server_key,
            other_ca_cert,
        }
    }

    /// The TLS peer: an OpenSSL server that presents the certificate of the
    /// CA. It answers the handshake and never a gRPC.
    struct TlsPeer {
        child: std::process::Child,
        port: u16,
        /// Where the peer writes what it saw of the handshake.
        log: PathBuf,
    }

    impl Drop for TlsPeer {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .expect("an ephemeral port")
            .local_addr()
            .expect("the address of the listener")
            .port()
    }

    fn the_tls_peer(material: &CaMaterial, log: &Path) -> TlsPeer {
        let port = free_port();
        let errors = std::fs::File::create(log).expect("the peer log");
        let output = errors.try_clone().expect("the peer log");
        let child = Command::new("openssl")
            .args(["s_server", "-accept", &port.to_string()])
            .arg("-cert")
            .arg(&material.server_cert)
            .arg("-key")
            .arg(&material.server_key)
            .arg("-cert_chain")
            .arg(&material.ca_cert)
            // The gRPC client negotiates HTTP/2: without this the two would
            // refuse each other before the certificate was ever looked at.
            .args(["-alpn", "h2", "-quiet"])
            .stdout(Stdio::null())
            .stderr(output)
            .spawn()
            .expect("the peer starts");
        // The peer is up when the port accepts a connection. The probe is a
        // plain TCP connection that the peer logs as a broken handshake, so
        // the assertions below look for what a real client said and never
        // for the absence of every line.
        let deadline = Instant::now() + Duration::from_secs(10);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < deadline, "the TLS peer never listened");
            std::thread::sleep(Duration::from_millis(50));
        }
        TlsPeer {
            child,
            port,
            log: log.to_path_buf(),
        }
    }

    /// The environment the chart renders for the API container, with the
    /// graph values the case needs. The names are the ones the chart writes.
    fn the_boot_with_the_graph_environment(
        directory: &Path,
        endpoint: &str,
        tls_enabled: bool,
        ca_cert_path: &str,
        server_name: &str,
    ) -> std::process::Output {
        let mut command = Command::new(BIN);
        command.current_dir(directory).env_clear();
        command
            .env("RUN_MODE", "dgraph")
            .env("HODEI_GRAPH__ENDPOINT", endpoint)
            .env(
                "HODEI_GRAPH__TLS__ENABLED",
                if tls_enabled { "true" } else { "false" },
            )
            .env("HODEI_GRAPH__TLS__CA_CERT_PATH", ca_cert_path)
            .env("HODEI_GRAPH__TLS__SERVER_NAME", server_name)
            .env("HODEI_GRAPH__CREDENTIALS__USERID", "groot")
            // Not a secret: the peer authenticates nobody, and the password
            // never reaches a log line.
            .env(
                "HODEI_GRAPH__CREDENTIALS__PASSWORD",
                "placeholder-not-a-secret",
            )
            .env("HODEI_CONTENT__BACKEND", "filesystem")
            .env("HODEI_CONTENT__CAS_PATH", directory.join("cas"))
            .env("HODEI_SERVER__PORT", "18080");
        command.output().expect("the binary runs")
    }

    /// Everything the process said, on both streams.
    fn the_text(output: &std::process::Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    /// The last line the process said: the diagnostic of the boot.
    fn the_diagnostic(text: &str) -> String {
        text.lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default()
            .to_owned()
    }

    #[test]
    fn the_boot_completes_the_tls_handshake_with_the_declared_ca() {
        // The declared CA signs the certificate of the peer: the boot must
        // complete the handshake and reach the ACL login, which is only
        // possible over an established channel.
        if !openssl_is_installed() {
            not_run("openssl is not installed");
            return;
        }
        let tmp = a_fresh_directory_with_config(&the_shipped_config());
        let material = the_tls_material(&tmp.path().join("tls"));
        let peer = the_tls_peer(&material, &tmp.path().join("peer.log"));
        let output = the_boot_with_the_graph_environment(
            tmp.path(),
            &format!("127.0.0.1:{}", peer.port),
            true,
            &material.ca_cert.to_string_lossy(),
            "localhost",
        );
        assert!(!output.status.success(), "the boot fails without an Alpha");
        let text = the_text(&output);
        assert!(
            text.contains("refused the login"),
            "the handshake with the declared CA must complete: {text}"
        );
        assert!(
            !text.contains("the TLS material"),
            "the declared CA must be accepted as a certificate: {text}"
        );
        eprintln!("the boot said: {}", the_diagnostic(&text));
        let peer_log = std::fs::read_to_string(&peer.log).unwrap_or_default();
        assert!(
            !peer_log.contains("unknown ca"),
            "the peer never rejected the certificate of the client: {peer_log}"
        );
    }

    #[test]
    fn the_boot_refuses_a_peer_certificate_the_declared_ca_does_not_sign() {
        // The same peer, the same endpoint and a different declared CA: the
        // handshake must fail on the trust decision, and the boot must never
        // reach the login.
        if !openssl_is_installed() {
            not_run("openssl is not installed");
            return;
        }
        let tmp = a_fresh_directory_with_config(&the_shipped_config());
        let material = the_tls_material(&tmp.path().join("tls"));
        let peer = the_tls_peer(&material, &tmp.path().join("peer.log"));
        let output = the_boot_with_the_graph_environment(
            tmp.path(),
            &format!("127.0.0.1:{}", peer.port),
            true,
            &material.other_ca_cert.to_string_lossy(),
            "localhost",
        );
        assert!(!output.status.success(), "the boot fails without an Alpha");
        let text = the_text(&output);
        assert!(
            !text.contains("refused the login"),
            "the handshake must not complete with a CA that signs nothing: {text}"
        );
        assert!(
            text.contains("cannot reach the Dgraph alpha"),
            "the failure must be the connection: {text}"
        );
        eprintln!("the boot said: {}", the_diagnostic(&text));
        let peer_log = std::fs::read_to_string(&peer.log).unwrap_or_default();
        assert!(
            peer_log.contains("unknown ca") || peer_log.contains("alert number 48"),
            "the peer must have seen the client rejecting the certificate: {peer_log}"
        );
    }

    #[test]
    fn the_boot_names_the_declared_ca_path_when_the_file_is_missing() {
        // The CA the configuration declares does not exist: the diagnostic
        // must name that path, because an operator can only fix what is
        // named.
        let tmp = a_fresh_directory_with_config(&the_shipped_config());
        let missing = tmp.path().join("tls/ca.crt");
        let output = the_boot_with_the_graph_environment(
            tmp.path(),
            "127.0.0.1:1",
            true,
            &missing.display().to_string(),
            "localhost",
        );
        assert!(!output.status.success());
        let text = the_text(&output);
        assert!(text.contains("the TLS material at"), "{text}");
        assert!(text.contains(&missing.display().to_string()), "{text}");
    }

    #[test]
    fn the_boot_refuses_a_ca_that_is_not_a_pem_document() {
        // The declared file exists but carries no certificate: the boot must
        // say so instead of failing later with an opaque handshake error.
        let tmp = a_fresh_directory_with_config(&the_shipped_config());
        let ca = tmp.path().join("ca.crt");
        std::fs::write(&ca, b"\x00\x01\x02not a certificate").expect("the broken CA");
        let output = the_boot_with_the_graph_environment(
            tmp.path(),
            "127.0.0.1:1",
            true,
            &ca.display().to_string(),
            "localhost",
        );
        assert!(!output.status.success());
        let text = the_text(&output);
        assert!(text.contains("not valid PEM"), "{text}");
        assert!(text.contains(&ca.display().to_string()), "{text}");
    }

    #[test]
    fn the_boot_does_not_read_the_ca_when_tls_is_disabled() {
        // The control: with TLS off the CA is not part of the deployment, so
        // its absence cannot stop the boot. The failure is the connection
        // and nothing else.
        let tmp = a_fresh_directory_with_config(&the_shipped_config());
        let output = the_boot_with_the_graph_environment(tmp.path(), "127.0.0.1:1", false, "", "");
        assert!(!output.status.success());
        let text = the_text(&output);
        assert!(
            !text.contains("the TLS material at"),
            "the CA must not be read when TLS is disabled: {text}"
        );
        assert!(text.contains("cannot reach the Dgraph alpha"), "{text}");
    }
}
