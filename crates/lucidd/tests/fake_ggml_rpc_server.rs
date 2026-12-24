// SPDX-License-Identifier: AGPL-3.0-or-later

//! Stand-in `ggml-rpc-server` for the managed-server process tests.
//!
//! The Windows managed-server path spawns the pinned binary directly (no
//! `/bin/sh` launcher), so the test needs a real `.exe` to stand in for it.
//! Cargo builds this target; the test copies it beside a fake `llama-server`
//! and pins its SHA-256. It behaves like the pinned server's observable
//! surface: parses `-p <port>`, binds `127.0.0.1`, logs every accept to
//! stderr, exits 0 when the port is taken, and echoes bytes.
//!
//! Run with no `-p` (as `cargo test` does when running this target) it exits
//! 0 immediately. On non-Windows platforms the target is a no-op.

#[cfg(windows)]
use std::io::{Read, Write};

#[cfg(windows)]
const ACCEPT_LINE: &str = "Accepted client connection";

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(port) = parse_port(&args) else {
        // Not launched as the fixture (e.g. `cargo test` running this target).
        return;
    };
    if let Some(ms) = std::env::var("PHASE_FAKE_GGML_RPC_EXIT_AFTER_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(ms));
            std::process::exit(3);
        });
    }
    if let Ok(pid_file) = std::env::var("PHASE_FAKE_GGML_RPC_PID_FILE") {
        let _ = std::fs::write(pid_file, std::process::id().to_string());
    }
    if let Ok(env_file) = std::env::var("PHASE_FAKE_GGML_RPC_ENV_FILE") {
        let mut dump = String::new();
        for key in ["SystemRoot", "WINDIR", "PATH", "TEMP", "TMP"] {
            if let Ok(value) = std::env::var(key) {
                dump.push_str(&format!("{key}={value}\n"));
            }
        }
        // Every variable name this process got, so a test can see that
        // nothing else came through.
        let mut names: Vec<String> = std::env::vars_os()
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();
        names.sort();
        dump.push_str(&format!("ENV_NAMES={}\n", names.join(";")));
        let _ = std::fs::write(env_file, dump);
    }
    let silent = std::env::var_os("PHASE_FAKE_GGML_RPC_SILENT").is_some();
    let Ok(listener) = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)) else {
        eprintln!("Failed to create server socket");
        return;
    };
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        if !silent {
            eprintln!("{ACCEPT_LINE}");
        }
        std::thread::spawn(move || {
            let mut buffer = [0_u8; 64 * 1024];
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        if stream.write_all(&buffer[..read]).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }
}

#[cfg(windows)]
fn parse_port(args: &[String]) -> Option<u16> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "-p" {
            return args.next()?.parse().ok();
        }
    }
    None
}
