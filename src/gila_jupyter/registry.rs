#![allow(unused_imports)]
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::cli::*;
use super::notebook::*;
use super::process::*;
use super::serde_compat::*;
use super::server::*;
#[cfg(windows)]
use super::windows::*;

pub(crate) const REGISTRY_SCHEMA_VERSION: u32 = 1;
/// Default bound on how long one CLI process waits for `servers.lock`. Kept
/// short so a wedged holder surfaces as an error instead of a hang.
pub(crate) const REGISTRY_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
/// Operator override for [`REGISTRY_LOCK_TIMEOUT`], in whole seconds. Read once
/// when the registry is opened; for hosts whose fsync can stall for seconds
/// while several `gila jupyter` processes queue on the lock.
pub(crate) const REGISTRY_LOCK_TIMEOUT_ENV: &str = "GILA_JUPYTER_REGISTRY_LOCK_TIMEOUT_SECS";
pub(crate) const REGISTRY_LOCK_RETRY: Duration = Duration::from_millis(25);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerRecord {
    pub handle_id: u64,
    #[serde(with = "instance_id_serde")]
    pub instance_id: [u8; 16],
    pub url: String,
    pub port: u16,
    pub token: String,
    pub pid: Option<u32>,
    pub registered_at_unix_ms: u64,
    #[serde(default)]
    pub log_path: Option<String>,
    /// True only when `url` is bound to this record's random instance ID via
    /// the exact `/__gila/<instance-id>/` base path. Records written by older
    /// Gila versions deserialize as unbound and are never sent a shutdown
    /// request while their socket is accepting connections.
    #[serde(default)]
    pub identity_bound: bool,
    /// Private per-instance runtime directory, relative to `GILA_HOME`.
    /// Older records do not have one and remain readable.
    #[serde(default)]
    pub runtime_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RegistryFile {
    pub schema_version: u32,
    pub revision: u64,
    pub next_handle: u64,
    #[serde(deserialize_with = "deserialize_server_map")]
    pub servers: BTreeMap<u64, ServerRecord>,
}

#[derive(Debug)]
pub struct RegistryStore {
    pub(crate) root: PathBuf,
    lock_timeout: Duration,
}

#[derive(Debug)]
pub struct RegistryTransaction {
    data: RegistryFile,
    lock_file: fs::File,
    reg_path: PathBuf,
    allocated_handles: HashSet<u64>,
    dirty: bool,
}

impl Drop for RegistryTransaction {
    /// Unlock explicitly: closing the fd is not enough while a forked child
    /// still holds a duplicate of it.
    fn drop(&mut self) {
        let _ = fs4::FileExt::unlock(&self.lock_file);
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyServerRecord {
    handle_id: u64,
    url: String,
    port: u16,
    token: String,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    start_time_unix: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct OnDiskRegistryFile {
    schema_version: u32,
    revision: u64,
    next_handle: u64,
    #[serde(deserialize_with = "deserialize_string_server_map")]
    servers: BTreeMap<String, ServerRecord>,
}

impl OnDiskRegistryFile {
    fn into_registry(self) -> Result<RegistryFile> {
        let mut servers = BTreeMap::new();
        for (encoded_handle, record) in self.servers {
            let handle = encoded_handle
                .parse::<u64>()
                .with_context(|| format!("registry server key is not a u64: {encoded_handle}"))?;
            if servers.insert(handle, record).is_some() {
                anyhow::bail!("duplicate numeric server handle key: {handle}");
            }
        }

        Ok(RegistryFile {
            schema_version: self.schema_version,
            revision: self.revision,
            next_handle: self.next_handle,
            servers,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum OnDiskRegistry {
    Current(OnDiskRegistryFile),
    Legacy(Vec<LegacyServerRecord>),
}

enum LoadOutcome {
    Current(RegistryFile),
    Missing(RegistryFile),
    Migrated(RegistryFile),
}

pub(crate) fn empty_registry() -> RegistryFile {
    RegistryFile {
        schema_version: REGISTRY_SCHEMA_VERSION,
        revision: 0,
        next_handle: 1,
        servers: BTreeMap::new(),
    }
}

pub(crate) fn validate_registry(registry: &RegistryFile) -> Result<()> {
    if registry.schema_version != REGISTRY_SCHEMA_VERSION {
        anyhow::bail!(
            "unsupported registry schema version: {}",
            registry.schema_version
        );
    }
    if registry.next_handle == 0 {
        anyhow::bail!("registry next_handle must not be zero");
    }

    for (&handle, record) in &registry.servers {
        if handle == 0 || record.handle_id == 0 {
            anyhow::bail!("registry server handles must not be zero");
        }
        if handle != record.handle_id {
            anyhow::bail!(
                "registry key {handle} does not match record handle {}",
                record.handle_id
            );
        }
        if handle >= registry.next_handle {
            anyhow::bail!(
                "registry next_handle {} must be greater than server handle {handle}",
                registry.next_handle
            );
        }
    }

    Ok(())
}

pub(crate) fn validate_root_path(root: &Path) -> Result<()> {
    if root.as_os_str().is_empty() {
        anyhow::bail!("registry root must not be empty");
    }
    if !root.is_absolute() {
        anyhow::bail!("registry root must be absolute: {}", root.display());
    }
    Ok(())
}

pub(crate) fn reject_unsafe_existing_root(root: &Path) -> Result<()> {
    match fs::symlink_metadata(root) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                anyhow::bail!("registry root must not be a symlink: {}", root.display());
            }
            if !metadata.is_dir() {
                anyhow::bail!("registry root must be a directory: {}", root.display());
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("failed to inspect registry root {}", root.display())),
    }
}

pub(crate) fn initialize_registry_root(root: &Path) -> Result<()> {
    validate_root_path(root)?;
    reject_unsafe_existing_root(root)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;

        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(root)
            .with_context(|| format!("failed to create registry root {}", root.display()))?;
    }
    #[cfg(windows)]
    {
        if !root.exists() {
            if let Some(parent) = root.parent() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create registry root parent {}", parent.display())
                })?;
            }
            match windows_private::create_private_directory(root) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("failed to create private registry root {}", root.display())
                    });
                }
            }
        }
    }
    #[cfg(all(not(unix), not(windows)))]
    fs::create_dir_all(root)
        .with_context(|| format!("failed to create registry root {}", root.display()))?;

    // Check again after creation so a final-component symlink or non-directory
    // introduced during the create is never accepted on any platform.
    reject_unsafe_existing_root(root)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(root, fs::Permissions::from_mode(0o700)).with_context(|| {
            format!(
                "failed to set registry root permissions on {}",
                root.display()
            )
        })?;
    }

    #[cfg(windows)]
    {
        windows_private::enforce_private_path(root, true).with_context(|| {
            format!(
                "failed to enforce private Windows ACL on registry root {}",
                root.display()
            )
        })?;
    }

    Ok(())
}

