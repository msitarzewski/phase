//! Execute the existing WASM example (built from wasm-examples/hello) through the production runtime.
//! Demonstrates exact stdin/stdout capture without inherited host descriptors.
//! Run: cargo run -p plasm --example wasm_roundtrip_check

use plasm::wasm::runtime::Wasm3Runtime;
use std::sync::{atomic::AtomicBool, Arc};
use std::time::Duration;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let wasm_bytes = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/hello.wasm"
    ))?;
    let result = Wasm3Runtime::new()
        .execute_bounded(
            &wasm_bytes,
            &[],
            b"Hello, World",
            Duration::from_secs(300),
            Arc::new(AtomicBool::new(false)),
        )
        .await?;

    println!("module_hash = {}", result.module_hash);
    println!("stdout      = {:?}", result.stdout);
    assert_eq!(result.exit_code, 0);
    assert_eq!(
        result.stdout, "dlroW ,olleH",
        "WASM round-trip output mismatch"
    );
    assert_eq!(
        result.module_hash,
        "sha256:11bfd18c60e980ed9375a91d9e9de49b1a75cbac66781ae34ff148e2008b769c",
        "module hash changed"
    );
    println!("OK: hello.wasm round-trip byte-identical, module hash unchanged");
    Ok(())
}
