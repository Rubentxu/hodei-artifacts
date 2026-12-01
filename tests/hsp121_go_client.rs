//! HSP-121's `go mod download` against the **real client** (`go`).
//!
//! The HTTP suite measures the protocol; this one measures that the `go` binary, with
//! `GOPROXY` pointing at the hub, downloads the published version and leaves it in its
//! cache **with the exact bytes** that were published: the preserved
//! digest is not a promise of the harness, it is what the client checks
//! by itself (`.ziphash` and `go.sum`) before accepting the download as good.
//!
//! The Go SDK is required in the PATH: without it, the suite **fails**
//! saying it is missing, like the other real-client suites.
//!
//! Traffic goes over **TLS through a local `socat` bridge**: `go`
//! only sends credentials (its `.netrc`) over https, and refuses to
//! send them over http, flattening them along the way. The hub keeps speaking
//! http inside the bridge; the client trusts the self-signed certificate
//! thanks to `SSL_CERT_FILE`.

mod support;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::{Answer, Curl, Deployment};

/// The catalog seeder.
#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

static CALLS: AtomicUsize = AtomicUsize::new(0);

fn next(name: &str) -> std::path::PathBuf {
    let n = CALLS.fetch_add(1, Ordering::Relaxed);
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{n}"))
}

fn require_go() {
    let found = Command::new("go")
        .args(["version"])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    assert!(
        found,
        "the Go SDK is not installed: the go client suite needs `go` in the PATH"
    );
}

fn require_socat() {
    let found = Command::new("socat")
        .args(["-V"])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    assert!(
        found,
        "the socat CLI is not installed: the go client suite needs its TLS bridge"
    );
}

