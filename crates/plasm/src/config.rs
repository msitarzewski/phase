use anyhow::{ensure, Context, Result};
use ed25519_dalek::VerifyingKey;
use phase_artifact_server::BlobId;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::network::circle::{sharing_platform_supported, CircleWasmPolicy};
use crate::worker::WorkerSecurityConfig;

/// Hard ceilings for operator-configured WASM admission. These are independent
/// of requested job limits and cannot be raised by configuration.
pub const MAX_WASM_AUTHORIZED_SUBMITTERS: usize = 128;
pub const MAX_WASM_APPROVED_MODULE_CIDS: usize = 128;
pub const MAX_CONCURRENT_WASM_JOBS: usize = 4;
pub const MAX_WASM_JOB_MEMORY_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_WASM_JOB_TIMEOUT_SECONDS: u64 = 300;
pub const MAX_WASM_JOB_CPU_CORES: u32 = 1;
const MAX_CONFIG_BYTES: usize = 1024 * 1024;

/// Inspect the final path component without following a symlink. A missing
/// file is distinct from an unsafe or inaccessible file, including a dangling
/// symlink, so config discovery never silently falls through on those errors.
fn config_metadata(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            validate_config_metadata(&metadata)?;
            Ok(Some(metadata))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("inspect configuration file"),
    }
}

fn validate_config_metadata(metadata: &Metadata) -> Result<()> {
    ensure!(
        metadata.file_type().is_file(),
        "configuration must be a regular file, not a symlink or special file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            metadata.mode() & 0o022 == 0,
            "configuration must not be group- or world-writable"
        );
        ensure!(
            metadata.nlink() == 1,
            "configuration must not have multiple hard links"
        );
    }
    Ok(())
}

/// Bounded, canonical, strictly valid and non-weak Ed25519 key allowlist.
/// There is no wildcard form; `label` names the field in error messages.
pub(crate) fn validate_submitter_keys(label: &str, keys: &[String]) -> Result<()> {
    ensure!(
        keys.len() <= MAX_WASM_AUTHORIZED_SUBMITTERS,
        "{label} exceeds maximum of {MAX_WASM_AUTHORIZED_SUBMITTERS} entries"
    );
    let mut seen = HashSet::new();
    for (index, value) in keys.iter().enumerate() {
        // BlobId uses the same canonical 32-byte lowercase hex encoding.
        ensure!(
            BlobId::from_hex(value).is_some(),
            "{label}[{index}] must be a lowercase 64-character hex Ed25519 key"
        );
        let mut bytes = [0u8; 32];
        hex::decode_to_slice(value, &mut bytes)?;
        let key = VerifyingKey::from_bytes(&bytes)
            .with_context(|| format!("invalid Ed25519 key at {label}[{index}]"))?;
        ensure!(!key.is_weak(), "weak Ed25519 key at {label}[{index}]");
        ensure!(
            seen.insert(value),
            "duplicate {label} entry at index {index}"
        );
    }
    Ok(())
}

fn validate_config_directory(directory: &Path) -> Result<()> {
    let metadata = fs::metadata(directory).context("inspect configuration directory")?;
    ensure!(
        metadata.is_dir(),
        "configuration parent must be a directory"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // A writable non-sticky directory permits another user to replace a
        // private file. Sticky temp directories still protect owned entries.
        ensure!(
            metadata.mode() & 0o022 == 0 || metadata.mode() & 0o1000 != 0,
            "configuration directory must not be group- or world-writable unless sticky"
        );
    }
    Ok(())
}