pub(crate) fn resolve_registry_root() -> Result<PathBuf> {
    let root = match std::env::var_os("GILA_HOME") {
        Some(value) => {
            if value.is_empty() {
                anyhow::bail!("GILA_HOME must not be empty");
            }
            PathBuf::from(value)
        }
        None => directories::BaseDirs::new()
            .context("failed to determine the home directory for the registry")?
            .home_dir()
            .join(".gila"),
    };

    validate_root_path(&root)?;
    Ok(root)
}

pub(crate) fn open_lock_file(lock_path: &Path) -> Result<fs::File> {
    match fs::symlink_metadata(lock_path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            anyhow::bail!("registry lock file must not be a symlink")
        }
        Ok(metadata) if !metadata.is_file() => {
            anyhow::bail!("registry lock path must be a regular file")
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("failed to inspect registry lock file"),
    }

    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    let lock_file = options
        .open(lock_path)
        .context("failed to open registry lock file")?;

    #[cfg(windows)]
    {
        let secured = windows_private::enforce_private_path(lock_path, false)
            .context("failed to enforce private Windows ACL on registry lock file")?;
        validate_windows_file_identity(&lock_file, &secured)
            .context("registry lock file changed while securing it")?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        lock_file
            .set_permissions(fs::Permissions::from_mode(0o600))
            .context("failed to repair registry lock file permissions")?;
    }

    Ok(lock_file)
}

pub(crate) fn acquire_exclusive_lock(lock_file: &fs::File, timeout: Duration) -> Result<()> {
    let started = std::time::Instant::now();
    acquire_exclusive_lock_with(lock_file, timeout, || started.elapsed(), thread::sleep)
}