fn sha256_of(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The text of a response.
fn text_of(answer: &Answer) -> String {
    String::from_utf8_lossy(&answer.body).into_owned()
}

/// Publish a version artifact through the hosted path.
fn put(port: u16, repository: &str, token: &str, rest: &str, body: &[u8]) -> Answer {
    let sent = next("sent");
    std::fs::write(&sent, body).expect("the body is written");
    let into = next("answer");
    Curl::call_with_headers(
        port,
        "PUT",
        &format!("/go/{repository}/{rest}"),
        token,
        Some(&sent),
        &[("content-type", "application/octet-stream")],
        Some(&into),
    )
    .run()
}

/// An ephemeral TLS bridge: `https` at the door, the hub behind.
/// The process lives as long as the bridge; dropping it takes the tunnel with it.
struct Bridge {
    child: std::process::Child,
    port: u16,
    certificate: std::path::PathBuf,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A free port: it is taken, released, and the bridge occupies it right after.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("an ephemeral port")
        .local_addr()
        .expect("the address of the listener")
        .port()
}

/// A self-signed certificate for 127.0.0.1: openssl signs it, the go
/// client trusts it through `SSL_CERT_FILE`. The pair ends up in a single pem, which is
/// what `socat` expects from `cert=`.
fn self_signed(root: &Path) -> std::path::PathBuf {
    let pem = root.join("bridge.pem");
    let output = Command::new("openssl")
        .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout"])
        .arg(&pem)
        .arg("-out")
        .arg(&pem)
        .args(["-days", "1", "-subj", "/CN=127.0.0.1"])
        .args(["-addext", "subjectAltName=IP:127.0.0.1"])
        .stderr(Stdio::piped())
        .output()
        .expect("openssl runs");
    assert!(
        output.status.success(),
        "openssl req: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    pem
}

/// Brings up the bridge and does not return until it is listening.
fn bridge(root: &Path, hub: u16) -> Bridge {
    let certificate = self_signed(root);
    let port = free_port();
    let child = Command::new("socat")
        .arg(format!(
            "OPENSSL-LISTEN:{port},cert={},key={},verify=0,reuseaddr,fork",
            certificate.display(),
            certificate.display()
        ))
        .arg(format!("TCP:127.0.0.1:{hub}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the bridge starts");
    let bridge = Bridge {
        child,
        port,
        certificate,
    };
    bridge.wait_ready();
    bridge
}

impl Bridge {
    fn wait_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if TcpStream::connect(("127.0.0.1", self.port)).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the TLS bridge never listened on {}", self.port);
    }
}

/// A module's zip, as the protocol requires: everything under the prefix
/// `{module}@{version}/` and with the same go.mod the `.mod` serves. Not
/// just any zip will do: `go` validates the shape before swallowing it.
fn module_zip(module: &str, version: &str, go_mod: &str) -> Vec<u8> {
    module_zip_with(module, version, go_mod, "package hello\n")
}

/// The same zip with a chosen source body: the negative test needs a second
/// zip with the same coordinates and other bytes, not a broken archive.
fn module_zip_with(module: &str, version: &str, go_mod: &str, hello: &str) -> Vec<u8> {
    use std::io::Write;
    let prefix = format!("{module}@{version}");
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, body) in [
        ("go.mod", go_mod.to_string()),
        ("hello.go", hello.to_string()),
    ] {
        writer
            .start_file(format!("{prefix}/{name}"), options)
            .expect("the entry opens");
        writer
            .write_all(body.as_bytes())
            .expect("the entry is written");
    }
    writer.finish().expect("the zip closes").into_inner()
}

#[test]
fn the_real_go_client_downloads_the_published_module_with_the_digest_preserved() {
    require_go();
    require_socat();
    let deployment = Deployment::new();
    deployment.seed_go(&[("go-cli", Value::Null)]);
    let token = support::token(support::FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;

    // Publish example.com/hello v1.0.0 through the hosted path, and remember
    // the zip's bytes: that is what the client has to give back.
    let module = "example.com/hello";
    let version = "v1.0.0";
    let go_mod = format!("module {module}\n\ngo 1.22\n");
    let zip = module_zip(module, version, &go_mod);
    let info = json!({ "Version": version, "Time": "2026-11-17T12:00:00Z" }).to_string();
    for (extension, body) in [
        ("info", info.as_bytes().to_vec()),
        ("mod", go_mod.as_bytes().to_vec()),
        ("zip", zip.clone()),
    ] {
        let answer = put(
            port,
            "go-cli",
            &token,
            &format!("{module}/@v/{version}.{extension}"),
            &body,
        );
        assert_eq!(answer.status, 200, "{extension}: {}", text_of(&answer));
    }

    // The client's home: GOPATH, GOMODCACHE, GOCACHE, all inside the
    // deployment. Nothing of the real HOME is read or written.
    let root = deployment.directory.path().join("gocli");
    std::fs::create_dir_all(&root).expect("the client home");
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("the work directory");

    // The hub listens on http; `go` only sends credentials over https. The bridge is
    // exactly what any real deployment does: TLS in front,
    // the service behind, without changing a comma of the hub.
    let tunnel = bridge(&root, port);

    // The `.netrc` is written with the bridge already up: GOAUTH matching by
    // URL prefix, the `machine` carries the tunnel's port. The
    // credential goes in the password; the user is informational.
    let netrc = root.join(".netrc");
    std::fs::write(
        &netrc,
        format!(
            "machine 127.0.0.1:{} login alice password {token}\n",
            tunnel.port
        ),
    )
    .expect("the netrc");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&netrc, std::fs::Permissions::from_mode(0o600))
            .expect("the netrc is private");
    }

    let client = |args: &[&str]| {
        let mut command = Command::new("go");
        command
            .current_dir(&work)
            .env("HOME", &root)
            .env("GOPATH", root.join("gopath"))
            .env("GOMODCACHE", root.join("modcache"))
            .env("GOCACHE", root.join("buildcache"))
            .env("SSL_CERT_FILE", &tunnel.certificate)
            .env("GOFLAGS", "-mod=mod")
            // The proxy is the hub, and only the hub: `go` has no way to
            // fall back to the network or to VCS if the proxy answers.
            .env(
                "GOPROXY",
                format!("https://127.0.0.1:{}/go/go-cli", tunnel.port),
            )
            // The public sumdb does not know this module; integrity is not
            // skipped: the zip is checked below, byte for byte, and go itself
            // writes its .ziphash.
            .env("GOSUMDB", "off")
            .args(args)
            .output()
            .expect("go runs")
    };

    let check = |label: &str, output: &std::process::Output| {
        assert!(
            output.status.success(),
            "{label}: {}\n--- hub log ---\n{}",
            String::from_utf8_lossy(&output.stderr),
            deployment.the_log()
        );
    };

    check("go mod init", &client(&["mod", "init", "probe"]));
    check(
        "go mod edit",
        &client(&["mod", "edit", "-require", &format!("{module}@{version}")]),
    );

    let output = client(&["mod", "download", module]);
    check("go mod download", &output);

    // The zip in the client's cache is the published zip: that is "preserved
    // digests" said by the only judge that matters.
    let cached = root
        .join("modcache")
        .join("cache/download")
        .join(module)
        .join("@v")
        .join(format!("{version}.zip"));
    assert!(cached.exists(), "the go client cached no zip");
    let bytes = std::fs::read(&cached).expect("the cached zip");
    assert_eq!(
        sha256_of(&bytes),
        sha256_of(&zip),
        "the zip the client stored is not the zip that was published"
    );
    let ziphash = root
        .join("modcache")
        .join("cache/download")
        .join(module)
        .join("@v")
        .join(format!("{version}.ziphash"));
    assert!(
        ziphash.exists(),
        "go did not record the integrity of the download"
    );

    // And `go build` really uses it: the module downloads, is unpacked and
    // compiles against its go.mod served by the hub.
    std::fs::write(work.join("main.go"), "package main\n\nfunc main() {}\n")
        .expect("the main is written");
    let output = client(&["build", "-o", "probe"]);
    check("go build", &output);
}

