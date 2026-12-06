use anyhow::Result;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::{Duration, Instant};
use thiserror::Error;
use tracing::{debug, info, warn};
use wasmtime_wasi::p2::pipe::{MemoryInputPipe, MemoryOutputPipe};

/// Bounded number of compiled Wasmtime modules retained in memory to avoid
/// repeating Cranelift JIT compilation on hot WASM workloads while keeping
/// cache memory bounded.
const MAX_CACHED_WASM_MODULES: usize = 64;
/// Limits are independent of the guest's advertised requirements.
pub const MAX_WASM_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_INPUT_BYTES: usize = 1024 * 1024;
pub const MAX_OUTPUT_BYTES: usize = 128 * 1024; // per stream
const MAX_ARGS: usize = 128;
const MAX_ARGS_BYTES: usize = 64 * 1024;
const MAX_TABLE_ELEMENTS: usize = 65_536;
// Fuel is an instruction budget, not a measurement of elapsed time. Allow
// useful finite numerical workloads while independently bounding execution
// time and limiting total fuel even when an operator permits longer waits.
const FUEL_PER_SECOND: u64 = 1_000_000_000;
const MAX_FUEL: u64 = FUEL_PER_SECOND * 300;
const FUEL_YIELD_INTERVAL: u64 = 1_000_000;
const PROGRAM_NAME: &str = "module.wasm";
const INTERRUPT_POLL: Duration = Duration::from_millis(10);

#[derive(Error, Debug)]
pub enum WasmError {
    #[error("Failed to create WASM runtime: {0}")]
    RuntimeCreationError(String),

    #[error("Failed to load WASM module: {0}")]
    ModuleLoadError(String),

    #[error("Failed to execute WASM: {0}")]
    ExecutionError(String),

    #[error("Execution timeout after {0}s")]
    TimeoutError(u64),

    #[error("WASM execution cancelled")]
    Cancelled,

    #[error("WASM {0} limit exceeded")]
    LimitExceeded(&'static str),

    #[error("WASM output limit exceeded")]
    OutputLimit,

    #[error("WASM {0} is not valid UTF-8")]
    InvalidUtf8(&'static str),

    #[error("Memory limit exceeded: {requested} bytes (limit: {limit} bytes)")]
    MemoryLimitExceeded { requested: u64, limit: u64 },
}

/// Result of WASM execution
#[derive(Debug, Clone)]
pub struct ExecutionResult {
    /// Exit code (0 = success)
    pub exit_code: u32,

    /// Standard output captured from WASM
    pub stdout: String,

    /// Standard error captured from WASM
    pub stderr: String,

    /// Wall clock time (milliseconds)
    pub wall_time_ms: u64,

    /// Module hash (SHA-256)
    pub module_hash: String,
}

struct WasmStoreState {
    wasi: wasmtime_wasi::preview1::WasiP1Ctx,
    limits: wasmtime::StoreLimits,
}

struct CompiledModuleCache {
    entries: HashMap<[u8; 32], wasmtime::Module>,
    order: VecDeque<[u8; 32]>,
}

impl CompiledModuleCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&self, digest: &[u8; 32]) -> Option<wasmtime::Module> {
        self.entries.get(digest).cloned()
    }