/// Like the phase-identity storage path, stage a private file next to the
/// destination, sync its contents, then atomically rename it. An error before
/// publication leaves the destination intact and removes our staging file.
/// The containing directory must be under the operator's control.
fn publish_config(path: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> Result<()> {
    let name = path
        .file_name()
        .context("configuration path has no file name")?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    config_metadata(path)?;
    let mut directory = fs::DirBuilder::new();
    directory.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        // Do not chmod any pre-existing operator directory.
        directory.mode(0o700);
    }
    directory
        .create(parent)
        .context("create configuration directory")?;
    let parent = parent
        .canonicalize()
        .context("resolve configuration directory")?;
    validate_config_directory(&parent)?;
    let destination = parent.join(name);
    config_metadata(&destination)?;
    let temporary = parent.join(format!(".plasm-config-{}.tmp", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .context("create private staged configuration")?;
    let staged = (|| -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // A restrictive umask may remove owner bits at creation. Set the
            // final mode on the open file; it was never more permissive than 0600.
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        write(&mut file).context("write staged configuration")?;
        file.sync_all().context("sync staged configuration")?;
        Ok(())
    })();
    drop(file); // Windows also requires a closed staging handle for publication.
    let result = staged.and_then(|()| {
        // Refuse a destination that became unsafe during staging.
        config_metadata(&destination)?;
        fs::rename(&temporary, &destination).context("atomically publish configuration")
    });
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Daemon configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Listen addresses for P2P networking (can specify multiple)
    /// Example: ["/ip4/0.0.0.0/tcp/8000", "/ip4/0.0.0.0/tcp/9000"]
    #[serde(default)]
    pub listen_addrs: Vec<String>,

    /// Peer addresses to connect to on startup
    /// Example: ["/ip4/192.168.1.25/tcp/8000"]
    #[serde(default)]
    pub peer_addrs: Vec<String>,

    /// Bootstrap peer addresses (DHT bootstrap nodes)
    #[serde(default)]
    pub bootstrap_peers: Vec<String>,

    /// Explicit operator opt-in to future remote WASM admission. Merely
    /// enabling this flag does not start a listener or register a worker.
    #[serde(default)]
    pub provide_wasm_enabled: bool,

    /// Exact lowercase-hex Ed25519 public keys authorized by the operator.
    #[serde(default)]
    pub authorized_submitters: Vec<String>,

    /// Exact lowercase SHA-256 blob CIDs approved by the operator. Paths,
    /// aliases and module imports do not convey approval.
    #[serde(default)]
    pub approved_module_cids: Vec<String>,

    /// Explicit operator consent to serve approved WASM modules to enrolled
    /// Trusted Circle peers over the authenticated Phase live relay. Default
    /// `false`. Requires `provide_wasm_enabled`, nonempty
    /// `circle_submitters` and nonempty `approved_module_cids`. Consuming
    /// capacity never sets this; nothing but the operator's own config does.
    #[serde(default)]
    pub share_wasm: bool,

    /// Exact lowercase-hex Ed25519 public keys of Trusted Circle peers that
    /// may submit WASM jobs to this node while `share_wasm` is `true`. The
    /// grant is workload-scoped: it authorizes WASM submission only and is
    /// independent of local `authorized_submitters` and of any inference
    /// allowlist.
    #[serde(default)]
    pub circle_submitters: Vec<String>,

    /// Maximum concurrent jobs
    #[serde(default = "default_max_concurrent_jobs")]
    pub max_concurrent_jobs: usize,

    /// WASM execution limits
    #[serde(default)]
    pub limits: ExecutionLimits,
}

fn default_max_concurrent_jobs() -> usize {
    4
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionLimits {
    /// Maximum memory per job (bytes)
    pub max_memory_bytes: u64,

    /// Maximum CPU cores per job
    pub max_cpu_cores: u32,

    /// Maximum execution time (seconds)
    pub max_timeout_seconds: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen_addrs: vec![], // Empty = use default /ip4/0.0.0.0/tcp/0
            peer_addrs: vec![],
            bootstrap_peers: vec![],
            provide_wasm_enabled: false,
            authorized_submitters: vec![],
            approved_module_cids: vec![],
            share_wasm: false,
            circle_submitters: vec![],
            max_concurrent_jobs: default_max_concurrent_jobs(),
            limits: ExecutionLimits::default(),
        }
    }
}

impl Default for ExecutionLimits {
    fn default() -> Self {
        Self {
            max_memory_bytes: MAX_WASM_JOB_MEMORY_BYTES,
            max_cpu_cores: MAX_WASM_JOB_CPU_CORES,
            max_timeout_seconds: MAX_WASM_JOB_TIMEOUT_SECONDS,
        }
    }
}