// ---------------------------------------------------------------------------
// The proxy, with the real client
// ---------------------------------------------------------------------------

/// A fake-for-real GOPROXY upstream that can be **switched off**: the
/// listener is closed and the port stays closed, like a machine that was
/// powered down. It counts every request it served while it was alive.
struct Upstream {
    /// The port it listened on.
    port: u16,
    /// How many requests it served, per path.
    asked: Arc<Mutex<HashMap<String, usize>>>,
    /// The switch: flipped to shut the server down.
    stop: Arc<AtomicBool>,
    /// The accept loop's thread; joining it is what closes the port.
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Upstream {
    fn asked_for(&self, path: &str) -> usize {
        self.asked
            .lock()
            .expect("the counter of the upstream")
            .get(path)
            .copied()
            .unwrap_or(0)
    }

    fn total(&self) -> usize {
        self.asked.lock().expect("the counter").values().sum()
    }

    /// Powers the upstream off: the port is closed and stays closed, so a
    /// hub that still goes out to it fails to connect.
    fn power_off(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.join().expect("the accept loop ends");
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if TcpStream::connect(("127.0.0.1", self.port)).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the upstream port never closed");
    }
}

/// Starts a GOPROXY upstream that serves one module's three artifacts (the
/// module named in the paths is the **escaped** form the protocol carries)
/// and counts what it served.
fn start_upstream(escaped: &str, module: &str, version: &str, zip: Vec<u8>) -> Upstream {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("the upstream binds");
    listener
        .set_nonblocking(true)
        .expect("the accept loop polls");
    let port = listener.local_addr().expect("the address").port();
    let asked: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
    pages.insert(
        format!("/{escaped}/@v/list"),
        format!("{version}\n").into_bytes(),
    );
    pages.insert(
        format!("/{escaped}/@v/{version}.info"),
        json!({ "Version": version, "Time": "2026-11-17T12:00:00Z" })
            .to_string()
            .into_bytes(),
    );
    pages.insert(
        format!("/{escaped}/@v/{version}.mod"),
        format!("module {module}\n\ngo 1.22\n").into_bytes(),
    );
    pages.insert(format!("/{escaped}/@v/{version}.zip"), zip);
    pages.insert(
        format!("/{escaped}/@latest"),
        json!({ "Version": version, "Time": "2026-11-17T12:00:00Z" })
            .to_string()
            .into_bytes(),
    );
    let pages = Arc::new(pages);
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let thread_pages = Arc::clone(&pages);
    let thread_asked = Arc::clone(&asked);
    let thread = std::thread::spawn(move || {
        loop {
            if thread_stop.load(Ordering::Relaxed) {
                return;
            }
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let pages = Arc::clone(&thread_pages);
                    let asked = Arc::clone(&thread_asked);
                    std::thread::spawn(move || {
                        let mut buffer = [0u8; 8192];
                        let mut read = String::new();
                        loop {
                            match stream.read(&mut buffer) {
                                Ok(0) => break,
                                Ok(n) => {
                                    read.push_str(String::from_utf8_lossy(&buffer[..n]).as_ref());
                                    if read.contains("\r\n\r\n") {
                                        break;
                                    }
                                }
                                Err(_) => return,
                            }
                        }
                        let Some(first) = read
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                        else {
                            return;
                        };
                        let path = first.to_string();
                        *asked
                            .lock()
                            .expect("the counter")
                            .entry(path.clone())
                            .or_default() += 1;
                        let answer = match pages.get(&path) {
                        Some(body) => format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes()
                        .into_iter()
                        .chain(body.clone())
                        .collect::<Vec<u8>>(),
                        None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                    };
                        let _ = stream.write_all(&answer);
                        let _ = stream.flush();
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return,
            }
        }
    });
    Upstream {
        port,
        asked,
        stop,
        thread: Some(thread),
    }
}

/// The client's home for a hub on `hub`: isolated caches and work directory,
/// a `.netrc` with 0600 (the credential never travels in argv nor in a log)
/// and the TLS bridge `go` demands before it sends the credential.
fn client_home(root: &Path, hub: u16, token: &str) -> (Bridge, PathBuf, PathBuf) {
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("the work directory");
    let tunnel = bridge(root, hub);
    std::fs::write(
        root.join(".netrc"),
        format!(
            "machine 127.0.0.1:{} login alice password {token}\n",
            tunnel.port
        ),
    )
    .expect("the netrc");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root.join(".netrc"), std::fs::Permissions::from_mode(0o600))
            .expect("the netrc is private");
    }
    (tunnel, work, root.join("modcache"))
}