    fn insert(&mut self, digest: [u8; 32], module: wasmtime::Module) {
        if self.entries.contains_key(&digest) {
            return;
        }
        while self.entries.len() >= MAX_CACHED_WASM_MODULES {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(digest);
        self.entries.insert(digest, module);
    }
}

struct SharedWasmEngine {
    engine: wasmtime::Engine,
    linker: wasmtime::Linker<WasmStoreState>,
    modules: Mutex<CompiledModuleCache>,
}

impl SharedWasmEngine {
    fn global() -> Result<&'static Self, WasmError> {
        static ENGINE: OnceLock<std::result::Result<SharedWasmEngine, String>> = OnceLock::new();
        let init = ENGINE.get_or_init(|| {
            let mut config = wasmtime::Config::new();
            config.consume_fuel(true);
            // Async WASI avoids blocking the executor in guest clock sleeps;
            // fuel yields and epoch yields give the deadline/cancel select
            // an opportunity to poll even when a guest is CPU-bound.
            config.async_support(true);
            config.epoch_interruption(true);
            config.wasm_threads(false);
            config.wasm_multi_memory(false);
            config.wasm_memory64(false);
            config.wasm_gc(false);
            config.wasm_stack_switching(false);
            config.parallel_compilation(false);
            config.max_wasm_stack(512 * 1024);
            let engine = wasmtime::Engine::new(&config).map_err(|e| e.to_string())?;
            let mut linker = wasmtime::Linker::new(&engine);
            wasmtime_wasi::preview1::add_to_linker_async(
                &mut linker,
                |state: &mut WasmStoreState| &mut state.wasi,
            )
            .map_err(|e| e.to_string())?;
            Ok(SharedWasmEngine {
                engine,
                linker,
                modules: Mutex::new(CompiledModuleCache::new()),
            })
        });
        init.as_ref()
            .map_err(|msg| WasmError::RuntimeCreationError(msg.clone()))
    }

    fn get_or_compile(
        &self,
        digest: [u8; 32],
        wasm_bytes: &[u8],
    ) -> Result<wasmtime::Module, WasmError> {
        if let Ok(cache) = self.modules.lock() {
            if let Some(module) = cache.get(&digest) {
                return Ok(module);
            }
        }
        let module = wasmtime::Module::from_binary(&self.engine, wasm_bytes)
            .map_err(|e| WasmError::ModuleLoadError(e.to_string()))?;
        if let Ok(mut cache) = self.modules.lock() {
            cache.insert(digest, module.clone());
        }
        Ok(module)
    }
}

/// Trait for WASM runtime implementations
#[allow(
    clippy::double_must_use,
    reason = "async_trait generates must_use on methods returning an already-must-use boxed Future"
)]
#[async_trait::async_trait]
pub trait WasmRuntime {
    /// Execute a WASM module with arguments
    async fn execute(&self, wasm_bytes: &[u8], args: &[&str]) -> Result<ExecutionResult>;

    /// Execute with explicit timeout
    async fn execute_with_timeout(
        &self,
        wasm_bytes: &[u8],
        args: &[&str],
        timeout: Duration,
    ) -> Result<ExecutionResult>;
}

/// Wasmtime-based WASM runtime implementation (with full WASI support).
///
/// Reuses a process-wide compiled [`wasmtime::Engine`], WASI [`wasmtime::Linker`],
/// and bounded SHA-256 compiled-module cache across executions while isolating
/// every run in its own `Store` with per-job fuel and memory limits.
#[derive(Clone)]
pub struct Wasm3Runtime {
    max_memory_bytes: u64,
    max_fuel: u64,
    _stack_size_bytes: u64,
}

impl Wasm3Runtime {
    /// Create a new runtime with default limits
    pub fn new() -> Self {
        Self {
            max_memory_bytes: 128 * 1024 * 1024, // 128 MB
            max_fuel: MAX_FUEL,
            _stack_size_bytes: 64 * 1024, // 64 KB
        }
    }

    /// Set maximum memory limit
    pub fn with_memory_limit(mut self, bytes: u64) -> Self {
        self.max_memory_bytes = bytes;
        self
    }

    /// Set a lower per-job instruction ceiling. The runtime's absolute
    /// cap and time-scaled allowance still apply, so this cannot grant
    /// additional execution time or fuel beyond the runtime's defaults.
    pub fn with_fuel_limit(mut self, fuel: u64) -> Self {
        self.max_fuel = fuel.clamp(1, MAX_FUEL);
        self
    }

    /// Legacy configuration hint. The process-wide engine enforces a
    /// fixed stack ceiling (512 KiB) regardless of this hint.
    pub fn with_stack_size(mut self, bytes: u64) -> Self {
        self._stack_size_bytes = bytes;
        self
    }

    fn compute_module_digest(wasm_bytes: &[u8]) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(wasm_bytes);
        hasher.finalize().into()
    }

    /// Compute SHA-256 hash of WASM module
    #[cfg(test)]
    fn compute_module_hash(wasm_bytes: &[u8]) -> String {
        format!(
            "sha256:{}",
            hex::encode(Self::compute_module_digest(wasm_bytes))
        )
    }
}