impl Config {
    /// Validate before storage or use, including preconfigured grants while
    /// providing WASM is disabled. No wildcard or unauthenticated mode exists.
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=MAX_CONCURRENT_WASM_JOBS).contains(&self.max_concurrent_jobs),
            "max_concurrent_jobs must be between 1 and {MAX_CONCURRENT_WASM_JOBS}"
        );
        ensure!(
            (1..=MAX_WASM_JOB_MEMORY_BYTES).contains(&self.limits.max_memory_bytes),
            "limits.max_memory_bytes must be between 1 and {MAX_WASM_JOB_MEMORY_BYTES}"
        );
        ensure!(
            (1..=MAX_WASM_JOB_TIMEOUT_SECONDS).contains(&self.limits.max_timeout_seconds),
            "limits.max_timeout_seconds must be between 1 and {MAX_WASM_JOB_TIMEOUT_SECONDS}"
        );
        ensure!(
            self.limits.max_cpu_cores == MAX_WASM_JOB_CPU_CORES,
            "limits.max_cpu_cores must be {MAX_WASM_JOB_CPU_CORES}"
        );
        validate_submitter_keys("authorized_submitters", &self.authorized_submitters)?;
        validate_submitter_keys("circle_submitters", &self.circle_submitters)?;
        ensure!(
            self.approved_module_cids.len() <= MAX_WASM_APPROVED_MODULE_CIDS,
            "approved_module_cids exceeds maximum of {MAX_WASM_APPROVED_MODULE_CIDS} entries"
        );
        let mut cids = HashSet::new();
        for (index, value) in self.approved_module_cids.iter().enumerate() {
            ensure!(
                BlobId::from_hex(value).is_some(),
                "approved_module_cids[{index}] must be a lowercase 64-character SHA-256 CID"
            );
            ensure!(
                cids.insert(value),
                "duplicate approved_module_cids entry at index {index}"
            );
        }
        if self.provide_wasm_enabled {
            ensure!(
                !self.authorized_submitters.is_empty(),
                "provide_wasm_enabled requires nonempty authorized_submitters"
            );
            ensure!(
                !self.approved_module_cids.is_empty(),
                "provide_wasm_enabled requires nonempty approved_module_cids"
            );
        }
        if self.share_wasm {
            ensure!(
                self.provide_wasm_enabled,
                "share_wasm requires provide_wasm_enabled"
            );
            ensure!(
                !self.circle_submitters.is_empty(),
                "share_wasm requires nonempty circle_submitters"
            );
            // Owner-private grants are verified with Unix permission bits
            // only; withhold sharing elsewhere rather than trust them.
            sharing_platform_supported().map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }

    /// Validated Trusted Circle WASM serving policy. Always returns a policy
    /// so a reloaded config can move live grants to the disabled state; the
    /// policy shares only when `share_wasm` and `provide_wasm_enabled` are
    /// both set. This registers no handler and opens no listener.
    pub fn circle_wasm_policy(&self) -> Result<CircleWasmPolicy> {
        self.validate()?;
        let approved_module_cids = self
            .approved_module_cids
            .iter()
            .map(|cid| BlobId::from_hex(cid).context("invalid approved module CID"))
            .collect::<Result<Vec<_>>>()?;
        Ok(CircleWasmPolicy {
            share_wasm: self.share_wasm && self.provide_wasm_enabled,
            submitters: self.circle_submitters.clone(),
            approved_module_cids,
            max_memory_bytes: self.limits.max_memory_bytes,
            max_duration: Duration::from_secs(self.limits.max_timeout_seconds),
        })
    }

    /// Build only the explicit, validated worker policy. This does not create
    /// a worker, resolve module files, or register any network handler.
    /// A future caller must additionally enforce authenticated peer binding,
    /// replay protection and `max_concurrent_jobs` before serving requests.
    pub fn wasm_worker_security(&self) -> Result<Option<WorkerSecurityConfig>> {
        self.validate()?;
        if !self.provide_wasm_enabled {
            return Ok(None);
        }
        let approved_module_cids = self
            .approved_module_cids
            .iter()
            .map(|cid| BlobId::from_hex(cid).context("invalid approved module CID"))
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(WorkerSecurityConfig {
            authorized_submitters: self.authorized_submitters.clone(),
            approved_module_cids,
            allow_unauthenticated: false,
            max_memory_bytes: self.limits.max_memory_bytes,
            max_duration: Duration::from_secs(self.limits.max_timeout_seconds),
        }))
    }

    /// Get platform-independent user config directory
    /// Linux: ~/.config/plasm/
    /// macOS: ~/Library/Application Support/plasm/ (or ~/.config/plasm/)
    /// Windows: %APPDATA%\plasm\
    pub fn user_config_dir() -> Option<PathBuf> {
        dirs::config_dir().map(|mut path| {
            path.push("plasm");
            path
        })
    }

    /// Get default user config file path
    /// Returns: ~/.config/plasm/config.json (or platform equivalent)
    pub fn default_user_config_path() -> Option<PathBuf> {
        Self::user_config_dir().map(|mut path| {
            path.push("config.json");
            path
        })
    }

    /// Get system-wide config path
    /// Returns: /etc/plasm/config.json on Unix-like systems
    pub fn system_config_path() -> PathBuf {
        #[cfg(unix)]
        {
            PathBuf::from("/etc/plasm/config.json")
        }
        #[cfg(not(unix))]
        {
            // On Windows, use ProgramData
            PathBuf::from("C:\\ProgramData\\plasm\\config.json")
        }
    }

    /// Try to load config from various locations in order:
    /// 1. Specified path (if provided; failure is terminal)
    /// 2. User config: ~/.config/plasm/config.json
    /// 3. System config: /etc/plasm/config.json
    /// 4. Default config if none found
    pub fn load_or_default(path: Option<&str>) -> Result<Self> {
        // An explicit operator selection must not silently select another
        // configuration (possibly with different admission permissions).
        if let Some(p) = path {
            return Self::load(p).with_context(|| format!("Failed to load config from: {}", p));
        }

        // Try user config
        if let Some(user_path) = Self::default_user_config_path() {
            if config_metadata(&user_path)?.is_some() {
                return Self::load(&user_path).with_context(|| {
                    format!("Failed to load user config from: {}", user_path.display())
                });
            }
        }

        // Try system config
        let sys_path = Self::system_config_path();
        if config_metadata(&sys_path)?.is_some() {
            return Self::load(&sys_path).with_context(|| {
                format!("Failed to load system config from: {}", sys_path.display())
            });
        }

        // Return default config
        Ok(Self::default())
    }

    /// Load configuration from JSON file
    pub fn load<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();
        let metadata = config_metadata(path)?.context("configuration file does not exist")?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        validate_config_directory(parent)?;
        ensure!(
            metadata.len() <= MAX_CONFIG_BYTES as u64,
            "configuration exceeds {MAX_CONFIG_BYTES} bytes"
        );
        let file = File::open(path)?;
        let opened = file.metadata()?;
        validate_config_metadata(&opened)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                opened.dev() == metadata.dev() && opened.ino() == metadata.ino(),
                "configuration changed while opening"
            );
        }
        // Check again after opening so a replacement by a symlink is not
        // accepted based solely on metadata from the opened target.
        config_metadata(path)?.context("configuration disappeared while opening")?;
        let mut content = String::new();
        file.take(MAX_CONFIG_BYTES as u64 + 1)
            .read_to_string(&mut content)?;
        ensure!(
            content.len() <= MAX_CONFIG_BYTES,
            "configuration exceeds {MAX_CONFIG_BYTES} bytes"
        );
        let config: Config = serde_json::from_str(&content)?;
        config.validate()?;
        #[cfg(unix)]
        if config.provide_wasm_enabled
            || config.share_wasm
            || !config.authorized_submitters.is_empty()
            || !config.circle_submitters.is_empty()
            || !config.approved_module_cids.is_empty()
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                opened.mode() & 0o077 == 0,
                "configuration with WASM admission grants must be owner-private (0600 or stricter)"
            );
        }
        Ok(config)
    }

    /// Save configuration atomically to a private JSON file (0600 on Unix).
    /// Creates parent directories if they don't exist.
    pub fn save<P: AsRef<Path>>(&self, path: P) -> Result<()> {
        self.validate()?;
        let content = serde_json::to_string_pretty(self)?;
        ensure!(
            content.len() <= MAX_CONFIG_BYTES,
            "configuration exceeds {MAX_CONFIG_BYTES} bytes"
        );
        publish_config(path.as_ref(), |file| file.write_all(content.as_bytes()))
    }

    /// Initialize a default config file in user's config directory
    pub fn init_user_config() -> Result<PathBuf> {
        let config_path = Self::default_user_config_path()
            .context("Could not determine user config directory")?;

        if config_metadata(&config_path)?.is_some() {
            anyhow::bail!("Config already exists at: {}", config_path.display());
        }

        let config = Self::default();
        config.save(&config_path)?;

        Ok(config_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    #[test]
    fn test_default_config() {
        let config = Config::default();
        assert_eq!(config.max_concurrent_jobs, 4);
        assert_eq!(config.limits.max_memory_bytes, 128 * 1024 * 1024);
        assert!(!config.provide_wasm_enabled);
        assert!(config.authorized_submitters.is_empty());
        assert!(config.approved_module_cids.is_empty());
        assert!(config.wasm_worker_security().unwrap().is_none());
    }

    #[test]
    fn test_save_load_config() {
        let temp_file = NamedTempFile::new().unwrap();
        let config = Config::default();

        config.save(temp_file.path()).unwrap();
        let loaded = Config::load(temp_file.path()).unwrap();

        assert_eq!(config.max_concurrent_jobs, loaded.max_concurrent_jobs);
        assert_eq!(
            config.limits.max_memory_bytes,
            loaded.limits.max_memory_bytes
        );
    }

    #[test]
    fn failed_partial_write_preserves_previous_config_and_removes_stage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        Config::default().save(&path).unwrap();
        let original = fs::read(&path).unwrap();
        let error = publish_config(&path, |file| {
            file.write_all(b"{\"provide_wasm_enabled\":")?;
            // A partially written staging file is not the published config.
            assert_eq!(fs::read(&path).unwrap(), original);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(file.metadata()?.permissions().mode() & 0o777, 0o600);
            }
            Err(io::Error::other("injected partial write failure"))
        })
        .unwrap_err();
        assert!(format!("{error:#}").contains("injected partial write failure"));
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(!Config::load(&path).unwrap().provide_wasm_enabled);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn refuses_non_regular_destination_and_failed_publication_cleans_stage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        // The destination becomes a directory after staging has begun.
        let error = publish_config(&path, |file| {
            file.write_all(b"{}")?;
            fs::create_dir(&path)
        })
        .unwrap_err();
        assert!(error.to_string().contains("regular file"));
        assert!(path.is_dir());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        assert!(Config::default().save(&path).is_err());
        assert!(Config::load(&path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn saves_private_atomic_replacement_and_loads_legacy_readable_defaults() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, b"{}").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!Config::load(&path).unwrap().provide_wasm_enabled);
        let mut prior = File::open(&path).unwrap();
        enabled_config().save(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(Config::load(&path).unwrap().provide_wasm_enabled);
        // The descriptor still sees the complete old file, proving save
        // published a replacement rather than truncating it in place.
        let mut old = String::new();
        prior.read_to_string(&mut old).unwrap();
        assert_eq!(old, "{}");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        let nested = dir.path().join("nested/config.json");
        Config::default().save(&nested).unwrap();
        assert_eq!(
            fs::metadata(&nested).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(nested.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_unsafe_config_permissions_and_hard_links() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = enabled_config();
        config.save(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Config::load(&path)
            .unwrap_err()
            .to_string()
            .contains("owner-private"));
        // Explicit save can safely migrate a readable-but-not-writable file.
        config.save(&path).unwrap();
        let mut disabled_with_grants = config.clone();
        disabled_with_grants.provide_wasm_enabled = false;
        disabled_with_grants.save(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(Config::load(&path)
            .unwrap_err()
            .to_string()
            .contains("owner-private"));
        Config::default().save(&path).unwrap();
        let original = fs::read(&path).unwrap();
        for mode in [0o620, 0o602] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            assert!(Config::load(&path)
                .unwrap_err()
                .to_string()
                .contains("group- or world-writable"));
            assert!(config.save(&path).is_err());
            assert_eq!(fs::read(&path).unwrap(), original);
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let alias = dir.path().join("alias.json");
        fs::hard_link(&path, &alias).unwrap();
        assert!(Config::load(&path)
            .unwrap_err()
            .to_string()
            .contains("multiple hard links"));
        assert!(config.save(&path).is_err());
        assert_eq!(fs::read(&alias).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_and_dangling_symlink_for_load_and_save() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.json");
        let link = dir.path().join("config.json");
        Config::default().save(&target).unwrap();
        let original = fs::read(&target).unwrap();
        symlink(&target, &link).unwrap();
        assert!(Config::load(&link).is_err());
        assert!(Config::load_or_default(Some(link.to_str().unwrap())).is_err());
        assert!(enabled_config().save(&link).is_err());
        assert_eq!(fs::read(&target).unwrap(), original);
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        fs::remove_file(&target).unwrap();
        assert!(Config::load(&link).is_err());
        assert!(enabled_config().save(&link).is_err());
        assert!(!target.exists());
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_writable_non_sticky_parent_without_changing_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        Config::default().save(&path).unwrap();
        let original = fs::read(&path).unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o770)).unwrap();
        assert!(Config::load(&path).is_err());
        assert!(enabled_config().save(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(
            fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777,
            0o770
        );
    }

    fn public_key(seed: u8) -> String {
        let key = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
        hex::encode(key.verifying_key().to_bytes())
    }

    fn enabled_config() -> Config {
        Config {
            provide_wasm_enabled: true,
            authorized_submitters: vec![public_key(7)],
            approved_module_cids: vec![BlobId::from_content(b"test module").to_string()],
            max_concurrent_jobs: 2,
            limits: ExecutionLimits {
                max_memory_bytes: 64 * 1024 * 1024,
                max_timeout_seconds: 60,
                ..ExecutionLimits::default()
            },
            ..Config::default()
        }
    }

    #[test]
    fn legacy_json_without_admission_fields_keeps_disabled_defaults() {
        let file = NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "{}").unwrap();
        let defaults = Config::load(file.path()).unwrap();
        assert_eq!(defaults.max_concurrent_jobs, 4);
        assert_eq!(defaults.limits.max_timeout_seconds, 300);
        assert_eq!(defaults.limits.max_cpu_cores, 1);
        assert!(defaults.wasm_worker_security().unwrap().is_none());
        std::fs::write(
            file.path(),
            r#"{
            "listen_addrs": ["/ip4/127.0.0.1/tcp/8000"],
            "peer_addrs": ["/ip4/127.0.0.1/tcp/9000"],
            "bootstrap_peers": [],
            "max_concurrent_jobs": 2,
            "limits": {"max_memory_bytes": 67108864, "max_cpu_cores": 1, "max_timeout_seconds": 60}
        }"#,
        )
        .unwrap();
        let legacy = Config::load(file.path()).unwrap();
        assert_eq!(legacy.listen_addrs, ["/ip4/127.0.0.1/tcp/8000"]);
        assert_eq!(legacy.peer_addrs, ["/ip4/127.0.0.1/tcp/9000"]);
        assert_eq!(legacy.max_concurrent_jobs, 2);
        assert_eq!(legacy.limits.max_memory_bytes, 67_108_864);
        assert_eq!(legacy.limits.max_timeout_seconds, 60);
        assert!(!legacy.provide_wasm_enabled);
        assert!(legacy.authorized_submitters.is_empty());
        assert!(legacy.approved_module_cids.is_empty());
        assert!(legacy.wasm_worker_security().unwrap().is_none());
    }

    #[test]
    fn enabled_policy_roundtrips_only_explicit_grants_and_limits() {
        let file = NamedTempFile::new().unwrap();
        let mut config = enabled_config();
        config.save(file.path()).unwrap();
        let loaded = Config::load_or_default(Some(file.path().to_str().unwrap())).unwrap();
        assert!(loaded.provide_wasm_enabled);
        assert_eq!(loaded.authorized_submitters, config.authorized_submitters);
        assert_eq!(loaded.approved_module_cids, config.approved_module_cids);
        assert_eq!(loaded.max_concurrent_jobs, 2);
        let policy = loaded.wasm_worker_security().unwrap().unwrap();
        assert!(!policy.allow_unauthenticated);
        assert_eq!(policy.authorized_submitters, config.authorized_submitters);
        assert_eq!(
            policy.approved_module_cids,
            [BlobId::from_content(b"test module")]
        );
        assert_eq!(policy.max_memory_bytes, loaded.limits.max_memory_bytes);
        assert_eq!(policy.max_duration, Duration::from_secs(60));
        assert!(policy.is_authorized_submitter(&public_key(7)));
        assert!(!policy.is_authorized_submitter(&public_key(8)));
        assert!(policy.is_approved_module(&BlobId::from_content(b"test module")));
        assert!(!policy.is_approved_module(&BlobId::from_content(b"another module")));
        config.provide_wasm_enabled = false;
        assert!(config.wasm_worker_security().unwrap().is_none());
    }

    // Invalid config must fail both APIs, and saving it cannot overwrite
    // a valid configuration or create its parent directory.
    fn assert_invalid(config: &Config, reason: &str) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        Config::default().save(&path).unwrap();
        let original = std::fs::read(&path).unwrap();
        let error = config.save(&path).unwrap_err();
        assert!(error.to_string().contains(reason), "{error:#}");
        assert_eq!(std::fs::read(&path).unwrap(), original);
        let missing = dir.path().join("missing/config.json");
        assert!(config.save(&missing).is_err());
        assert!(!missing.parent().unwrap().exists());
        // Serialize directly to emulate editing a config file without using save.
        std::fs::write(&path, serde_json::to_vec(config).unwrap()).unwrap();
        let error = Config::load(&path).unwrap_err();
        assert!(error.to_string().contains(reason), "{error:#}");
        assert!(config.wasm_worker_security().is_err());
    }

    #[test]
    fn enable_requires_both_nonempty_allowlists() {
        let mut config = enabled_config();
        config.authorized_submitters.clear();
        assert_invalid(&config, "requires nonempty authorized_submitters");
        let mut config = enabled_config();
        config.approved_module_cids.clear();
        assert_invalid(&config, "requires nonempty approved_module_cids");
    }

    #[test]
    fn rejects_malformed_wildcard_weak_and_duplicate_grants_even_when_disabled() {
        let mut config = Config::default();
        for invalid in [
            "*".into(),
            "ab".repeat(31),
            public_key(7).to_uppercase(),
            "gg".repeat(32),
        ] {
            config.authorized_submitters = vec![invalid];
            assert_invalid(&config, "authorized_submitters[0] must be");
        }
        config.authorized_submitters = vec!["00".repeat(32)];
        assert_invalid(&config, "weak Ed25519 key");
        let invalid_point = (0..=u8::MAX)
            .map(|byte| [byte; 32])
            .find(|bytes| VerifyingKey::from_bytes(bytes).is_err())
            .expect("invalid compressed Ed25519 point fixture");
        config.authorized_submitters = vec![hex::encode(invalid_point)];
        assert_invalid(&config, "invalid Ed25519 key");
        config.authorized_submitters = vec![public_key(7), public_key(7)];
        assert_invalid(&config, "duplicate authorized_submitters");
        config.authorized_submitters.clear();
        for invalid in [
            "*".into(),
            "hello.wasm".into(),
            "sha256:".to_string() + &"ab".repeat(32),
            "AB".repeat(32),
            "ab".repeat(31),
        ] {
            config.approved_module_cids = vec![invalid];
            assert_invalid(&config, "approved_module_cids[0] must be");
        }
        config.approved_module_cids = vec!["ab".repeat(32), "ab".repeat(32)];
        assert_invalid(&config, "duplicate approved_module_cids");
    }

    #[test]
    fn allowlist_lengths_are_bounded() {
        let mut config = enabled_config();
        config.authorized_submitters = (0..MAX_WASM_AUTHORIZED_SUBMITTERS)
            .map(|n| public_key(n as u8))
            .collect();
        config.approved_module_cids = (0..MAX_WASM_APPROVED_MODULE_CIDS)
            .map(|n| BlobId::from_content(&n.to_be_bytes()).to_string())
            .collect();
        config.validate().unwrap();
        config.authorized_submitters.push(public_key(200));
        assert_invalid(&config, "authorized_submitters exceeds maximum");
        config.authorized_submitters.pop();
        config
            .approved_module_cids
            .push(BlobId::from_content(b"extra CID").to_string());
        assert_invalid(&config, "approved_module_cids exceeds maximum");
    }

    #[test]
    fn validates_resource_and_concurrency_ceilings() {
        let mut config = enabled_config();
        for invalid in [0, MAX_CONCURRENT_WASM_JOBS + 1, usize::MAX] {
            config.max_concurrent_jobs = invalid;
            assert_invalid(&config, "max_concurrent_jobs");
        }
        config.max_concurrent_jobs = MAX_CONCURRENT_WASM_JOBS;
        for invalid in [0, MAX_WASM_JOB_MEMORY_BYTES + 1, u64::MAX] {
            config.limits.max_memory_bytes = invalid;
            assert_invalid(&config, "limits.max_memory_bytes");
        }
        config.limits.max_memory_bytes = MAX_WASM_JOB_MEMORY_BYTES;
        for invalid in [0, MAX_WASM_JOB_TIMEOUT_SECONDS + 1, u64::MAX] {
            config.limits.max_timeout_seconds = invalid;
            assert_invalid(&config, "limits.max_timeout_seconds");
        }
        config.limits.max_timeout_seconds = MAX_WASM_JOB_TIMEOUT_SECONDS;
        for invalid in [0, MAX_WASM_JOB_CPU_CORES + 1, u32::MAX] {
            config.limits.max_cpu_cores = invalid;
            assert_invalid(&config, "limits.max_cpu_cores");
        }
        config.limits.max_cpu_cores = MAX_WASM_JOB_CPU_CORES;
        config.validate().unwrap();
        config.max_concurrent_jobs = 1;
        config.limits.max_memory_bytes = 1;
        config.limits.max_timeout_seconds = 1;
        config.validate().unwrap();
    }

    fn sharing_config() -> Config {
        Config {
            share_wasm: true,
            circle_submitters: vec![public_key(9)],
            ..enabled_config()
        }
    }

    #[test]
    fn trusted_circle_sharing_is_off_by_default_and_for_legacy_configs() {
        let config = Config::default();
        assert!(!config.share_wasm);
        assert!(config.circle_submitters.is_empty());
        let policy = config.circle_wasm_policy().unwrap();
        assert!(!policy.share_wasm);
        assert!(policy.submitters.is_empty());

        // Local provision with grants does not imply remote sharing.
        let local_only = enabled_config().circle_wasm_policy().unwrap();
        assert!(!local_only.share_wasm);

        let file = NamedTempFile::new().unwrap();
        std::fs::write(file.path(), r#"{"provide_wasm_enabled":false}"#).unwrap();
        let legacy = Config::load(file.path()).unwrap();
        assert!(!legacy.share_wasm);
        assert!(!legacy.circle_wasm_policy().unwrap().share_wasm);
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "Trusted Circle sharing is withheld off Unix")]
    fn sharing_policy_carries_only_explicit_grants_and_ceilings() {
        let file = NamedTempFile::new().unwrap();
        let config = sharing_config();
        config.save(file.path()).unwrap();
        let loaded = Config::load(file.path()).unwrap();
        let policy = loaded.circle_wasm_policy().unwrap();
        assert!(policy.share_wasm);
        assert_eq!(policy.submitters, [public_key(9)]);
        assert_eq!(
            policy.approved_module_cids,
            [BlobId::from_content(b"test module")]
        );
        assert_eq!(policy.max_memory_bytes, 64 * 1024 * 1024);
        assert_eq!(policy.max_duration, Duration::from_secs(60));
        // Local submitters never become circle submitters.
        assert!(!policy.submitters.contains(&public_key(7)));
    }

    #[test]
    fn sharing_requires_provision_and_explicit_circle_submitters() {
        let mut config = sharing_config();
        config.provide_wasm_enabled = false;
        config.authorized_submitters.clear();
        config.approved_module_cids.clear();
        assert_invalid(&config, "share_wasm requires provide_wasm_enabled");
        let mut config = sharing_config();
        config.circle_submitters.clear();
        assert_invalid(&config, "share_wasm requires nonempty circle_submitters");
    }

    #[test]
    fn sharing_is_refused_wherever_the_platform_withholds_it() {
        // Runs everywhere: Unix accepts the grant, anything else (Windows
        // until its ACLs are qualified) refuses it and saves nothing.
        match sharing_platform_supported() {
            Ok(()) => sharing_config().validate().unwrap(),
            Err(reason) => assert_invalid(&sharing_config(), reason),
        }
        // Grants alone never need the platform gate: sharing stays off.
        Config {
            share_wasm: false,
            ..sharing_config()
        }
        .validate()
        .unwrap();
    }

    #[test]
    fn circle_submitters_reject_malformed_weak_and_duplicate_keys_even_when_disabled() {
        let mut config = Config::default();
        for invalid in ["*".into(), public_key(9).to_uppercase(), "ab".repeat(31)] {
            config.circle_submitters = vec![invalid];
            assert_invalid(&config, "circle_submitters[0] must be");
        }
        config.circle_submitters = vec!["00".repeat(32)];
        assert_invalid(&config, "weak Ed25519 key at circle_submitters[0]");
        config.circle_submitters = vec![public_key(9), public_key(9)];
        assert_invalid(&config, "duplicate circle_submitters");
        config.circle_submitters = (0..=MAX_WASM_AUTHORIZED_SUBMITTERS)
            .map(|n| public_key(n as u8))
            .collect();
        assert_invalid(&config, "circle_submitters exceeds maximum");
    }

    #[cfg(unix)]
    #[test]
    fn circle_grants_require_owner_private_config() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = Config {
            circle_submitters: vec![public_key(9)],
            ..Config::default()
        };
        config.save(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Config::load(&path)
            .unwrap_err()
            .to_string()
            .contains("owner-private"));
    }

    #[test]
    fn explicit_path_errors_are_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.json");
        let error = Config::load_or_default(Some(missing.to_str().unwrap())).unwrap_err();
        assert!(format!("{error:#}").contains("missing.json"));
        assert!(!missing.exists());
        let invalid = dir.path().join("invalid.json");
        std::fs::write(&invalid, b"not JSON").unwrap();
        assert!(Config::load_or_default(Some(invalid.to_str().unwrap())).is_err());
        assert!(Config::load_or_default(Some(dir.path().to_str().unwrap())).is_err());
    }

    #[test]
    fn rejects_unknown_fields_duplicate_keys_and_oversized_config() {
        let file = NamedTempFile::new().unwrap();
        for json in [
            r#"{"allow_unauthenticated":true}"#,
            r#"{"provide_wasm_enabled":false,"provide_wasm_enabled":true}"#,
            r#"{"limits":{"max_memory_bytes":1,"max_cpu_cores":1,"max_timeout_seconds":1,"extra":true}}"#,
        ] {
            std::fs::write(file.path(), json).unwrap();
            assert!(Config::load(file.path()).is_err());
        }
        file.as_file().set_len(MAX_CONFIG_BYTES as u64 + 1).unwrap();
        assert!(Config::load(file.path())
            .unwrap_err()
            .to_string()
            .contains("exceeds"));
        let config = Config {
            listen_addrs: vec!["x".repeat(MAX_CONFIG_BYTES)],
            ..Config::default()
        };
        assert!(config
            .save(file.path())
            .unwrap_err()
            .to_string()
            .contains("exceeds"));
    }
}