/// The registry-lock wait policy with its clock (`elapsed`) and its pause
/// injected: real time in production, virtual time in tests, so the bound it
/// honours can be proven without spending host time.
pub(crate) fn acquire_exclusive_lock_with(
    lock_file: &fs::File,
    timeout: Duration,
    elapsed: impl Fn() -> Duration,
    mut pause: impl FnMut(Duration),
) -> Result<()> {
    loop {
        match fs4::FileExt::try_lock(lock_file) {
            Ok(()) => return Ok(()),
            Err(fs4::TryLockError::WouldBlock) => {
                let waited = elapsed();
                if waited >= timeout {
                    anyhow::bail!("timed out after {timeout:?} waiting for the registry lock");
                }
                pause(REGISTRY_LOCK_RETRY.min(timeout - waited));
            }
            Err(fs4::TryLockError::Error(error)) => {
                return Err(error).context("failed to acquire registry lock")
            }
        }
    }
}

pub(crate) fn atomic_write_registry_with<F>(
    path: &Path,
    registry: &RegistryFile,
    writer: F,
) -> Result<()>
where
    F: FnOnce(&mut fs::File, &[u8]) -> io::Result<()>,
{
    validate_registry(registry)?;
    let encoded = serde_json::to_vec(registry).context("failed to serialize registry")?;

    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    #[cfg(windows)]
    let mut written_identity = None;
    atomicwrites::AtomicFile::new(path, atomicwrites::AllowOverwrite)
        .write_with_options(
            |file| {
                writer(file, &encoded)?;
                #[cfg(windows)]
                {
                    written_identity = Some(windows_private::file_identity(file)?);
                }
                Ok::<(), io::Error>(())
            },
            options,
        )
        .context("failed to write registry atomically")?;

    #[cfg(windows)]
    {
        let secured = windows_private::enforce_private_path(path, false)
            .context("failed to enforce private Windows ACL on registry file")?;
        if written_identity != Some(windows_private::file_identity(&secured)?) {
            anyhow::bail!("registry file was replaced during atomic commit");
        }
    }
    Ok(())
}

pub(crate) fn atomic_write_registry(path: &Path, registry: &RegistryFile) -> Result<()> {
    atomic_write_registry_with(path, registry, |file, encoded| file.write_all(encoded))
}

/// Largest accepted wait-bound override: a day, so a deadline built from it
/// can never overflow an `Instant`.
pub(crate) const MAX_SECONDS_OVERRIDE: u64 = 86_400;

/// `default`, unless the environment variable `var` (whose value is `value`)
/// holds a whole number of seconds from 1 to [`MAX_SECONDS_OVERRIDE`].
pub(crate) fn seconds_override(
    var: &str,
    value: Option<&std::ffi::OsStr>,
    default: Duration,
) -> Result<Duration> {
    let Some(value) = value else {
        return Ok(default);
    };
    match value.to_str().and_then(|text| text.parse::<u64>().ok()) {
        Some(seconds) if (1..=MAX_SECONDS_OVERRIDE).contains(&seconds) => {
            Ok(Duration::from_secs(seconds))
        }
        _ => anyhow::bail!(
            "{var} must be a whole number of seconds from 1 to {MAX_SECONDS_OVERRIDE}"
        ),
    }
}