impl Default for Wasm3Runtime {
    fn default() -> Self {
        Self::new()
    }
}

/// Notify the caller's cancellation token if it drops the execution future.
/// Compilation runs in a blocking pool and cannot itself be interrupted by
/// Wasmtime's guest execution mechanisms; an interrupted compilation is
/// never allowed to proceed to instantiate/run the guest.
struct CancelOnDrop(Option<Arc<AtomicBool>>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(token) = &self.0 {
            token.store(true, Ordering::Release);
        }
    }
}

fn check_interrupt(
    cancelled: &AtomicBool,
    deadline: Instant,
    timeout: Duration,
) -> Result<(), WasmError> {
    if cancelled.load(Ordering::Acquire) {
        return Err(WasmError::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(WasmError::TimeoutError(timeout.as_secs()));
    }
    Ok(())
}

// Inherent methods for Wasm3Runtime
impl Wasm3Runtime {
    /// Execute a binary WASI preview1 module with isolated I/O and resource
    /// limits. The deadline includes compilation/instantiation time, but
    /// compilation is a bounded-input blocking operation, not a guest:
    /// cancellation/deadline is checked on its return. Callers must retain
    /// their concurrency permit until this method returns.
    pub async fn execute_bounded(
        &self,
        wasm_bytes: &[u8],
        args: &[&str],
        input: &[u8],
        timeout: Duration,
        cancelled: Arc<AtomicBool>,
    ) -> Result<ExecutionResult> {
        let mut cancel_on_drop = CancelOnDrop(Some(cancelled.clone()));
        let result = self
            .execute_bounded_inner(wasm_bytes, args, input, timeout, &cancelled)
            .await;
        cancel_on_drop.0 = None;
        result
    }

    async fn execute_bounded_inner(
        &self,
        wasm_bytes: &[u8],
        args: &[&str],
        input: &[u8],
        timeout: Duration,
        cancelled: &AtomicBool,
    ) -> Result<ExecutionResult> {
        use wasmtime::*;

        let start = Instant::now();
        let deadline = start
            .checked_add(timeout)
            .ok_or(WasmError::LimitExceeded("deadline"))?;
        check_interrupt(cancelled, deadline, timeout)?;
        if wasm_bytes.len() > MAX_WASM_BYTES {
            return Err(WasmError::LimitExceeded("module size").into());
        }
        if input.len() > MAX_INPUT_BYTES {
            return Err(WasmError::LimitExceeded("stdin size").into());
        }
        if args.len() >= MAX_ARGS
            || args.iter().any(|arg| arg.contains('\0'))
            || args
                .iter()
                .try_fold(PROGRAM_NAME.len() + 1, |sum, arg| {
                    sum.checked_add(arg.len())?.checked_add(1)
                })
                .is_none_or(|len| len > MAX_ARGS_BYTES)
        {
            return Err(WasmError::LimitExceeded("arguments").into());
        }
        // WASI follows the conventional argv layout: argv[0] is the
        // program name, not a user argument. Never leak a host path.
        let argv: Vec<&str> = std::iter::once(PROGRAM_NAME)
            .chain(args.iter().copied())
            .collect();
        let max_memory = usize::try_from(self.max_memory_bytes)
            .map_err(|_| WasmError::LimitExceeded("memory"))?;
        info!("Executing WASM module ({} bytes)", wasm_bytes.len());

        let digest = Self::compute_module_digest(wasm_bytes);
        let module_hash = format!("sha256:{}", hex::encode(digest));
        debug!("Module hash: {}", module_hash);

        let shared = SharedWasmEngine::global()?;
        let module_bytes = wasm_bytes.to_vec();
        let compilation =
            tokio::task::spawn_blocking(move || shared.get_or_compile(digest, &module_bytes))
                .await?;
        check_interrupt(cancelled, deadline, timeout)?;
        let module = compilation?;
        // Reject invalid WASI commands before instantiation: a module's
        // implicit start section may otherwise execute before we discover
        // that the required entry point is absent or has the wrong type.
        if !matches!(
            module.get_export("_start"),
            Some(ExternType::Func(ty)) if ty.params().len() == 0 && ty.results().len() == 0
        ) {
            return Err(WasmError::ExecutionError("expected _start: () -> ()".into()).into());
        }

        // Resolve imports before execution, distinguishing an invalid or
        // unsupported module from a runtime trap in a valid guest.
        let instance_pre = shared.linker.instantiate_pre(&module).map_err(|_| {
            WasmError::ModuleLoadError("module has unsupported or incompatible imports".into())
        })?;
        check_interrupt(cancelled, deadline, timeout)?;

        // No inherited environment, network, filesystem descriptors or
        // terminal handles. A one-byte output sentinel lets us detect
        // capacity overflow even if the guest ignores a failed fd_write.
        let stdout = MemoryOutputPipe::new(MAX_OUTPUT_BYTES + 1);
        let stderr = MemoryOutputPipe::new(MAX_OUTPUT_BYTES + 1);
        let wasi = wasmtime_wasi::WasiCtxBuilder::new()
            .stdin(MemoryInputPipe::new(input.to_vec()))
            .stdout(stdout.clone())
            .stderr(stderr.clone())
            .args(&argv)
            .allow_tcp(false)
            .allow_udp(false)
            .allow_ip_name_lookup(false)
            .allow_blocking_current_thread(false)
            .build_p1();
        let limits = StoreLimitsBuilder::new()
            .memory_size(max_memory)
            .memories(1)
            .instances(1)
            .tables(1)
            .table_elements(MAX_TABLE_ELEMENTS)
            .trap_on_grow_failure(true)
            .build();

        let mut store = Store::new(&shared.engine, WasmStoreState { wasi, limits });
        store.limiter(|state| &mut state.limits);

        // Fuel limits total guest instructions; an independent monotonic
        // clock bounds execution time. Frequent asynchronous fuel yields
        // ensure a CPU-bound guest cannot monopolize the Tokio executor.
        // Epoch yields also allow other stores to interrupt long guest
        // execution without terminating unrelated jobs on the shared engine.
        let fuel_limit = timeout.as_millis().min(u128::from(u64::MAX)) as u64;
        let fuel_limit = fuel_limit
            .saturating_mul(FUEL_PER_SECOND / 1000)
            .clamp(1, self.max_fuel);
        store
            .set_fuel(fuel_limit)
            .map_err(|e| WasmError::RuntimeCreationError(e.to_string()))?;
        store
            .fuel_async_yield_interval(Some(FUEL_YIELD_INTERVAL))
            .map_err(|e| WasmError::RuntimeCreationError(e.to_string()))?;
        store.set_epoch_deadline(1);
        store.epoch_deadline_async_yield_and_update(1);

        // Both instantiation (which may run a start function) and _start
        // execute inside the interruptible future. Dropping it cancels
        // asynchronous WASI calls as well as suspended guest execution.
        let guest = async {
            let instance = instance_pre.instantiate_async(&mut store).await?;
            let func = instance.get_typed_func::<(), ()>(&mut store, "_start")?;
            func.call_async(&mut store, ()).await
        };
        let monitor = async {
            loop {
                if let Err(error) = check_interrupt(cancelled, deadline, timeout) {
                    return error;
                }
                shared.engine.increment_epoch();
                tokio::time::sleep(INTERRUPT_POLL).await;
            }
        };

        let result = tokio::select! {
            biased;
            interrupt = monitor => return Err(interrupt.into()),
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                return Err(WasmError::TimeoutError(timeout.as_secs()).into());
            }
            result = guest => result,
        };
        check_interrupt(cancelled, deadline, timeout)?;
        if let Err(error) = &result {
            if matches!(error.downcast_ref::<Trap>(), Some(Trap::OutOfFuel)) {
                return Err(WasmError::LimitExceeded("fuel").into());
            }
        }

        let stdout = stdout.contents();
        let stderr = stderr.contents();
        if stdout.len() > MAX_OUTPUT_BYTES || stderr.len() > MAX_OUTPUT_BYTES {
            return Err(WasmError::OutputLimit.into());
        }
        let stdout =
            String::from_utf8(stdout.to_vec()).map_err(|_| WasmError::InvalidUtf8("stdout"))?;
        let stderr =
            String::from_utf8(stderr.to_vec()).map_err(|_| WasmError::InvalidUtf8("stderr"))?;

        let exit_code = match result {
            Ok(()) => 0,
            Err(e) => match e.downcast_ref::<wasmtime_wasi::I32Exit>() {
                Some(exit) => exit.0 as u32,
                None => {
                    // Guest trap details can contain guest-supplied data.
                    warn!("WASM execution trapped");
                    1
                }
            },
        };
        let wall_time_ms = start.elapsed().as_millis() as u64;
        info!(
            "WASM execution complete: exit_code={}, time={}ms",
            exit_code, wall_time_ms
        );

        Ok(ExecutionResult {
            exit_code,
            stdout,
            stderr,
            wall_time_ms,
            module_hash,
        })
    }
}

