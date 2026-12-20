//! Loopback end-to-end test for Phase Boot automatic discovery.
//!
//! Runs the real `plasmd serve` binary with its DHT node on 127.0.0.1, waits
//! for the dialable multiaddr it writes once the `ManifestRecord` is published,
//! then runs the real `phase-discover` binary against that peer and checks it
//! prints exactly the advertised manifest URL, and refuses URLs its transport
//! policy forbids. The provider's Contract A HTTP endpoints are checked on the
//! same process.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};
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

fn key_files(dir: &TempDir, name: &str) -> (String, String) {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let key = SigningKey::from_bytes(&rand::random());
    let seed = dir.path().join(name);
    let public = seed.with_extension("pub");
    std::fs::write(&seed, key.to_bytes()).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&seed, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(&public, key.verifying_key().to_bytes()).unwrap();
    (
        seed.to_str().unwrap().to_owned(),
        public.to_str().unwrap().to_owned(),
    )
}

fn fetch(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_phase-fetch"))
        .args(["--local-provider", "--timeout", "3"])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn signed_pointer_is_visible_on_cold_start_and_after_refresh() {
    let dir = TempDir::new().unwrap();
    let (seed, public) = key_files(&dir, "publisher");
    let (_, wrong) = key_files(&dir, "other");
    let (provider, bootstrap) =
        Provider::start_publishing(&["--dht-signing-key", &seed, "--dht-min-generation", "7"]);
    let probe = |key: &str, generation: &str, timeout: &str| {
        discover(
            Some(&bootstrap),
            &[
                "--local-provider",
                "--quiet",
                "--timeout",
                timeout,
                "--require-signed-dht",
                "--publisher-key",
                key,
                "--min-generation",
                generation,
            ],
        )
    };
    let expected = provider.url(&format!("/{CHANNEL}/{ARCH}/manifest.json\n"));
    let first = probe(&public, "7", "5");
    assert!(first.status.success(), "{}", stderr(&first));
    assert_eq!(stdout(&first), expected);
    for rejected in [probe(&wrong, "7", "3"), probe(&public, "8", "3")] {
        assert_eq!(rejected.status.code(), Some(1));
        assert!(rejected.stdout.is_empty());
    }
    // The two rejection deadlines span the first scheduled refresh.
    let refreshed = probe(&public, "7", "5");
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));
    assert_eq!(stdout(&refreshed), expected);
    let events = provider.stderr();
    assert!(events.matches("verified in local store").count() >= 2);
    assert!(!events.contains(peer_of(&bootstrap)));
}

#[test]
fn unsigned_pointer_is_rejected_and_fallback_is_internet_only() {
    let dir = TempDir::new().unwrap();
    let (_, public) = key_files(&dir, "publisher");
    let (_provider, bootstrap) = Provider::start_publishing(&[]);
    let rejected = discover(
        Some(&bootstrap),
        &[
            "--local-provider",
            "--quiet",
            "--timeout",
            "2",
            "--require-signed-dht",
            "--publisher-key",
            &public,
        ],
    );
    assert_eq!(rejected.status.code(), Some(1));
    assert!(rejected.stdout.is_empty());
    let fallback = "https://boot.example.org/release.json";
    let start = Instant::now();
    let result = discover(
        Some(&bootstrap),
        &[
            "--quiet",
            "--timeout",
            "1",
            "--https-fallback",
            fallback,
            "--https-fallback",
            "https://mirror.example.org/release.json",
        ],
    );
    assert!(result.status.success(), "{}", stderr(&result));
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert_eq!(stdout(&result), format!("{fallback}\n"));
    let local = discover(
        Some(&bootstrap),
        &["--local-provider", "--https-fallback", fallback],
    );
    assert_eq!(local.status.code(), Some(2));
    assert!(local.stdout.is_empty());
}

#[test]
fn two_time_providers_require_distinct_hosts_and_trusted_responses() {
    let dir = TempDir::new().unwrap();
    let (seed_a, public_a) = key_files(&dir, "clock-a");
    let (seed_b, public_b) = key_files(&dir, "clock-b");
    let mut a = Provider::start(false, &["--no-dht", "--time-signing-key", &seed_a]);
    a.wait_for_http();
    let mut b = Provider::start(false, &["--no-dht", "--time-signing-key", &seed_b]);
    b.wait_for_http();
    let first = a.url("/v1/time");
    let second = format!("http://localhost:{}/v1/time", b.port);
    let sync = |url: &str, key: &str| {
        fetch(&[
            "--sync-time",
            &first,
            "--time-key",
            &public_a,
            "--sync-time",
            url,
            "--time-key",
            key,
        ])
    };
    let before = chrono::Utc::now().timestamp();
    let result = sync(&second, &public_b);
    assert!(result.status.success(), "{}", stderr(&result));
    let epoch: i64 = stdout(&result).trim().parse().unwrap();
    assert!((before..=chrono::Utc::now().timestamp()).contains(&epoch));
    for failed in [
        sync(&b.url("/v1/time"), &public_b),
        sync(&second, &public_a),
    ] {
        assert!(!failed.status.success());
        assert!(failed.stdout.is_empty());
    }
}

