//! Loopback end-to-end test for Phase Boot automatic discovery.
//!
//! Runs the real `plasmd serve` binary with its DHT node on 127.0.0.1, waits
//! for the dialable multiaddr it writes once the `ManifestRecord` is published,
//! then runs the real `phase-discover` binary against that peer and checks it
//! prints exactly the advertised manifest URL, and refuses URLs its transport
//! policy forbids. The provider's Contract A HTTP endpoints are checked on the
//! same process.

use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const CHANNEL: &str = "teststable";
const ARCH: &str = "x86_64";

struct Provider {
    child: Child,
    dir: TempDir,
    port: u16,
}

impl Drop for Provider {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Provider {
    /// Start `plasmd serve` on 127.0.0.1. With `publish`, the DHT node listens
    /// on loopback and writes its dialable address to [`Self::addr_file`].
    fn start(publish: bool, extra: &[&str]) -> Self {
        let dir = TempDir::new().expect("tempdir");
        let artifacts = dir.path().join("artifacts");
        let arch_dir = artifacts.join(CHANNEL).join(ARCH);
        std::fs::create_dir_all(&arch_dir).expect("artifact dir");
        std::fs::write(arch_dir.join("kernel"), b"test kernel bytes").expect("kernel");

        let port = free_port();
        let stdout = std::fs::File::create(dir.path().join("stdout")).expect("stdout file");
        let stderr = std::fs::File::create(dir.path().join("stderr")).expect("stderr file");
        let mut command = Command::new(env!("CARGO_BIN_EXE_plasmd"));
        command
            .args(["serve", "-a"])
            .arg(&artifacts)
            .args(["-c", CHANNEL, "-A", ARCH, "-b", "127.0.0.1", "-p"])
            .arg(port.to_string());
        if publish {
            command
                .args(["--dht-listen", "/ip4/127.0.0.1/tcp/0", "--dht-addr-file"])
                .arg(dir.path().join("dht-addr"));
        }
        let child = command
            .args(extra)
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .expect("spawn plasmd serve");
        Self { child, dir, port }
    }

    /// Start a publishing provider and return it with its bootstrap multiaddr.
    fn start_publishing(extra: &[&str]) -> (Self, String) {
        let mut provider = Self::start(true, extra);
        let bootstrap = provider.wait_for_addr_file();
        (provider, bootstrap)
    }

    fn addr_file(&self) -> PathBuf {
        self.dir.path().join("dht-addr")
    }

    fn wait_for_addr_file(&mut self) -> String {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(text) = std::fs::read_to_string(self.addr_file()) {
                if let Some(line) = text.lines().next() {
                    return line.to_string();
                }
            }
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                panic!("plasmd serve exited early with {status}: {}", self.stderr());
            }
            assert!(
                Instant::now() < deadline,
                "plasmd serve did not publish within 60s: {}",
                self.stderr()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("stderr")).unwrap_or_default()
    }