#[async_trait::async_trait]
impl WasmRuntime for Wasm3Runtime {
    async fn execute(&self, wasm_bytes: &[u8], args: &[&str]) -> Result<ExecutionResult> {
        self.execute_with_timeout(wasm_bytes, args, Duration::from_secs(300))
            .await
    }

    async fn execute_with_timeout(
        &self,
        wasm_bytes: &[u8],
        args: &[&str],
        timeout: Duration,
    ) -> Result<ExecutionResult> {
        self.execute_bounded(
            wasm_bytes,
            args,
            &[],
            timeout,
            Arc::new(AtomicBool::new(false)),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_runtime_creation() {
        let runtime = Wasm3Runtime::new();
        assert_eq!(runtime.max_memory_bytes, 128 * 1024 * 1024);
    }

    #[test]
    fn test_runtime_with_limits() {
        let runtime = Wasm3Runtime::new()
            .with_memory_limit(256 * 1024 * 1024)
            .with_stack_size(128 * 1024);

        assert_eq!(runtime.max_memory_bytes, 256 * 1024 * 1024);
        assert_eq!(runtime._stack_size_bytes, 128 * 1024);
    }

    #[test]
    fn test_compute_module_hash() {
        let wasm_bytes = b"fake wasm module";
        let hash = Wasm3Runtime::compute_module_hash(wasm_bytes);
        assert!(hash.starts_with("sha256:"));
        assert_eq!(hash.len(), 71); // "sha256:" + 64 hex chars
    }

    #[test]
    fn test_shared_engine_caches_compiled_module() {
        // Minimal valid WASI-compatible module exporting empty `_start`.
        let minimal_wasm: &[u8] = &[
            0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // magic + version
            0x01, 0x04, 0x01, 0x60, 0x00, 0x00, // type section: () -> ()
            0x03, 0x02, 0x01, 0x00, // func section
            0x07, 0x0a, 0x01, 0x06, b'_', b's', b't', b'a', b'r', b't', 0x00,
            0x00, // export _start
            0x0a, 0x04, 0x01, 0x02, 0x00, 0x0b, // code: nop/end
        ];
        let digest = Wasm3Runtime::compute_module_digest(minimal_wasm);
        let shared = SharedWasmEngine::global().expect("shared engine");
        let _ = shared
            .get_or_compile(digest, minimal_wasm)
            .expect("first compile");
        let cached = shared
            .modules
            .lock()
            .expect("cache lock")
            .get(&digest)
            .is_some();
        assert!(cached, "compiled module should be cached by SHA-256 digest");
    }

    fn wasm(wat: &str) -> Vec<u8> {
        wat::parse_str(wat).expect("test WAT must compile")
    }

    fn token() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    async fn execute_test(wat: &str) -> Result<ExecutionResult> {
        Wasm3Runtime::new().execute(&wasm(wat), &[]).await
    }

    #[tokio::test]
    async fn captures_actual_io_and_does_not_inherit_environment() {
        let module = wasm(
            r#"(module
                (import "wasi_snapshot_preview1" "args_sizes_get"
                    (func $arg_sizes (param i32 i32) (result i32)))
                (import "wasi_snapshot_preview1" "args_get"
                    (func $args (param i32 i32) (result i32)))
                (import "wasi_snapshot_preview1" "environ_sizes_get"
                    (func $env_sizes (param i32 i32) (result i32)))
                (import "wasi_snapshot_preview1" "fd_prestat_get"
                    (func $prestat (param i32 i32) (result i32)))
                (import "wasi_snapshot_preview1" "fd_read"
                    (func $read (param i32 i32 i32 i32) (result i32)))
                (import "wasi_snapshot_preview1" "fd_write"
                    (func $write (param i32 i32 i32 i32) (result i32)))
                (memory (export "memory") 1)
                (func (export "_start")
                    (if (call $env_sizes (i32.const 0) (i32.const 4)) (then unreachable))
                    (if (i32.load (i32.const 0)) (then unreachable))
                    (if (i32.load (i32.const 4)) (then unreachable))
                    (if (i32.eqz (call $prestat (i32.const 3) (i32.const 0))) (then unreachable))
                    (if (call $arg_sizes (i32.const 0) (i32.const 4)) (then unreachable))
                    (if (i32.ne (i32.load (i32.const 0)) (i32.const 3)) (then unreachable))
                    (if (i32.ne (i32.load (i32.const 4)) (i32.const 23)) (then unreachable))
                    (if (call $args (i32.const 16) (i32.const 128)) (then unreachable))
                    (i32.store (i32.const 32) (i32.load (i32.const 16)))
                    (i32.store (i32.const 36) (i32.const 23))
                    (if (call $write (i32.const 2) (i32.const 32) (i32.const 1) (i32.const 40))
                        (then unreachable))
                    (i32.store (i32.const 48) (i32.const 256))
                    (i32.store (i32.const 52) (i32.const 8))
                    (if (call $read (i32.const 0) (i32.const 48) (i32.const 1) (i32.const 56))
                        (then unreachable))
                    (i32.store (i32.const 52) (i32.load (i32.const 56)))
                    (if (call $write (i32.const 1) (i32.const 48) (i32.const 1) (i32.const 60))
                        (then unreachable))))"#,
        );
        let result = Wasm3Runtime::new()
            .execute_bounded(
                &module,
                &["alpha", "beta"],
                b"hello",
                Duration::from_secs(5),
                token(),
            )
            .await
            .unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout, "hello");
        assert_eq!(result.stderr, "module.wasm\0alpha\0beta\0");
        assert_eq!(
            result.module_hash,
            Wasm3Runtime::compute_module_hash(&module)
        );
    }