impl RegistryStore {
    pub fn new() -> Result<Self> {
        let lock_timeout = seconds_override(
            REGISTRY_LOCK_TIMEOUT_ENV,
            std::env::var_os(REGISTRY_LOCK_TIMEOUT_ENV).as_deref(),
            REGISTRY_LOCK_TIMEOUT,
        )?;
        Ok(Self {
            lock_timeout,
            ..Self::from_root(resolve_registry_root()?)?
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(root: PathBuf) -> Result<Self> {
        Self::from_root(root)
    }

    fn from_root(root: PathBuf) -> Result<Self> {
        initialize_registry_root(&root)?;
        Ok(Self {
            root,
            lock_timeout: REGISTRY_LOCK_TIMEOUT,
        })
    }

    pub fn root_path(&self) -> &Path {
        &self.root
    }

    fn registry_path(&self) -> PathBuf {
        self.root.join("servers.json")
    }

    fn lock_path(&self) -> PathBuf {
        self.root.join("servers.lock")
    }

    pub fn snapshot(&self) -> Result<RegistryFile> {
        Ok(self.begin_transaction()?.data.clone())
    }

    pub fn begin_transaction(&self) -> Result<RegistryTransaction> {
        self.begin_transaction_with_timeout(self.lock_timeout)
    }

    fn begin_transaction_with_timeout(&self, timeout: Duration) -> Result<RegistryTransaction> {
        let lock_path = self.lock_path();
        let reg_path = self.registry_path();
        let lock_file = open_lock_file(&lock_path)?;
        acquire_exclusive_lock(&lock_file, timeout)?;

        let outcome = self.load_registry(&reg_path)?;
        let data = match outcome {
            LoadOutcome::Current(data) | LoadOutcome::Missing(data) => data,
            LoadOutcome::Migrated(data) => {
                // Migration is a committed mutation. Persist it before exposing
                // the transaction, while the same exclusive lock is still held.
                atomic_write_registry(&reg_path, &data)?;
                data
            }
        };

        Ok(RegistryTransaction {
            data,
            lock_file,
            reg_path,
            allocated_handles: HashSet::new(),
            dirty: false,
        })
    }

    fn load_registry(&self, path: &Path) -> Result<LoadOutcome> {
        #[cfg(windows)]
        let read_result = (|| -> io::Result<Vec<u8>> {
            let mut file = windows_private::enforce_private_path(path, false)?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(bytes)
        })();
        #[cfg(not(windows))]
        let read_result = fs::read(path);

        let bytes = match read_result {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(LoadOutcome::Missing(empty_registry()));
            }
            Err(e) => return Err(e).context("failed to read registry"),
        };

        match serde_json::from_slice::<OnDiskRegistry>(&bytes)
            .context("malformed registry: expected schema v1 or the legacy server array")?
        {
            OnDiskRegistry::Current(registry) => {
                let registry = registry.into_registry()?;
                validate_registry(&registry)?;
                Ok(LoadOutcome::Current(registry))
            }
            OnDiskRegistry::Legacy(legacy) => {
                let mut servers = BTreeMap::new();
                let mut seen = HashSet::new();

                for legacy_record in legacy {
                    let LegacyServerRecord {
                        handle_id,
                        url,
                        port,
                        token,
                        pid,
                        start_time_unix,
                    } = legacy_record;

                    if handle_id == 0 {
                        anyhow::bail!("legacy registry server handle must not be zero");
                    }
                    if !seen.insert(handle_id) {
                        anyhow::bail!("duplicate legacy registry handle: {handle_id}");
                    }

                    let mut instance_bytes = [0u8; 16];
                    use rand::RngCore;
                    rand::thread_rng().fill_bytes(&mut instance_bytes);

                    let registered_at_unix_ms = start_time_unix
                        .unwrap_or(0)
                        .checked_mul(1_000)
                        .context("legacy start_time_unix overflows milliseconds")?;

                    let rec = ServerRecord {
                        handle_id,
                        instance_id: instance_bytes,
                        url,
                        port,
                        token,
                        pid,
                        registered_at_unix_ms,
                        log_path: None,
                        identity_bound: false,
                        runtime_path: None,
                    };
                    servers.insert(handle_id, rec);
                }

                let next_handle = match servers.keys().next_back().copied() {
                    Some(maximum) => maximum
                        .checked_add(1)
                        .context("legacy registry handle overflow")?,
                    None => 1,
                };
                let registry = RegistryFile {
                    schema_version: REGISTRY_SCHEMA_VERSION,
                    // Loading legacy data and replacing it with v1 is the first
                    // committed mutation in the versioned registry.
                    revision: 1,
                    next_handle,
                    servers,
                };
                validate_registry(&registry)?;
                Ok(LoadOutcome::Migrated(registry))
            }
        }
    }
}

impl RegistryTransaction {
    pub fn snapshot(&self) -> &RegistryFile {
        &self.data
    }

    pub fn allocate_handle(&mut self) -> Result<u64> {
        let handle = self.data.next_handle;
        let next_handle = handle.checked_add(1).context("registry handle overflow")?;
        let revision = self
            .data
            .revision
            .checked_add(1)
            .context("registry revision overflow")?;

        self.data.next_handle = next_handle;
        self.data.revision = revision;
        self.allocated_handles.insert(handle);
        self.dirty = true;
        Ok(handle)
    }

    pub fn insert(&mut self, record: ServerRecord) -> Result<()> {
        let handle = record.handle_id;
        if handle == 0 {
            anyhow::bail!("Cannot insert record with zero handle");
        }
        if self.data.servers.contains_key(&handle) {
            anyhow::bail!("record with handle {handle} already exists");
        }
        if !self.allocated_handles.contains(&handle) {
            anyhow::bail!("record handle {handle} was not allocated by this transaction");
        }

        let revision = self
            .data
            .revision
            .checked_add(1)
            .context("registry revision overflow")?;
        self.data.servers.insert(handle, record);
        self.data.revision = revision;
        self.allocated_handles.remove(&handle);
        self.dirty = true;
        Ok(())
    }

    pub(crate) fn ensure_socket_available(&self, socket_addr: SocketAddr) -> Result<()> {
        for record in self.data.servers.values() {
            match validate_stored_record(record) {
                Ok(endpoint) if endpoint.socket_addr == socket_addr => {
                    anyhow::bail!(
                        "Jupyter socket {socket_addr} is already registered as handle {}",
                        record.handle_id
                    )
                }
                Ok(_) => {}
                Err(error) if record.port == socket_addr.port() => {
                    anyhow::bail!(
                        "cannot register Jupyter socket {socket_addr}: handle {} uses the same port but has invalid endpoint metadata: {error}",
                        record.handle_id
                    )
                }
                Err(_) => {}
            }
        }
        Ok(())
    }

    pub fn compare_and_delete(&mut self, handle: u64, instance_id: [u8; 16]) -> Result<bool> {
        let matches = self
            .data
            .servers
            .get(&handle)
            .is_some_and(|record| record.instance_id == instance_id);
        if !matches {
            return Ok(false);
        }

        let revision = self
            .data
            .revision
            .checked_add(1)
            .context("registry revision overflow")?;
        self.data.servers.remove(&handle);
        self.data.revision = revision;
        self.dirty = true;
        Ok(true)
    }

    pub fn commit(self) -> Result<()> {
        self.commit_with_writer(|file, encoded| file.write_all(encoded))
    }

    fn commit_with_writer<F>(self, writer: F) -> Result<()>
    where
        F: FnOnce(&mut fs::File, &[u8]) -> io::Result<()>,
    {
        let result = if self.dirty {
            atomic_write_registry_with(&self.reg_path, &self.data, writer)
        } else {
            Ok(())
        };

        // Unlock only after the atomic replacement (or its failure) has completed.
        drop(self);
        result
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;
    use tempfile::TempDir;

    fn test_store(temp: &TempDir) -> RegistryStore {
        RegistryStore::for_test(temp.path().to_path_buf()).expect("store")
    }

    fn legacy_record(handle_id: u64, port: u16) -> serde_json::Value {
        serde_json::json!({
            "handle_id": handle_id,
            "url": format!("http://127.0.0.1:{port}"),
            "port": port,
            "token": format!("token-{handle_id}"),
            "pid": 1234,
            "start_time_unix": 2
        })
    }

    fn server_record(handle_id: u64, instance_id: [u8; 16]) -> ServerRecord {
        ServerRecord {
            handle_id,
            instance_id,
            url: "http://127.0.0.1:8888".to_string(),
            port: 8888,
            token: "token".to_string(),
            pid: Some(1234),
            registered_at_unix_ms: 2_000,
            log_path: Some("server.log".to_string()),
            identity_bound: false,
            runtime_path: None,
        }
    }

    fn assert_rejected_without_rewrite(store: &RegistryStore, original: &[u8]) {
        fs::write(store.registry_path(), original).expect("write invalid registry");
        assert!(store.begin_transaction().is_err());
        assert_eq!(
            fs::read(store.registry_path()).expect("read invalid registry"),
            original
        );
    }

    #[test]
    fn missing_registry_starts_empty_without_creating_data_file() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let tx = store.begin_transaction().expect("transaction");
        assert_eq!(tx.snapshot(), &empty_registry());
        assert!(!store.registry_path().exists());
    }

    #[test]
    fn actual_legacy_object_array_migrates_and_rewrites_immediately() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let legacy_json = serde_json::to_vec(&vec![legacy_record(1, 8888), legacy_record(2, 8889)])
            .expect("json");
        fs::write(store.registry_path(), legacy_json).expect("write legacy");

        let tx = store.begin_transaction().expect("transaction");
        assert_eq!(tx.snapshot().schema_version, REGISTRY_SCHEMA_VERSION);
        assert_eq!(tx.snapshot().revision, 1);
        assert_eq!(tx.snapshot().next_handle, 3);
        assert_eq!(tx.snapshot().servers.len(), 2);
        assert_eq!(tx.snapshot().servers[&1].registered_at_unix_ms, 2_000);
        assert!(!tx.snapshot().servers[&1].identity_bound);
        assert_eq!(tx.snapshot().servers[&1].runtime_path, None);

        // The migration must already be durable even though this transaction
        // is still holding the lock and has not been committed by the caller.
        let rewritten: RegistryFile = serde_json::from_slice(
            &fs::read(store.registry_path()).expect("read migrated registry"),
        )
        .expect("schema v1 registry");
        assert_eq!(rewritten, *tx.snapshot());
    }

    #[test]
    fn prior_schema_v1_records_deserialize_as_unbound() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let prior = serde_json::json!({
            "schema_version": 1,
            "revision": 2,
            "next_handle": 2,
            "servers": {
                "1": {
                    "handle_id": 1,
                    "instance_id": "01010101010101010101010101010101",
                    "url": "http://127.0.0.1:8888/",
                    "port": 8888,
                    "token": "legacy-token",
                    "pid": 123,
                    "registered_at_unix_ms": 2,
                    "log_path": null
                }
            }
        });
        fs::write(store.registry_path(), serde_json::to_vec(&prior).unwrap()).unwrap();
        let snapshot = store.snapshot().expect("prior schema-v1 snapshot");
        assert!(!snapshot.servers[&1].identity_bound);
        assert_eq!(snapshot.servers[&1].runtime_path, None);
    }