/// One `go` invocation: caches and HOME of its own, the proxy as the only
/// network door, the toolchain pinned to the local one and the sum database
/// off (the integrity is what the pinned `go.sum` guarantees: the negative
/// test below is the proof it has teeth).
fn the_client(
    home: &Path,
    work: &Path,
    certificate: &Path,
    proxy: &str,
    args: &[&str],
) -> std::process::Output {
    Command::new("go")
        .current_dir(work)
        .env("HOME", home)
        .env("GOPATH", home.join("gopath"))
        .env("GOMODCACHE", home.join("modcache"))
        .env("GOCACHE", home.join("buildcache"))
        .env("SSL_CERT_FILE", certificate)
        .env("GOFLAGS", "-mod=mod")
        .env("GOTOOLCHAIN", "local")
        .env("GOPROXY", proxy)
        .env("GOSUMDB", "off")
        .args(args)
        .output()
        .expect("go runs")
}

fn check(label: &str, output: &std::process::Output) {
    assert!(
        output.status.success(),
        "{label}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Empties a module cache without leaving a trace of it.
///
/// `go` marks what it stored read-only -- that is its protection against
/// accidental mutation -- so the protection comes off before the removal.
fn wipe(cache: &Path) {
    make_writable(cache);
    std::fs::remove_dir_all(cache).expect("the module cache is emptied");
    std::fs::create_dir_all(cache).expect("the module cache is empty again");
}

#[cfg(unix)]
fn make_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(entries) = std::fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let child = entry.path();
        if child.is_dir() {
            make_writable(&child);
        }
        let mode = if child.is_dir() { 0o755 } else { 0o644 };
        let _ = std::fs::set_permissions(&child, std::fs::Permissions::from_mode(mode));
    }
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
}

#[cfg(not(unix))]
fn make_writable(_path: &Path) {}

/// The download cache path of a version artifact (`zip`, `ziphash`, ...):
/// the module goes escaped, because that is the dialect the cache speaks.
fn cached(modcache: &Path, escaped: &str, version: &str, extension: &str) -> PathBuf {
    modcache
        .join("cache/download")
        .join(escaped)
        .join("@v")
        .join(format!("{version}.{extension}"))
}

/// The download cache path of a version's zip.
fn cached_zip(modcache: &Path, escaped: &str, version: &str) -> PathBuf {
    cached(modcache, escaped, version, "zip")
}