fn delegated_manifest(dir: &TempDir, mut manifest: serde_json::Value) -> Vec<u8> {
    let root = SigningKey::from_bytes(&rand::random());
    let release = SigningKey::from_bytes(&rand::random());
    let id = |key: &SigningKey| {
        format!(
            "sha256:{:x}",
            Sha256::digest(key.verifying_key().as_bytes())
        )
    };
    let now = chrono::Utc::now();
    let expires = (now + chrono::Duration::hours(1)).to_rfc3339();
    let root_id = id(&root);
    let created_at = now.to_rfc3339();
    let mut delegation = serde_json::json!({
        "type":"phase-delegation-v1",
        "delegate_key":hex::encode(release.verifying_key().as_bytes()),
        "delegate_keyid":id(&release),
        "root_keyid":root_id,
        "created_at":created_at,
        "not_before":now.timestamp(),
        "expires_at":expires,
        "channels":[CHANNEL],
        "arches":[ARCH],
        "usages":["boot-manifest", "usb-image"]
    });
    delegation.sort_all_objects();
    let message = format!("phase-delegation-v1\n{delegation}");
    let sig = BASE64.encode(root.sign(message.as_bytes()).to_bytes());
    delegation["signatures"] = serde_json::json!([{"keyid": root_id, "sig": sig}]);
    std::fs::write(dir.path().join("root.pub"), root.verifying_key().as_bytes()).unwrap();
    std::fs::write(dir.path().join("delegation.json"), delegation.to_string()).unwrap();
    manifest["expires_at"] = expires.into();
    let data = serde_json::to_vec(&manifest).unwrap();
    let signature = release.sign(&Sha256::digest(&data));
    manifest["signed"] = serde_json::json!({"data":BASE64.encode(data)});
    manifest["signatures"] =
        serde_json::json!([{"keyid":id(&release), "sig":BASE64.encode(signature.to_bytes())}]);
    serde_json::to_vec(&manifest).unwrap()
}

#[test]
fn manifest_and_artifact_mirrors_fail_over_without_leaving_invalid_bytes() {
    let mut provider = Provider::start(false, &["--no-dht"]);
    provider.wait_for_http();
    let dir = TempDir::new().unwrap();
    let output = dir.path().to_str().unwrap();
    let path = provider
        .dir
        .path()
        .join("artifacts")
        .join(CHANNEL)
        .join(ARCH);
    let url = |file: &str| provider.url(&format!("/{CHANNEL}/{ARCH}/{file}"));
    let kernel = b"test kernel bytes";
    let hash = hex::encode(Sha256::digest(kernel));
    let artifact = serde_json::json!({
        "hash":format!("sha256:{hash}"), "size":kernel.len(),
        "urls":[url("short"), url("corrupt"), url("kernel")]
    });
    let manifest = delegated_manifest(
        &dir,
        serde_json::json!({
            "version":"1", "manifest_version":7, "channel":CHANNEL, "arch":ARCH,
            "artifacts":{"kernel":artifact, "initramfs":artifact}
        }),
    );
    std::fs::write(path.join("short"), b"bad").unwrap();
    std::fs::write(path.join("corrupt"), vec![b'x'; kernel.len()]).unwrap();
    std::fs::write(path.join("error.json"), br#"{"error":"unavailable"}"#).unwrap();
    std::fs::write(path.join("boot.json"), &manifest).unwrap();
    let response = fetch(&[
        "--manifest-url",
        &url("missing.json"),
        "--manifest-url",
        &url("short"),
        "--manifest-url",
        &url("error.json"),
        "--manifest-url",
        &url("boot.json"),
        "--output",
        output,
    ]);
    assert!(response.status.success(), "{}", stderr(&response));
    let downloaded = dir.path().join("manifest.json");
    assert_eq!(std::fs::read(&downloaded).unwrap(), manifest);
    let verify = |floor: &str| {
        Command::new(env!("CARGO_BIN_EXE_phase-verify"))
            .current_dir(dir.path())
            .args([
                "--quiet",
                "--manifest",
                "manifest.json",
                "--key",
                "root.pub",
                "--delegation",
                "delegation.json",
                "--require-expiry",
                "--min-generation",
                floor,
                "--check-version",
                "cache/version",
                "--update-version",
            ])
            .output()
            .unwrap()
    };
    assert!(!verify("8").status.success());
    assert!(!dir.path().join("cache/version").exists());
    assert!(verify("7").status.success());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("cache/version")).unwrap(),
        "7"
    );
    let response = fetch(&[
        "--manifest",
        downloaded.to_str().unwrap(),
        "--artifact",
        "kernel",
        "--retry",
        "1",
        "--output",
        output,
    ]);
    assert!(response.status.success(), "{}", stderr(&response));
    assert_eq!(std::fs::read(dir.path().join("kernel")).unwrap(), kernel);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("kernel.sha256")).unwrap(),
        hash
    );
    assert!(!dir.path().join("kernel.tmp").exists());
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
    assert!(!stderr(&json).contains(peer_of(&bootstrap)));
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
    assert_eq!(
        reqwest::blocking::get(provider.url("/v1/time"))
            .unwrap()
            .status(),
        404
    );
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
fn serve_with_no_mdns_still_publishes_dht_without_libp2p_mdns() {
    let (provider, bootstrap) = Provider::start_publishing(&["--no-mdns"]);
    let expected = provider.url(&format!("/{CHANNEL}/{ARCH}/manifest.json"));

    let found = discover(
        Some(&bootstrap),
        &["--local-provider", "--quiet", "--timeout", "20"],
    );
    assert!(found.status.success(), "stderr: {}", stderr(&found));
    assert_eq!(stdout(&found), format!("{expected}\n"));

    let banner = provider.banner();
    assert!(banner.contains("║ DHT:      publishing"), "{banner}");
    assert!(banner.contains("║ mDNS:     disabled"), "{banner}");
    assert!(
        !banner.contains("libp2p LAN peer discovery"),
        "expected --no-mdns to suppress libp2p mDNS: {banner}"
    );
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