    #[test]
    fn malformed_registry_is_preserved_byte_for_byte() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        assert_rejected_without_rewrite(&store, b"{ broken json");
    }

    #[test]
    fn unsupported_schema_is_preserved_byte_for_byte() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let unsupported = serde_json::to_vec(&RegistryFile {
            schema_version: 2,
            revision: 0,
            next_handle: 1,
            servers: BTreeMap::new(),
        })
        .expect("json");
        assert_rejected_without_rewrite(&store, &unsupported);
    }

    #[test]
    fn zero_legacy_handle_is_preserved_byte_for_byte() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let zero = serde_json::to_vec(&vec![legacy_record(0, 8888)]).expect("json");
        assert_rejected_without_rewrite(&store, &zero);
    }

    #[test]
    fn duplicate_legacy_handles_are_preserved_byte_for_byte() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let duplicate = serde_json::to_vec(&vec![legacy_record(1, 8888), legacy_record(1, 8889)])
            .expect("json");
        assert_rejected_without_rewrite(&store, &duplicate);
    }

    #[test]
    fn legacy_handle_overflow_is_preserved_byte_for_byte() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let overflow = serde_json::to_vec(&vec![legacy_record(u64::MAX, 8888)]).expect("json");
        assert_rejected_without_rewrite(&store, &overflow);
    }

    #[test]
    fn duplicate_current_server_keys_are_preserved_byte_for_byte() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let record = serde_json::to_string(&server_record(1, [1; 16])).expect("record json");
        let duplicate = format!(
            "{{\"schema_version\":1,\"revision\":0,\"next_handle\":2,\"servers\":{{\"1\":{record},\"1\":{record}}}}}"
        );
        assert_rejected_without_rewrite(&store, duplicate.as_bytes());
    }

    #[test]
    fn handles_remain_monotonic_across_delete_and_reopen() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);

        let mut tx = store.begin_transaction().expect("tx1");
        let h1 = tx.allocate_handle().expect("h1");
        assert_eq!(h1, 1);
        tx.insert(server_record(h1, [1; 16])).expect("insert");
        tx.commit().expect("commit1");

        let mut delete_tx = store.begin_transaction().expect("delete tx");
        assert!(delete_tx.compare_and_delete(h1, [1; 16]).expect("delete"));
        delete_tx.commit().expect("delete commit");

        let mut reopen_tx = store.begin_transaction().expect("reopen tx");
        assert!(reopen_tx.snapshot().servers.is_empty());
        assert_eq!(reopen_tx.snapshot().revision, 3);
        assert!(reopen_tx.insert(server_record(h1, [2; 16])).is_err());
        let h2 = reopen_tx.allocate_handle().expect("h2");
        assert_eq!(h2, 2);
        reopen_tx.commit().expect("commit h2");

        let snapshot = store.snapshot().expect("snapshot");
        assert_eq!(snapshot.next_handle, 3);
        assert_eq!(snapshot.revision, 4);
    }

    #[test]
    fn instance_mismatch_preserves_the_record_and_exact_file() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);

        let mut tx = store.begin_transaction().expect("tx1");
        let h = tx.allocate_handle().expect("h");
        tx.insert(server_record(h, [1; 16])).expect("insert");
        tx.commit().expect("commit1");
        let before = fs::read(store.registry_path()).expect("read before mismatch");

        let mut tx2 = store.begin_transaction().expect("tx2");
        let deleted = tx2
            .compare_and_delete(h, [2; 16])
            .expect("compare_and_delete");
        assert!(!deleted);
        assert!(tx2.snapshot().servers.contains_key(&h));
        tx2.commit().expect("no-op commit");
        assert_eq!(
            fs::read(store.registry_path()).expect("read after mismatch"),
            before
        );
    }

    #[test]
    fn instance_id_serialization_is_lowercase_and_roundtrips_exactly() {
        let instance_id = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0xfe, 0xff,
        ];
        let record = server_record(1, instance_id);
        let encoded = serde_json::to_string(&record).expect("serialize record");
        assert!(encoded.contains("000102030405060708090a0b0c0dfeff"));
        let decoded: ServerRecord = serde_json::from_str(&encoded).expect("deserialize record");
        assert_eq!(decoded.instance_id, instance_id);
    }

    #[test]
    fn failed_atomic_commit_preserves_the_prior_valid_registry() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);

        let mut initial = store.begin_transaction().expect("initial tx");
        let handle = initial.allocate_handle().expect("handle");
        initial
            .insert(server_record(handle, [3; 16]))
            .expect("insert");
        initial.commit().expect("initial commit");
        let before = fs::read(store.registry_path()).expect("read prior registry");

        let mut failing = store.begin_transaction().expect("failing tx");
        failing.allocate_handle().expect("allocate mutation");
        let error = failing
            .commit_with_writer(|file, _encoded| {
                file.write_all(b"partial replacement")?;
                Err(io::Error::other("forced commit failure"))
            })
            .expect_err("forced writer failure must propagate");
        assert!(error
            .to_string()
            .contains("failed to write registry atomically"));
        assert_eq!(
            fs::read(store.registry_path()).expect("read preserved registry"),
            before
        );
    }

    #[test]
    fn seconds_override_defaults_without_a_value() {
        assert_eq!(
            seconds_override(REGISTRY_LOCK_TIMEOUT_ENV, None, REGISTRY_LOCK_TIMEOUT).unwrap(),
            REGISTRY_LOCK_TIMEOUT
        );
    }

    #[test]
    fn seconds_override_accepts_whole_seconds_up_to_a_day() {
        for (text, seconds) in [("1", 1), ("120", 120), ("86400", 86_400)] {
            let value = std::ffi::OsString::from(text);
            assert_eq!(
                seconds_override(
                    STARTUP_TIMEOUT_ENV,
                    Some(value.as_os_str()),
                    STARTUP_TIMEOUT
                )
                .unwrap(),
                Duration::from_secs(seconds)
            );
        }
    }

    #[test]
    fn seconds_override_rejects_zero_overlong_and_non_integers() {
        for bad in ["", "0", "-1", "1.5", " 5", "five", "86401"] {
            let value = std::ffi::OsString::from(bad);
            let error = seconds_override(
                REGISTRY_LOCK_TIMEOUT_ENV,
                Some(value.as_os_str()),
                REGISTRY_LOCK_TIMEOUT,
            )
            .expect_err("invalid override must be rejected");
            assert!(
                error.to_string().contains(REGISTRY_LOCK_TIMEOUT_ENV),
                "error must name the variable for {bad:?}: {error}"
            );
        }
    }

    /// Regression (lane-79): the lock wait was a hardcoded 5 s, so a holder
    /// whose commit stalled in fsync failed every queued start. Virtual time:
    /// the holder releases at 6 s; a 7 s configured wait must still be
    /// waiting then and acquire, on any schedule and in no host time.
    #[test]
    fn lock_wait_outlasts_the_default_when_configured_longer() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let mut holder = Some(store.begin_transaction().expect("holder"));
        let waiter = open_lock_file(&store.lock_path()).expect("waiter handle");
        let release_at = REGISTRY_LOCK_TIMEOUT + Duration::from_secs(1);
        let now = std::cell::Cell::new(Duration::ZERO);

        acquire_exclusive_lock_with(
            &waiter,
            release_at + Duration::from_secs(1),
            || now.get(),
            |pause| {
                now.set(now.get() + pause);
                if now.get() >= release_at {
                    holder.take();
                }
            },
        )
        .expect("a 7 s wait must outlast a holder released at 6 s");
        assert!(holder.is_none(), "acquired before the holder released");
        assert!(now.get() >= release_at);
    }

    /// Regression: the lock was released only by closing its fd, and a flock
    /// outlives that close while a duplicate exists (a child forked by another
    /// thread, before its exec). `try_clone` stands in for the child.
    #[cfg(unix)]
    #[test]
    fn dropping_a_transaction_unlocks_despite_a_duplicated_fd() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let holder = store.begin_transaction().expect("holder");
        let _inherited = holder.lock_file.try_clone().expect("dup");
        drop(holder);
        let waiter = open_lock_file(&store.lock_path()).expect("waiter handle");
        fs4::FileExt::try_lock(&waiter).expect("lock must be free after drop");
    }

    /// The same policy gives up exactly at its configured bound (virtual time)
    /// and names that bound.
    #[test]
    fn lock_wait_gives_up_at_its_configured_bound() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let _holder = store.begin_transaction().expect("holder");
        let waiter = open_lock_file(&store.lock_path()).expect("waiter handle");
        let bound = Duration::from_secs(2);
        let now = std::cell::Cell::new(Duration::ZERO);

        let error = acquire_exclusive_lock_with(
            &waiter,
            bound,
            || now.get(),
            |pause| now.set(now.get() + pause),
        )
        .expect_err("a never-released holder must exhaust the bound");
        assert_eq!(now.get(), bound, "gave up before or after its bound");
        assert!(error.to_string().contains("timed out after 2s"), "{error}");
    }

    /// `begin_transaction` must hand the store's configured bound to the wait,
    /// not the 5 s default: with 1 ms configured it fails naming 1 ms.
    #[test]
    fn begin_transaction_uses_the_configured_lock_bound() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let _holder = store.begin_transaction().expect("holder");
        let bounded = RegistryStore {
            lock_timeout: Duration::from_millis(1),
            ..test_store(&tmp)
        };
        let error = bounded
            .begin_transaction()
            .expect_err("held lock must time out");
        assert!(error.to_string().contains("timed out after 1ms"), "{error}");
    }

    #[test]
    fn a_second_transaction_cannot_bypass_the_exclusive_lock() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let first = store.begin_transaction().expect("first transaction");

        let error = store
            .begin_transaction_with_timeout(Duration::from_millis(50))
            .expect_err("second transaction must not acquire the held lock");
        assert!(error.to_string().contains("timed out"));

        drop(first);
        store
            .begin_transaction_with_timeout(Duration::from_millis(50))
            .expect("dropping the first transaction releases the lock");
    }

    #[test]
    #[cfg(unix)]
    fn unix_permissions_are_repaired_and_created_securely() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().expect("temp dir");
        let root = tmp.path();
        fs::set_permissions(root, fs::Permissions::from_mode(0o755)).expect("loosen root");

        let store = test_store(&tmp);
        let root_perms = fs::metadata(root).expect("root meta").permissions();
        assert_eq!(root_perms.mode() & 0o777, 0o700);

        fs::write(store.lock_path(), b"").expect("create permissive lock file");
        fs::set_permissions(store.lock_path(), fs::Permissions::from_mode(0o666))
            .expect("loosen lock file");

        let mut tx = store.begin_transaction().expect("tx");
        tx.allocate_handle().expect("h");
        tx.commit().expect("commit");

        let reg_perms = fs::metadata(store.registry_path())
            .expect("reg meta")
            .permissions();
        assert_eq!(reg_perms.mode() & 0o777, 0o600);

        let lock_perms = fs::metadata(store.lock_path())
            .expect("lock meta")
            .permissions();
        assert_eq!(lock_perms.mode() & 0o777, 0o600);
    }

    #[test]
    fn explicit_test_root_must_be_absolute_and_a_directory() {
        assert!(RegistryStore::for_test(PathBuf::new()).is_err());
        assert!(RegistryStore::for_test(PathBuf::from("relative")).is_err());

        let tmp = TempDir::new().expect("temp dir");
        let file = tmp.path().join("not-a-directory");
        fs::write(&file, b"file").expect("write file");
        assert!(RegistryStore::for_test(file).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn explicit_test_root_rejects_a_final_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().expect("temp dir");
        let target = tmp.path().join("target");
        fs::create_dir(&target).expect("target directory");
        let link = tmp.path().join("registry-link");
        symlink(&target, &link).expect("directory symlink");
        assert!(RegistryStore::for_test(link).is_err());
    }
}