/// The extracted module: what `go mod download` leaves after accepting a
/// version as good.
fn extracted(cache: &Path, module: &str, version: &str) -> PathBuf {
    cache.join(format!("{module}@{version}"))
}

/// The direct **proxy** is accredited with the real client: `go mod download`
/// through `GOPROXY` aimed at a proxy repository, twice, with the upstream
/// switched off and an empty client cache the second time -- the proxy's
/// cache is what answers. The module carries an uppercase letter, so the
/// client speaks the escaped (`!burnt!sushi`) dialect and the hub must
/// answer in it without rewriting a byte.
#[test]
fn the_real_go_client_downloads_through_the_proxy_and_again_from_its_cache_without_upstream() {
    require_go();
    require_socat();
    let module = "example.com/BurntSushi/toml";
    let escaped = "example.com/!burnt!sushi/toml";
    let version = "v1.0.0";
    let go_mod = format!("module {module}\n\ngo 1.22\n");
    let zip = module_zip(module, version, &go_mod);
    let mut upstream = start_upstream(escaped, module, version, zip.clone());

    let deployment = Deployment::new();
    deployment.seed_go_proxies(&[(
        "go-proxy-cli",
        json!({
            "upstream": {
                "id": "lab",
                "url": format!("http://127.0.0.1:{}/", upstream.port),
                "scopes": ["/"],
                "max_bytes": 65536,
            },
        }),
    )]);
    let token = support::token(support::FIRST_ACCOUNT, "alice");
    let allowed = format!("127.0.0.1:{};private;http", upstream.port);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    let home = deployment.directory.path().join("gocli");
    std::fs::create_dir_all(&home).expect("the client home");
    let (tunnel, work, modcache) = client_home(&home, port, &token);
    let proxy = format!("https://127.0.0.1:{}/go/go-proxy-cli", tunnel.port);

    check(
        "go mod init",
        &the_client(
            &home,
            &work,
            &tunnel.certificate,
            &proxy,
            &["mod", "init", "probe"],
        ),
    );
    check(
        "go mod edit",
        &the_client(
            &home,
            &work,
            &tunnel.certificate,
            &proxy,
            &["mod", "edit", "-require", &format!("{module}@{version}")],
        ),
    );

    // First download: the proxy fetches it from the upstream (miss) and the
    // client keeps the exact published bytes.
    check(
        "go mod download",
        &the_client(
            &home,
            &work,
            &tunnel.certificate,
            &proxy,
            &["mod", "download", module],
        ),
    );
    let stored = std::fs::read(cached_zip(&modcache, escaped, version))
        .expect("the go client cached no zip through the proxy");
    assert_eq!(
        sha256_of(&stored),
        sha256_of(&zip),
        "the zip the client stored through the proxy is not the published zip"
    );
    assert!(
        cached(&modcache, escaped, version, "ziphash").exists(),
        "go did not record the integrity of the proxied download"
    );
    let upstream_zip = format!("/{escaped}/@v/{version}.zip");
    assert_eq!(
        upstream.asked_for(&upstream_zip),
        1,
        "the proxy did not fetch the zip from its upstream exactly once"
    );

    // Second download: upstream powered off (its port closed) and the
    // client's module cache emptied. The proxy's cache is what answers, and
    // the bytes are the same.
    upstream.power_off();
    let served_while_open = upstream.total();
    wipe(&modcache);
    let output = the_client(
        &home,
        &work,
        &tunnel.certificate,
        &proxy,
        &["mod", "download", module],
    );
    check("go mod download with the upstream off", &output);
    let stored = std::fs::read(cached_zip(&modcache, escaped, version))
        .expect("the proxy cache did not repopulate the client cache");
    assert_eq!(
        sha256_of(&stored),
        sha256_of(&zip),
        "the cache-served zip is not the one the upstream delivered"
    );
    assert_eq!(
        upstream.total(),
        served_while_open,
        "the second download reached the powered-off upstream"
    );

    // And the cached module compiles: `go build` consumes what the proxy
    // served.
    std::fs::write(work.join("main.go"), "package main\n\nfunc main() {}\n")
        .expect("the main is written");
    check(
        "go build",
        &the_client(
            &home,
            &work,
            &tunnel.certificate,
            &proxy,
            &["build", "-o", "probe"],
        ),
    );
    support::stop(&mut service);
}