    #[tokio::test]
    async fn missing_or_incorrect_entry_point_is_explicit_error() {
        for wat in [
            "(module)",
            r#"(module (func (export "_start") (param i32)))"#,
        ] {
            let err = execute_test(wat).await.unwrap_err();
            assert!(matches!(
                err.downcast_ref::<WasmError>(),
                Some(WasmError::ExecutionError(_))
            ));
        }
    }

    #[tokio::test]
    async fn preserves_wasi_proc_exit_status() {
        let result = execute_test(
            r#"(module
                (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
                (memory (export "memory") 1)
                (func (export "_start") (call $exit (i32.const 7))))"#,
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code, 7);
        assert_eq!(result.stdout, "");
    }

    // WASI preview1 subscription layout: tag at 8, clock id at 16,
    // nanosecond timeout at 24. The host wait must be interruptible, not
    // merely checked after the guest's requested sleep completes.
    fn clock_sleep(nanoseconds: u64) -> Vec<u8> {
        wasm(&format!(
            r#"(module
                (import "wasi_snapshot_preview1" "poll_oneoff"
                    (func $poll (param i32 i32 i32 i32) (result i32)))
                (memory (export "memory") 1)
                (func (export "_start")
                    (i32.store (i32.const 16) (i32.const 1))
                    (i64.store (i32.const 24) (i64.const {nanoseconds}))
                    (if (call $poll (i32.const 0) (i32.const 64) (i32.const 1) (i32.const 96))
                        (then unreachable))
                    (if (i32.ne (i32.load (i32.const 96)) (i32.const 1)) (then unreachable))))"#,
        ))
    }

    async fn precompile(module: &[u8]) {
        let module = module.to_vec();
        tokio::task::spawn_blocking(move || {
            SharedWasmEngine::global()
                .unwrap()
                .get_or_compile(Wasm3Runtime::compute_module_digest(&module), &module)
                .unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn deadline_interrupts_a_guest_wait() {
        let short_wait = clock_sleep(10_000_000);
        let runtime = Wasm3Runtime::new();
        let finished = runtime.execute(&short_wait, &[]).await.unwrap();
        assert_eq!(
            finished.exit_code, 0,
            "clock fixture must execute successfully"
        );

        let long_wait = clock_sleep(5_000_000_000);
        precompile(&long_wait).await;
        let started = Instant::now();
        let err = runtime
            .execute_bounded(&long_wait, &[], &[], Duration::from_millis(100), token())
            .await
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<WasmError>(),
            Some(WasmError::TimeoutError(_))
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn cancellation_interrupts_a_guest_wait_without_affecting_another_job() {
        let long_wait = clock_sleep(5_000_000_000);
        precompile(&long_wait).await;
        let short_wait = clock_sleep(100_000_000);
        precompile(&short_wait).await;
        let cancelled = token();
        let runtime = Wasm3Runtime::new();
        let started = Instant::now();
        let cancel = async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            cancelled.store(true, Ordering::Release);
        };
        let (aborted, finished, ()) = tokio::join!(
            runtime.execute_bounded(
                &long_wait,
                &[],
                &[],
                Duration::from_secs(10),
                cancelled.clone()
            ),
            runtime.execute_bounded(&short_wait, &[], &[], Duration::from_secs(5), token()),
            cancel,
        );
        let err = aborted.unwrap_err();
        assert!(matches!(
            err.downcast_ref::<WasmError>(),
            Some(WasmError::Cancelled)
        ));
        assert_eq!(finished.unwrap().exit_code, 0);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn dropping_execution_marks_cancellation() {
        let module = clock_sleep(5_000_000_000);
        precompile(&module).await;
        let runtime = Wasm3Runtime::new();
        let cancelled = token();
        let mut execution = Box::pin(runtime.execute_bounded(
            &module,
            &[],
            &[],
            Duration::from_secs(10),
            cancelled.clone(),
        ));
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(30)) => {}
            result = &mut execution => panic!("guest completed unexpectedly: {result:?}"),
        }
        drop(execution);
        assert!(cancelled.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn already_cancelled_job_never_compiles() {
        let cancelled = Arc::new(AtomicBool::new(true));
        let err = Wasm3Runtime::new()
            .execute_bounded(
                b"not a wasm module",
                &[],
                &[],
                Duration::from_secs(5),
                cancelled,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<WasmError>(),
            Some(WasmError::Cancelled)
        ));
    }

    #[tokio::test]
    async fn fuel_bounds_cpu_bound_guest_with_typed_limit_error() {
        // Explicitly low deterministic fuel instead of relying on machine
        // speed or a wall-clock race to exhaust the budget.
        let runtime = Wasm3Runtime::new().with_fuel_limit(1_000);
        let module = wasm(r#"(module (func (export "_start") (loop $forever (br $forever))))"#);
        precompile(&module).await;
        let err = runtime
            .execute_with_timeout(&module, &[], Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<WasmError>(),
            Some(WasmError::LimitExceeded("fuel"))
        ));
    }

    #[test]
    fn explicit_fuel_budget_cannot_raise_runtime_ceiling() {
        assert_eq!(
            Wasm3Runtime::new().with_fuel_limit(u64::MAX).max_fuel,
            MAX_FUEL
        );
        assert_eq!(Wasm3Runtime::new().max_fuel, 300_000_000_000);
        assert_eq!(Wasm3Runtime::new().with_fuel_limit(1_000).max_fuel, 1_000);
    }

    #[tokio::test]
    async fn finite_numerical_workload_fits_default_fuel_budget() {
        // One million successive additions with a checked wrapping checksum.
        // This exceeds the previous 1M fuel/sec allowance by design.
        let module = wasm(
            r#"(module
            (func (export "_start") (local $i i32) (local $sum i32)
                (loop $compute
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (local.set $sum (i32.add (local.get $sum) (local.get $i)))
                    (br_if $compute (i32.lt_u (local.get $i) (i32.const 1000000))))
                (if (i32.ne (local.get $sum) (i32.const 1784293664)) (then unreachable))))"#,
        );
        precompile(&module).await;
        let result = Wasm3Runtime::new()
            .execute_with_timeout(&module, &[], Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(result.exit_code, 0);
    }

    #[tokio::test]
    async fn cpu_bound_guest_stays_cancellable_with_large_fuel_budget() {
        let module = wasm(r#"(module (func (export "_start") (loop $forever (br $forever))))"#);
        precompile(&module).await;
        let runtime = Wasm3Runtime::new();
        let cancelled = token();
        let started = Instant::now();
        let cancel = async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            cancelled.store(true, Ordering::Release);
        };
        let (result, ()) = tokio::join!(
            runtime.execute_bounded(
                &module,
                &[],
                &[],
                Duration::from_secs(10),
                cancelled.clone()
            ),
            cancel,
        );
        assert!(matches!(
            result.unwrap_err().downcast_ref::<WasmError>(),
            Some(WasmError::Cancelled)
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn incompatible_import_is_a_link_error_not_guest_exit() {
        let result = execute_test(
            r#"(module
            (import "unsupported" "compute" (func $compute))
            (func (export "_start") (call $compute)))"#,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            result.downcast_ref::<WasmError>(),
            Some(WasmError::ModuleLoadError(_))
        ));
    }

    #[tokio::test]
    async fn rejects_output_over_limit_even_if_guest_ignores_write_result() {
        let result = execute_test(
            r#"(module
                (import "wasi_snapshot_preview1" "fd_write"
                    (func $write (param i32 i32 i32 i32) (result i32)))
                (memory (export "memory") 3)
                (func (export "_start")
                    (i32.store (i32.const 0) (i32.const 16))
                    (i32.store (i32.const 4) (i32.const 131073))
                    (drop (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))))"#,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            result.downcast_ref::<WasmError>(),
            Some(WasmError::OutputLimit)
        ));
    }

    #[tokio::test]
    async fn rejects_invalid_utf8_in_captured_output() {
        let result = execute_test(
            r#"(module
                (import "wasi_snapshot_preview1" "fd_write"
                    (func $write (param i32 i32 i32 i32) (result i32)))
                (memory (export "memory") 1)
                (data (i32.const 16) "\ff")
                (func (export "_start")
                    (i32.store (i32.const 0) (i32.const 16))
                    (i32.store (i32.const 4) (i32.const 1))
                    (drop (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))))"#,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            result.downcast_ref::<WasmError>(),
            Some(WasmError::InvalidUtf8("stdout"))
        ));
    }

    #[tokio::test]
    async fn memory_cap_applies_to_initial_memory_and_growth() {
        let runtime = Wasm3Runtime::new().with_memory_limit(65_536);
        for wat in [
            r#"(module (memory 2) (func (export "_start")))"#,
            r#"(module (memory 1) (func (export "_start") (drop (memory.grow (i32.const 1)))))"#,
        ] {
            let result = runtime.execute(&wasm(wat), &[]).await.unwrap();
            assert_ne!(result.exit_code, 0);
        }
    }

    #[tokio::test]
    async fn input_and_module_bounds_checked_before_compilation() {
        let runtime = Wasm3Runtime::new();
        let oversized = vec![0; MAX_WASM_BYTES + 1];
        let e = runtime
            .execute_bounded(&oversized, &[], &[], Duration::from_secs(5), token())
            .await
            .unwrap_err();
        assert!(matches!(
            e.downcast_ref::<WasmError>(),
            Some(WasmError::LimitExceeded("module size"))
        ));
        let oversized = vec![0; MAX_INPUT_BYTES + 1];
        let e = runtime
            .execute_bounded(&[], &[], &oversized, Duration::from_secs(5), token())
            .await
            .unwrap_err();
        assert!(matches!(
            e.downcast_ref::<WasmError>(),
            Some(WasmError::LimitExceeded("stdin size"))
        ));
    }
}