    fn banner(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("stdout")).expect("banner")
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn wait_for_http(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while reqwest::blocking::get(self.url("/health")).is_err() {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                panic!("plasmd serve exited early with {status}: {}", self.stderr());
            }
            assert!(Instant::now() < deadline, "HTTP server never came up");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn free_port() -> u16 {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("probe bind");
    probe.local_addr().expect("probe addr").port()
}

fn discover(bootstrap: Option<&str>, extra: &[&str]) -> Output {
    discover_channel(CHANNEL, bootstrap, extra)
}

fn discover_channel(channel: &str, bootstrap: Option<&str>, extra: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_phase-discover"));
    command
        .args(["--channel", channel, "--arch", ARCH])
        .args(extra)
        .env_remove("PHASE_BOOTSTRAP_PEERS")
        .stdin(Stdio::null());
    if let Some(bootstrap) = bootstrap {
        command.args(["--bootstrap", bootstrap]);
    }
    command.output().expect("run phase-discover")
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("utf-8 stdout")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn peer_of(multiaddr: &str) -> &str {
    multiaddr.rsplit("/p2p/").next().expect("p2p suffix")
}

#[test]
fn serve_publishes_default_url_and_local_discovery_prints_it_exactly() {
    let (mut provider, bootstrap) = Provider::start_publishing(&[]);
    let expected = provider.url(&format!("/{CHANNEL}/{ARCH}/manifest.json"));

    let found = discover(
        Some(&bootstrap),
        &["--local-provider", "--quiet", "--timeout", "20"],
    );
    assert!(found.status.success(), "stderr: {}", stderr(&found));
    assert_eq!(stdout(&found), format!("{expected}\n"));
    assert!(found.stderr.is_empty(), "quiet stderr: {}", stderr(&found));

    // PHASE_BOOTSTRAP_PEERS stands in for --bootstrap (PID 1 / QEMU use).
    let from_env = {
        let mut command = Command::new(env!("CARGO_BIN_EXE_phase-discover"));
        command
            .args(["--channel", CHANNEL, "--arch", ARCH])
            .args(["--local-provider", "--quiet", "--timeout", "20"])
            .env("PHASE_BOOTSTRAP_PEERS", format!(" {bootstrap} "))
            .stdin(Stdio::null());
        command.output().expect("run phase-discover")
    };
    assert!(from_env.status.success(), "stderr: {}", stderr(&from_env));
    assert_eq!(stdout(&from_env), format!("{expected}\n"));

    // Internet mode fails closed on the http:// record.
    let refused = discover(Some(&bootstrap), &["--quiet", "--timeout", "3"]);
    assert_eq!(
        refused.status.code(),
        Some(1),
        "stderr: {}",
        stderr(&refused)
    );
    assert!(refused.stdout.is_empty());
    assert!(stderr(&refused).contains("https"), "{}", stderr(&refused));

    // Another channel has no record.
    let missing = discover_channel(
        "other",
        Some(&bootstrap),
        &["--local-provider", "--quiet", "--timeout", "2"],
    );
    assert_eq!(
        missing.status.code(),
        Some(1),
        "stderr: {}",
        stderr(&missing)
    );
    assert!(missing.stdout.is_empty());

    // Contract A endpoints are untouched, and the advertised URL is served.
    provider.wait_for_http();
    for path in ["/", "/health", "/status", "/manifest.json"] {
        let response = reqwest::blocking::get(provider.url(path)).expect(path);
        assert_eq!(response.status(), 200, "{path}");
    }
    let manifest: serde_json::Value = reqwest::blocking::get(&expected)
        .expect("advertised manifest")
        .json()
        .expect("manifest JSON");
    assert_eq!(manifest["channel"], CHANNEL);
    assert_eq!(manifest["arch"], ARCH);
    assert!(manifest["artifacts"]["kernel"].is_object(), "{manifest}");

    // The startup output names the record and the peer that serves it.
    let banner = provider.banner();
    assert!(banner.contains("║ DHT:      publishing"), "{banner}");
    assert!(
        banner.contains(&format!(
            "DHT record: /phase/{CHANNEL}/{ARCH}/manifest -> {expected}"
        )),
        "{banner}"
    );
    assert!(
        banner.contains(&format!("DHT bootstrap: {bootstrap}")),
        "{banner}"
    );
    assert!(!banner.contains("║ mDNS:     enabled"), "{banner}");
}

#[test]
fn serve_advertises_explicit_https_manifest_for_internet_discovery() {
    let boot_json = format!("https://boot.example.test/{CHANNEL}/{ARCH}/boot.json");
    let (_provider, bootstrap) = Provider::start_publishing(&["--manifest-url", &boot_json]);

    let found = discover(Some(&bootstrap), &["--quiet", "--timeout", "20"]);
    assert!(found.status.success(), "stderr: {}", stderr(&found));
    assert_eq!(stdout(&found), format!("{boot_json}\n"));

    let json = discover(Some(&bootstrap), &["--format", "json", "--timeout", "20"]);
    assert!(json.status.success(), "stderr: {}", stderr(&json));
    let result: serde_json::Value = serde_json::from_str(&stdout(&json)).expect("JSON result");
    assert_eq!(result["manifest_url"], boot_json.as_str());
    assert_eq!(result["key"], format!("/phase/{CHANNEL}/{ARCH}/manifest"));
    assert_eq!(result["record_format"], "manifest_record");
    assert_eq!(result["source_peer"], peer_of(&bootstrap));
    assert_eq!(result["local_provider"], false);

    // Local mode refuses a public host, exactly like phase-fetch --local-provider.
    let refused = discover(
        Some(&bootstrap),
        &["--local-provider", "--quiet", "--timeout", "3"],
    );
    assert_eq!(
        refused.status.code(),
        Some(1),
        "stderr: {}",
        stderr(&refused)
    );
    assert!(refused.stdout.is_empty());
}

#[test]
fn serve_with_no_dht_keeps_contract_a_and_publishes_nothing() {
    let mut provider = Provider::start(false, &["--no-dht", "--no-mdns"]);
    provider.wait_for_http();
    let status: serde_json::Value = reqwest::blocking::get(provider.url("/status"))
        .expect("status")
        .json()
        .expect("status JSON");
    assert_eq!(status["channel"], CHANNEL);
    assert_eq!(status["arch"], ARCH);

    let banner = provider.banner();
    assert!(banner.contains("║ DHT:      disabled"), "{banner}");
    assert!(banner.contains("║ mDNS:     disabled"), "{banner}");
    assert!(!banner.contains("DHT record:"), "{banner}");
}

#[test]
fn serve_refuses_requested_dht_it_cannot_publish() {
    // Port 0 leaves no URL to advertise. Asking for an addr file anyway must
    // fail at startup, not leave a waiting script hanging.
    let dir = TempDir::new().expect("tempdir");
    let addr_file = dir.path().join("dht-addr");
    std::fs::write(&addr_file, "stale\n").expect("stale file");
    let output = Command::new(env!("CARGO_BIN_EXE_plasmd"))
        .args(["serve", "-a"])
        .arg(dir.path().join("artifacts"))
        .args(["-b", "127.0.0.1", "-p", "0", "--dht-addr-file"])
        .arg(&addr_file)
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .output()
        .expect("run plasmd serve");
    assert!(!output.status.success());
    let stderr = stderr(&output);
    assert!(stderr.contains("DHT publishing was requested"), "{stderr}");
    // Refused before touching anything: the old file is still there.
    assert_eq!(std::fs::read_to_string(&addr_file).unwrap(), "stale\n");
}

#[test]
fn serve_with_a_non_dht_channel_still_serves_http() {
    let dir = TempDir::new().expect("tempdir");
    let artifacts = dir.path().join("artifacts");
    std::fs::create_dir_all(artifacts.join("Beta").join(ARCH)).expect("artifact dir");
    let port = free_port();
    let stdout = std::fs::File::create(dir.path().join("stdout")).expect("stdout file");
    let child = Command::new(env!("CARGO_BIN_EXE_plasmd"))
        .args(["serve", "-a"])
        .arg(&artifacts)
        .args(["-c", "Beta", "-A", ARCH, "-b", "127.0.0.1", "-p"])
        .arg(port.to_string())
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn plasmd serve");
    let mut provider = Provider { child, dir, port };
    provider.wait_for_http();
    let status: serde_json::Value = reqwest::blocking::get(provider.url("/status"))
        .expect("status")
        .json()
        .expect("status JSON");
    assert_eq!(status["channel"], "Beta");
    let banner = provider.banner();
    assert!(
        banner.contains("║ DHT:      off (not publishable)"),
        "{banner}"
    );
    assert!(banner.contains("DHT: not published: channel"), "{banner}");
}

#[test]
fn discover_without_bootstrap_peers_is_a_usage_error() {
    let output = discover(None, &["--quiet", "--timeout", "1"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(stderr(&output).contains("PHASE_BOOTSTRAP_PEERS"));

    let bad = discover(Some("/ip4/127.0.0.1/tcp/1"), &["--quiet"]);
    assert_eq!(bad.status.code(), Some(2));
}