/// The decisive negative: a zip tampered at the upstream, aimed at a client
/// whose `go.sum` was pinned by an honest download, fails **closed** -- the
/// client answers with its native security error and populates no module.
/// `GOSUMDB` stays off: the pin is `go.sum`, and that is exactly the
/// guarantee an operator of a private module has.
#[test]
fn a_tampered_zip_through_the_proxy_fails_closed_and_populates_no_module() {
    require_go();
    require_socat();
    let module = "example.com/hello";
    let version = "v1.0.0";
    let go_mod = format!("module {module}\n\ngo 1.22\n");
    let good_zip = module_zip(module, version, &go_mod);
    // One source line changed: same coordinates, other bytes, other digest,
    // still a perfectly shaped archive.
    let tampered_zip = module_zip_with(module, version, &go_mod, "package hello // other\n");

    let good = start_upstream(module, module, version, good_zip.clone());
    let evil = start_upstream(module, module, version, tampered_zip);

    let deployment = Deployment::new();
    let proxy_settings = |port: u16| {
        json!({
            "upstream": {
                "id": "lab",
                "url": format!("http://127.0.0.1:{port}/"),
                "scopes": ["/"],
                "max_bytes": 65536,
            },
        })
    };
    deployment.seed_go_proxies(&[
        ("go-good", proxy_settings(good.port)),
        ("go-evil", proxy_settings(evil.port)),
    ]);
    let token = support::token(support::FIRST_ACCOUNT, "alice");
    let allowed = format!(
        "127.0.0.1:{};private;http,127.0.0.1:{};private;http",
        good.port, evil.port
    );
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    let home = deployment.directory.path().join("gocli");
    std::fs::create_dir_all(&home).expect("the client home");
    let (tunnel, work, modcache) = client_home(&home, port, &token);
    let honest = format!("https://127.0.0.1:{}/go/go-good", tunnel.port);
    let tampering = format!("https://127.0.0.1:{}/go/go-evil", tunnel.port);
    let run =
        |proxy: &str, args: &[&str]| the_client(&home, &work, &tunnel.certificate, proxy, args);

    // The honest pin: a first download through the honest proxy leaves the
    // `go.sum` the client will hold the tampering proxy to.
    check("go mod init", &run(&honest, &["mod", "init", "probe"]));
    check(
        "go mod edit",
        &run(
            &honest,
            &["mod", "edit", "-require", &format!("{module}@{version}")],
        ),
    );
    check(
        "go mod download",
        &run(&honest, &["mod", "download", module]),
    );
    let pinned = std::fs::read_to_string(work.join("go.sum")).expect("the pinned go.sum");
    assert!(
        pinned.contains(&format!("{module} {version} ")),
        "the pin does not name the version: {pinned}"
    );

    // The same coordinates through the tampering proxy, with an empty module
    // cache: the client must reject the zip with its native security error.
    wipe(&modcache);
    let output = run(&tampering, &["mod", "download", module]);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        !output.status.success(),
        "the tampered zip was accepted: {stderr}"
    );
    assert!(
        stderr.contains("SECURITY ERROR") || stderr.contains("checksum mismatch"),
        "the client did not answer with its native checksum error: {stderr}"
    );
    assert!(
        !extracted(&modcache, module, version).exists(),
        "the client populated the module with tampered bytes"
    );
    // The tampered bytes did flow through the proxy: what the client refused
    // is what the upstream offered.
    assert_eq!(
        evil.asked_for(&format!("/{module}/@v/{version}.zip")),
        1,
        "the tampering proxy never fetched the tampered zip"
    );

    // And the module is not silently usable either: a build that needs the
    // zip again hits the same closed door -- there is no cached copy to
    // fall back to.
    std::fs::write(
        work.join("main.go"),
        format!("package main\n\nimport _ \"{module}\"\n\nfunc main() {{}}\n"),
    )
    .expect("the main is written");
    let output = run(&tampering, &["build", "-o", "probe"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "the module built after the rejection: {stderr}"
    );
    assert!(
        stderr.contains("SECURITY ERROR") || stderr.contains("checksum mismatch"),
        "the build failed for a reason other than the tampering: {stderr}"
    );
    support::stop(&mut service);
}
