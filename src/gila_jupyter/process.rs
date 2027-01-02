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
use super::registry::*;
use super::serde_compat::*;
use super::server::*;
#[cfg(windows)]
use super::windows::*;

/// Platform-neutral environment required to locate and render Jupyter.  The
/// child starts from `env_clear`; proxy variables, `PYTHON*`, and every
/// Gila/Newt/operator secret therefore remain absent.
pub(crate) const COMMON_CHILD_ENV_ALLOWLIST: &[&str] =
    &["PATH", "HOME", "USER", "LANG", "LC_ALL", "LC_CTYPE", "TERM"];

/// Windows needs its OS/profile/temp roots for WinSock and normal application
/// discovery after `env_clear`.  `PATHEXT` is required for resolving the
/// `jupyter` launcher. `COMSPEC` is deliberately omitted: Gila never invokes a
/// command shell for Jupyter startup.
#[cfg(windows)]
pub(crate) const WINDOWS_CHILD_ENV_ALLOWLIST: &[&str] = &[
    "SYSTEMROOT",
    "WINDIR",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "TEMP",
    "TMP",
    "APPDATA",
    "LOCALAPPDATA",
    "PATHEXT",
];

pub(crate) fn copy_safe_child_environment(command: &mut Command) {
    for key in COMMON_CHILD_ENV_ALLOWLIST {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    #[cfg(windows)]
    for key in WINDOWS_CHILD_ENV_ALLOWLIST {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
}

// ---- Registry Store (B1a) -----------------------------------------------

// ---- Durable Logs & Process Management (B2a) ----------------------------

pub type OwnedChild = Box<dyn process_wrap::std::ChildWrapper>;

#[cfg(unix)]
// `process-wrap` exposes `killpg(2)` failures as `io::Error`; ESRCH is the
// platform errno indicating that the process group no longer exists.
pub(crate) const ESRCH_RAW_OS_ERROR: i32 = 3;

pub(crate) fn process_tree_already_exited(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(ESRCH_RAW_OS_ERROR)
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

pub(crate) fn transient_process_cleanup_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

pub(crate) const PROCESS_CLEANUP_ATTEMPTS: usize = 3;
pub(crate) const PROCESS_CLEANUP_RETRY_DELAY: Duration = Duration::from_millis(20);

/// Spawn a child in an explicitly managed process group (Unix) or job object
/// (Windows). The selected wrappers do not kill on drop/handle close; callers
/// must retain the returned ownership and explicitly terminate it when needed.
pub fn spawn_owned(command: Command) -> io::Result<OwnedChild> {
    #[cfg(windows)]
    windows_private::prevent_ambient_stdio_inheritance()?;

    let mut command = process_wrap::std::CommandWrap::from(command);

    #[cfg(unix)]
    command.wrap(process_wrap::std::ProcessGroup::leader());

    #[cfg(windows)]
    command.wrap(process_wrap::std::JobObject);

    #[cfg(not(any(unix, windows)))]
    return Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "owned process trees require a Unix process group or Windows job object",
    ));

    #[cfg(any(unix, windows))]
    command.spawn()
}

#[derive(Debug)]
pub struct StartupGuard {
    child: Option<OwnedChild>,
    termination_dispatched: bool,
}

impl StartupGuard {
    /// Spawn and arm in one operation so there is no unguarded post-spawn gap.
    pub fn spawn(command: Command) -> io::Result<Self> {
        spawn_owned(command).map(Self::armed)
    }

    pub fn armed(child: OwnedChild) -> Self {
        Self {
            child: Some(child),
            termination_dispatched: false,
        }
    }

    pub fn id(&self) -> u32 {
        self.child
            .as_ref()
            .expect("child always present until disarmed")
            .id()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let child = self
            .child
            .as_mut()
            .expect("child always present until disarmed");
        // The job's own `try_wait` uses up one of its messages, and its `wait`
        // blocks until there is one. Enough polls would leave `rollback`
        // waiting forever, so ask the process itself.
        #[cfg(windows)]
        let child = child.inner_mut();
        child.try_wait()
    }

    pub fn into_child(mut self) -> OwnedChild {
        self.child
            .take()
            .expect("child always present until disarmed")
    }

    pub fn disarm(self) -> OwnedChild {
        self.into_child()
    }

    /// Terminate and reap the complete owned process tree.
    ///
    /// Termination dispatches through the outer `ProcessGroupChild` /
    /// `JobObjectChild`, and the subsequent wait observes the complete tree
    /// exiting. Unix `ESRCH` means that tree has already exited, so it proceeds
    /// directly to reaping. Transient dispatch errors receive bounded retries;
    /// all failures retain the exact owned child so `Drop` can make one final
    /// cleanup attempt instead of losing the only process-tree handle.
    pub fn rollback(mut self) -> io::Result<()> {
        self.terminate_and_wait()
    }

    fn terminate_and_wait(&mut self) -> io::Result<()> {
        if self.child.is_none() {
            return Ok(());
        }
        if !self.termination_dispatched {
            let child = self.child.as_mut().expect("checked child presence");
            let mut attempt = 0usize;
            loop {
                attempt += 1;
                match child.start_kill() {
                    Ok(()) => break,
                    Err(error) if process_tree_already_exited(&error) => break,
                    Err(error)
                        if transient_process_cleanup_error(&error)
                            && attempt < PROCESS_CLEANUP_ATTEMPTS =>
                    {
                        thread::sleep(PROCESS_CLEANUP_RETRY_DELAY);
                    }
                    Err(error) => return Err(error),
                }
            }
            self.termination_dispatched = true;
        }
        self.child
            .as_mut()
            .expect("checked child presence")
            .wait()?;
        self.child.take();
        Ok(())
    }
}

impl Drop for StartupGuard {
    fn drop(&mut self) {
        // Explicit post-spawn error paths call `rollback` so cleanup errors can
        // be returned to the caller. Drop remains only the last-resort safety
        // net for unwind / early-return paths that cannot report another error.
        if let Err(error) = self.terminate_and_wait() {
            eprintln!(
                "warning: final Jupyter process-tree cleanup retry failed; operator cleanup may be required: {error}"
            );
        }
    }
}

/// Maximum operator-visible diagnostic text returned from a failed start.
pub const LOG_DIAGNOSTIC_TAIL_CAP: usize = 8 * 1024;
/// Authentication values are bounded before any hashing, artifact creation, or
/// process spawn. A fully percent-encoded representation is at most three
/// bytes per input byte, so this also gives the log redactor a finite overlap.
pub(crate) const AUTH_SECRET_INPUT_CAP: usize = 4 * 1024;
pub(crate) const LOG_REDACTION_OVERLAP_CAP: usize = AUTH_SECRET_INPUT_CAP * 3;
/// Retain enough bytes before the visible tail to recognize a maximum-sized
/// secret that straddles the final 8 KiB boundary. Redaction happens before the
/// visible tail is truncated.
pub(crate) const LOG_DIAGNOSTIC_RETAIN_CAP: usize =
    LOG_DIAGNOSTIC_TAIL_CAP + LOG_REDACTION_OVERLAP_CAP;
pub const LOG_PARTIAL_LINE_CAP: usize = 8 * 1024;
pub(crate) const START_LOG_CREATE_ATTEMPTS: usize = 16;
pub(crate) const LOG_SCAN_CHUNK_SIZE: usize = 4 * 1024;
/// One readiness poll cannot be monopolized by a noisy child. Together these
/// caps bound both file work and the returned `Vec<String>` allocation.
pub(crate) const LOG_SCAN_POLL_BYTE_CAP: usize = 64 * 1024;
pub(crate) const LOG_SCAN_POLL_LINE_CAP: usize = 1_024;
pub(crate) const TRUNCATED_LOG_LINE_PREFIX: &str = "[...truncated...] ";

struct DurableLog {
    logs_dir: PathBuf,
}

#[derive(Debug)]
pub struct LogHandles {
    pub stdout_append: fs::File,
    pub stderr_append: fs::File,
    pub read_handle: fs::File,
    pub log_path: String,
}

impl DurableLog {
    pub(crate) fn new(store: &RegistryStore) -> Result<Self> {
        // Revalidate the root at point of use; the store never exposes it to
        // callers, and the two new path components are each checked without
        // following a pre-existing final-component symlink.
        initialize_registry_root(&store.root)?;
        let jupyter_dir = store.root.join("jupyter");
        ensure_private_directory(&jupyter_dir, "jupyter log parent")?;
        let logs_dir = jupyter_dir.join("logs");
        ensure_private_directory(&logs_dir, "jupyter logs")?;

        Ok(Self { logs_dir })
    }

    fn create_handles(&self) -> Result<LogHandles> {
        for _ in 0..START_LOG_CREATE_ATTEMPTS {
            let name = random_start_log_name();
            let absolute_path = self.logs_dir.join(&name);
            let created_file = match create_secure_log(&absolute_path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("failed to create durable log {}", absolute_path.display())
                    });
                }
            };
            let created_metadata = created_file
                .metadata()
                .context("failed to inspect newly created durable log")?;

            let stdout_append = open_existing_log(
                &absolute_path,
                &created_metadata,
                &created_file,
                ExistingLogAccess::Append,
            )
            .context("failed to open independent durable stdout log handle")?;
            let stderr_append = open_existing_log(
                &absolute_path,
                &created_metadata,
                &created_file,
                ExistingLogAccess::Append,
            )
            .context("failed to open independent durable stderr log handle")?;
            let read_handle = open_existing_log(
                &absolute_path,
                &created_metadata,
                &created_file,
                ExistingLogAccess::Read,
            )
            .context("failed to open independent durable log read handle")?;
            drop(created_file);

            return Ok(LogHandles {
                stdout_append,
                stderr_append,
                read_handle,
                log_path: format!("jupyter/logs/{name}"),
            });
        }

        anyhow::bail!(
            "failed to allocate a unique durable start log after {START_LOG_CREATE_ATTEMPTS} attempts"
        )
    }
}

impl RegistryStore {
    /// Create the durable log handles for one server-start attempt without
    /// exposing the trusted registry root to callers.
    pub fn create_start_log(&self) -> Result<LogHandles> {
        DurableLog::new(self)?.create_handles()
    }
}

pub(crate) fn ensure_private_directory(path: &Path, description: &str) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            anyhow::bail!("{description} directory must not be a symlink")
        }
        Ok(metadata) if !metadata.is_dir() => {
            anyhow::bail!("{description} path must be a directory")
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match create_private_directory(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "failed to create {description} directory {}",
                            path.display()
                        )
                    });
                }
            }
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to inspect {description} directory {}",
                    path.display()
                )
            });
        }
    }

    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("failed to re-inspect {description} directory"))?;
    if metadata.file_type().is_symlink() {
        anyhow::bail!("{description} directory must not be a symlink");
    }
    if !metadata.is_dir() {
        anyhow::bail!("{description} path must be a directory");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).with_context(|| {
            format!(
                "failed to repair {description} directory permissions on {}",
                path.display()
            )
        })?;
    }

    #[cfg(windows)]
    {
        windows_private::enforce_private_path(path, true).with_context(|| {
            format!(
                "failed to enforce private Windows ACL on {description} directory {}",
                path.display()
            )
        })?;
    }

    Ok(())
}

pub(crate) fn create_private_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;

        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700).create(path)
    }

    #[cfg(windows)]
    {
        windows_private::create_private_directory(path)
    }

    #[cfg(all(not(unix), not(windows)))]
    fs::create_dir(path)
}

pub(crate) fn random_start_log_name() -> String {
    use rand::RngCore;

    let mut random_bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut random_bytes);
    format!("start-{:032x}.log", u128::from_be_bytes(random_bytes))
}

pub(crate) fn create_secure_log(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    let file = options.open(path)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }

    #[cfg(windows)]
    {
        let secured = windows_private::enforce_private_path(path, false)?;
        validate_windows_file_identity(&file, &secured)?;
    }

    Ok(file)
}

#[derive(Clone, Copy)]
pub(crate) enum ExistingLogAccess {
    Append,
    Read,
}

pub(crate) fn open_existing_log(
    path: &Path,
    created_metadata: &fs::Metadata,
    created_file: &fs::File,
    access: ExistingLogAccess,
) -> io::Result<fs::File> {
    validate_log_path(path, created_metadata)?;

    let mut options = fs::OpenOptions::new();
    match access {
        ExistingLogAccess::Append => {
            options.write(true).append(true);
        }
        ExistingLogAccess::Read => {
            options.read(true);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    validate_opened_log(path, created_metadata, created_file, &file)?;
    Ok(file)
}

pub(crate) fn validate_log_path(path: &Path, created_metadata: &fs::Metadata) -> io::Result<()> {
    let path_metadata = fs::symlink_metadata(path)?;
    if path_metadata.file_type().is_symlink() || !path_metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "durable log path is not a regular non-symlink file",
        ));
    }

    validate_log_identity(created_metadata, &path_metadata)
}

pub(crate) fn validate_opened_log(
    path: &Path,
    created_metadata: &fs::Metadata,
    created_file: &fs::File,
    file: &fs::File,
) -> io::Result<()> {
    #[cfg(not(windows))]
    let _ = created_file;
    let opened_metadata = file.metadata()?;
    if !opened_metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "opened durable log handle is not a regular file",
        ));
    }
    validate_log_identity(created_metadata, &opened_metadata)?;

    #[cfg(windows)]
    {
        windows_private::reject_reparse_or_wrong_type(file, false)?;
        validate_windows_file_identity(created_file, file)?;
        let final_handle = windows_private::open_path_for_security(path, false)?;
        validate_windows_file_identity(created_file, &final_handle)?;
    }

    // A final path check catches replacement between the pre-open inspection
    // and open. On Unix, inode/device equality also proves the opened handle is
    // the exact create_new file rather than a followed replacement symlink.
    validate_log_path(path, created_metadata)
}

#[cfg(windows)]
pub(crate) fn validate_windows_file_identity(
    expected: &fs::File,
    candidate: &fs::File,
) -> io::Result<()> {
    if windows_private::file_identity(expected)? != windows_private::file_identity(candidate)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file was replaced while opening independent handles",
        ));
    }
    Ok(())
}

pub(crate) fn validate_open_file_identity(
    expected: &fs::File,
    candidate: &fs::File,
) -> io::Result<()> {
    validate_file_identity(&expected.metadata()?, &candidate.metadata()?)?;
    #[cfg(windows)]
    validate_windows_file_identity(expected, candidate)?;
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct OwnedFileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(windows)]
    windows: windows_private::FileIdentity,
}

#[cfg(unix)]
pub(crate) fn owned_file_identity(file: &fs::File) -> io::Result<OwnedFileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    Ok(OwnedFileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

#[cfg(windows)]
pub(crate) fn owned_file_identity(file: &fs::File) -> io::Result<OwnedFileIdentity> {
    Ok(OwnedFileIdentity {
        windows: windows_private::file_identity(file)?,
    })
}

#[cfg(all(not(unix), not(windows)))]
pub(crate) fn owned_file_identity(_file: &fs::File) -> io::Result<OwnedFileIdentity> {
    Ok(OwnedFileIdentity {})
}

pub(crate) fn validate_owned_file_identity(
    expected: &OwnedFileIdentity,
    candidate: &fs::File,
) -> io::Result<()> {
    if *expected != owned_file_identity(candidate)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file is not the retained created object",
        ));
    }
    Ok(())
}

pub(crate) fn validate_log_identity(
    created_metadata: &fs::Metadata,
    candidate_metadata: &fs::Metadata,
) -> io::Result<()> {
    validate_file_identity(created_metadata, candidate_metadata)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        if candidate_metadata.permissions().mode() & 0o777 != 0o600 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "durable log permissions changed while opening handles",
            ));
        }
    }

    #[cfg(not(unix))]
    let _ = (created_metadata, candidate_metadata);

    Ok(())
}

pub(crate) fn validate_file_identity(
    expected_metadata: &fs::Metadata,
    candidate_metadata: &fs::Metadata,
) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        if expected_metadata.dev() != candidate_metadata.dev()
            || expected_metadata.ino() != candidate_metadata.ino()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "file was replaced while opening independent handles",
            ));
        }
    }

    #[cfg(not(unix))]
    let _ = (expected_metadata, candidate_metadata);

    Ok(())
}

#[derive(Debug)]
pub struct IncrementalLogScanner {
    file: fs::File,
    offset: u64,
    partial_line: Vec<u8>,
    partial_line_truncated: bool,
    diagnostic_tail: Vec<u8>,
}

impl IncrementalLogScanner {
    pub fn new(file: fs::File) -> Self {
        Self {
            file,
            offset: 0,
            partial_line: Vec::new(),
            partial_line_truncated: false,
            diagnostic_tail: Vec::new(),
        }
    }

    /// Read only bytes appended since the prior poll and return newly completed
    /// lines. A shrink is treated as a truncation and starts a fresh stream.
    pub fn poll_lines(&mut self) -> io::Result<Vec<String>> {
        let file_len = self.file.metadata()?.len();
        if file_len < self.offset {
            self.offset = 0;
            self.partial_line.clear();
            self.partial_line_truncated = false;
            self.diagnostic_tail.clear();
        }

        self.file.seek(SeekFrom::Start(self.offset))?;
        let mut bytes_available = file_len.saturating_sub(self.offset);
        let mut bytes_processed = 0usize;
        let mut chunk = [0u8; LOG_SCAN_CHUNK_SIZE];
        let mut lines = Vec::new();
        while bytes_available != 0
            && bytes_processed < LOG_SCAN_POLL_BYTE_CAP
            && lines.len() < LOG_SCAN_POLL_LINE_CAP
        {
            let poll_remaining = LOG_SCAN_POLL_BYTE_CAP - bytes_processed;
            let read_size = usize::try_from(
                bytes_available.min(LOG_SCAN_CHUNK_SIZE.min(poll_remaining) as u64),
            )
            .unwrap_or(LOG_SCAN_CHUNK_SIZE.min(poll_remaining));
            let bytes_read = self.file.read(&mut chunk[..read_size])?;
            if bytes_read == 0 {
                break;
            }

            let appended = &chunk[..bytes_read];
            let consumed =
                self.consume_appended_bytes(appended, &mut lines, LOG_SCAN_POLL_LINE_CAP);
            self.retain_diagnostic_tail(&appended[..consumed]);
            self.offset = self
                .offset
                .saturating_add(u64::try_from(consumed).unwrap_or(u64::MAX));
            bytes_available = bytes_available.saturating_sub(consumed as u64);
            bytes_processed = bytes_processed.saturating_add(consumed);
            if consumed < bytes_read {
                break;
            }
        }

        Ok(lines)
    }

    pub fn diagnostic_tail(&self) -> &[u8] {
        &self.diagnostic_tail
    }

    fn consume_appended_bytes(
        &mut self,
        appended: &[u8],
        lines: &mut Vec<String>,
        line_budget: usize,
    ) -> usize {
        let mut start = 0;
        for (index, byte) in appended.iter().enumerate() {
            if *byte != b'\n' {
                continue;
            }

            self.retain_partial_suffix(&appended[start..index]);
            let mut line = &self.partial_line[..];
            if line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            let line = String::from_utf8_lossy(line);
            if self.partial_line_truncated {
                lines.push(format!("{TRUNCATED_LOG_LINE_PREFIX}{line}"));
            } else {
                lines.push(line.into_owned());
            }
            self.partial_line.clear();
            self.partial_line_truncated = false;
            start = index + 1;
            if lines.len() >= line_budget {
                return start;
            }
        }

        self.retain_partial_suffix(&appended[start..]);
        appended.len()
    }

    fn retain_partial_suffix(&mut self, appended: &[u8]) {
        if appended.len() >= LOG_PARTIAL_LINE_CAP {
            self.partial_line.clear();
            self.partial_line
                .extend_from_slice(&appended[appended.len() - LOG_PARTIAL_LINE_CAP..]);
            self.partial_line_truncated = true;
            return;
        }

        let overflow = self
            .partial_line
            .len()
            .saturating_add(appended.len())
            .saturating_sub(LOG_PARTIAL_LINE_CAP);
        if overflow != 0 {
            self.partial_line.drain(..overflow);
            self.partial_line_truncated = true;
        }
        self.partial_line.extend_from_slice(appended);
    }

    fn retain_diagnostic_tail(&mut self, appended: &[u8]) {
        if appended.len() >= LOG_DIAGNOSTIC_RETAIN_CAP {
            self.diagnostic_tail.clear();
            self.diagnostic_tail
                .extend_from_slice(&appended[appended.len() - LOG_DIAGNOSTIC_RETAIN_CAP..]);
            return;
        }

        let overflow = self
            .diagnostic_tail
            .len()
            .saturating_add(appended.len())
            .saturating_sub(LOG_DIAGNOSTIC_RETAIN_CAP);
        if overflow != 0 {
            self.diagnostic_tail.drain(..overflow);
        }
        self.diagnostic_tail.extend_from_slice(appended);
    }
}

#[cfg(test)]
mod durable_log_tests {
    use super::*;
    use tempfile::TempDir;

    fn test_store(tmp: &TempDir) -> RegistryStore {
        RegistryStore::for_test(tmp.path().join("registry")).expect("test registry")
    }

    fn absolute_log_path(store: &RegistryStore, handles: &LogHandles) -> PathBuf {
        store.root.join(Path::new(&handles.log_path))
    }

    #[test]
    fn start_log_names_are_unique_lowercase_hex() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let first = store.create_start_log().expect("first log");
        let second = store.create_start_log().expect("second log");

        assert_ne!(first.log_path, second.log_path);
        for handles in [&first, &second] {
            let id = handles
                .log_path
                .strip_prefix("jupyter/logs/start-")
                .and_then(|value| value.strip_suffix(".log"))
                .expect("trusted relative start-log path");
            assert_eq!(id.len(), 32);
            assert!(id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)));
            assert!(absolute_log_path(&store, handles).is_file());
        }
    }

    #[test]
    #[cfg(unix)]
    fn symlink_components_are_rejected() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().expect("temp dir");
        let first_store = test_store(&tmp);
        let target = tmp.path().join("symlink-target");
        fs::create_dir(&target).expect("symlink target");
        symlink(&target, first_store.root.join("jupyter")).expect("jupyter symlink");
        assert!(first_store.create_start_log().is_err());

        let second_root = tmp.path().join("second-registry");
        let second_store = RegistryStore::for_test(second_root.clone()).expect("second registry");
        fs::create_dir(second_root.join("jupyter")).expect("jupyter directory");
        symlink(&target, second_root.join("jupyter/logs")).expect("logs symlink");
        assert!(second_store.create_start_log().is_err());
    }

    #[test]
    fn non_directory_components_are_rejected() {
        let tmp = TempDir::new().expect("temp dir");
        let first_store = test_store(&tmp);
        fs::write(first_store.root.join("jupyter"), b"not a directory").expect("jupyter file");
        assert!(first_store.create_start_log().is_err());

        let second_root = tmp.path().join("second-registry");
        let second_store = RegistryStore::for_test(second_root.clone()).expect("second registry");
        fs::create_dir(second_root.join("jupyter")).expect("jupyter directory");
        fs::write(second_root.join("jupyter/logs"), b"not a directory").expect("logs file");
        assert!(second_store.create_start_log().is_err());
    }

    #[test]
    #[cfg(unix)]
    fn unix_directories_and_logs_have_private_modes() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let handles = store.create_start_log().expect("start log");
        let directories = [store.root.join("jupyter"), store.root.join("jupyter/logs")];
        for directory in &directories {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o755))
                .expect("loosen directory mode");
        }
        store.create_start_log().expect("repair directory modes");

        for directory in directories {
            let mode = fs::metadata(directory)
                .expect("directory metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }

        let mode = fs::metadata(absolute_log_path(&store, &handles))
            .expect("log metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    #[cfg(windows)]
    fn windows_registry_log_and_instance_artifacts_have_exact_private_acls() {
        fn assert_private(path: &Path, is_directory: bool) {
            let handle = windows_private::open_path_for_security(path, is_directory)
                .unwrap_or_else(|error| panic!("open {}: {error}", path.display()));
            windows_private::validate_private_handle(&handle, is_directory)
                .unwrap_or_else(|error| panic!("private ACL {}: {error}", path.display()));
        }

        let tmp = TempDir::new().expect("temp dir");
        // This root is created with ordinary inherited permissions first.  The
        // store must tighten a caller-supplied GILA_HOME instead of trusting
        // the user-profile ACL it inherited.
        let root = tmp.path().join("custom-gila-home");
        fs::create_dir(&root).expect("permissive custom root");
        let store = RegistryStore::for_test(root.clone()).expect("repair custom root ACL");
        let mut transaction = store.begin_transaction().expect("registry transaction");
        transaction.allocate_handle().expect("dirty registry");
        transaction.commit().expect("atomic registry commit");
        let handles = store.create_start_log().expect("durable log");

        for directory in [
            root.clone(),
            root.join("jupyter"),
            root.join("jupyter/logs"),
        ] {
            assert_private(&directory, true);
        }
        for file in [
            root.join("servers.lock"),
            root.join("servers.json"),
            absolute_log_path(&store, &handles),
        ] {
            assert_private(&file, false);
        }

        let instance_id = [0xabu8; 16];
        let token = "windows-private-token";
        let base_path = instance_id_to_base_path(&instance_id);
        let artifacts =
            create_instance_artifacts(&store, &instance_id, token, &base_path, Some("hash"))
                .expect("instance artifacts");
        for directory in [&artifacts.instance_dir, &artifacts.runtime_dir] {
            assert_private(directory, true);
        }
        for file in [
            &artifacts.token_file,
            &artifacts.config_file,
            &artifacts.instance_dir.join(INSTANCE_OWNER_MARKER_NAME),
        ] {
            assert_private(file, false);
        }

        let runtime_file = artifacts.runtime_dir.join("jpserver-123.json");
        fs::write(
            &runtime_file,
            serde_json::json!({
                "base_url": base_path.clone(),
                "pid": 123,
                "port": 32123,
                "token": token,
                "url": format!("http://127.0.0.1:32123{base_path}"),
            })
            .to_string(),
        )
        .expect("runtime metadata");
        assert!(matches!(
            discover_runtime_endpoint(
                &artifacts.runtime_dir,
                token,
                &base_path,
                "127.0.0.1".parse().unwrap(),
            )
            .expect("runtime discovery"),
            RuntimeDiscovery::Ready(_, 123)
        ));
        assert_private(&runtime_file, false);
        artifacts.cleanup_all().expect("artifact cleanup");
    }

    /// Regression for #116: each start secured the shared directories again, and
    /// Windows passes a directory's ACL on to its children. That could undo the
    /// owner of a file another start was securing at that moment. The handle here
    /// can't change permissions, so any attempt to secure again fails.
    #[test]
    #[cfg(windows)]
    fn windows_leaves_an_already_private_directory_untouched() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

        let tmp = TempDir::new().expect("temp dir");
        let logs = tmp.path().join("logs");
        let read_only = || {
            fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(&logs)
                .expect("open directory")
        };

        fs::create_dir(&logs).expect("create directory");
        windows_private::enforce_private_handle(&read_only(), true)
            .expect_err("control: securing a directory needs a handle that can change it");

        ensure_private_directory(&logs, "logs").expect("secure directory");
        windows_private::enforce_private_handle(&read_only(), true)
            .expect("an already private directory needs no change");
    }

    #[test]
    #[cfg(windows)]
    fn windows_file_identity_rejects_replacement_and_reparse_points() {
        use std::os::windows::fs::symlink_file;

        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let logs = store.root.join("jupyter/logs");
        ensure_private_directory(&store.root.join("jupyter"), "jupyter").unwrap();
        ensure_private_directory(&logs, "logs").unwrap();

        let path = logs.join("identity.log");
        let original = create_secure_log(&path).expect("original log");
        let original_metadata = original.metadata().expect("original metadata");
        let moved = logs.join("identity-moved.log");
        fs::rename(&path, &moved).expect("rename live log");
        let replacement = create_secure_log(&path).expect("replacement log");
        assert!(open_existing_log(
            &path,
            &original_metadata,
            &original,
            ExistingLogAccess::Read,
        )
        .is_err());
        assert!(validate_windows_file_identity(&original, &replacement).is_err());

        let link = logs.join("runtime-link.json");
        match symlink_file(&moved, &link) {
            Ok(()) => assert!(windows_private::open_path_for_security(&link, false).is_err()),
            Err(error) if error.raw_os_error() == Some(1314) => {
                // Creating symlinks requires Developer Mode or SeCreateSymbolicLinkPrivilege.
            }
            Err(error) => panic!("unexpected symlink creation error: {error}"),
        }
    }

    #[test]
    fn scanner_reads_appends_from_independent_file_descriptions() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let mut handles = store.create_start_log().expect("start log");

        let stderr_offset = handles
            .stderr_append
            .stream_position()
            .expect("stderr position");
        let reader_offset = handles
            .read_handle
            .stream_position()
            .expect("reader position");

        handles
            .stdout_append
            .write_all(b"stdout\n")
            .expect("stdout write");
        assert_eq!(
            handles
                .stderr_append
                .stream_position()
                .expect("stderr position after stdout write"),
            stderr_offset,
            "stdout writes must not move stderr's independent file offset"
        );
        assert_eq!(
            handles
                .read_handle
                .stream_position()
                .expect("reader position after stdout write"),
            reader_offset,
            "stdout writes must not move the scanner's independent file offset"
        );
        handles
            .stderr_append
            .write_all(b"stderr\n")
            .expect("stderr write");
        assert_eq!(
            handles
                .read_handle
                .stream_position()
                .expect("reader position after stderr write"),
            reader_offset,
            "stderr writes must not move the scanner's independent file offset"
        );

        let mut scanner = IncrementalLogScanner::new(handles.read_handle);
        assert_eq!(scanner.poll_lines().expect("scan"), ["stdout", "stderr"]);

        handles
            .stdout_append
            .write_all(b"later\n")
            .expect("later append");
        assert_eq!(scanner.poll_lines().expect("later scan"), ["later"]);
    }

    #[test]
    fn scanner_preserves_partial_lines_across_polls() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let mut handles = store.create_start_log().expect("start log");

        handles
            .stdout_append
            .write_all(b"first\npar")
            .expect("first append");
        let mut scanner = IncrementalLogScanner::new(handles.read_handle);
        assert_eq!(scanner.poll_lines().expect("first poll"), ["first"]);
        assert!(scanner.poll_lines().expect("unchanged poll").is_empty());

        handles
            .stderr_append
            .write_all(b"tial\r\nlast")
            .expect("second append");
        assert_eq!(scanner.poll_lines().expect("second poll"), ["partial"]);

        handles
            .stdout_append
            .write_all(b"\n")
            .expect("final append");
        assert_eq!(scanner.poll_lines().expect("final poll"), ["last"]);
    }

    #[test]
    fn scanner_many_short_lines_is_bounded_per_poll_without_losing_progress() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let mut handles = store.create_start_log().expect("start log");
        let line_count = LOG_SCAN_POLL_LINE_CAP * 5 + 17;
        for _ in 0..line_count {
            handles.stdout_append.write_all(b"x\n").expect("line");
        }

        let mut scanner = IncrementalLogScanner::new(handles.read_handle);
        let mut observed = 0usize;
        let mut polls = 0usize;
        while observed < line_count {
            let lines = scanner.poll_lines().expect("bounded scan");
            assert!(!lines.is_empty(), "scanner stopped making progress");
            assert!(lines.len() <= LOG_SCAN_POLL_LINE_CAP);
            assert!(lines.iter().all(|line| line == "x"));
            observed += lines.len();
            polls += 1;
        }
        assert_eq!(observed, line_count);
        assert!(polls > 1, "line cap was not exercised");
        assert!(scanner.poll_lines().expect("drained scan").is_empty());
        assert!(scanner.diagnostic_tail().len() <= LOG_DIAGNOSTIC_RETAIN_CAP);
    }

    #[test]
    fn scanner_unterminated_bytes_are_bounded_per_poll_without_losing_progress() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let mut handles = store.create_start_log().expect("start log");
        let bytes = vec![b'z'; LOG_SCAN_POLL_BYTE_CAP * 2 + 17];
        handles
            .stdout_append
            .write_all(&bytes)
            .expect("noisy append");

        let mut scanner = IncrementalLogScanner::new(handles.read_handle);
        assert!(scanner.poll_lines().expect("first bounded poll").is_empty());
        assert_eq!(scanner.offset, LOG_SCAN_POLL_BYTE_CAP as u64);
        assert!(scanner
            .poll_lines()
            .expect("second bounded poll")
            .is_empty());
        assert_eq!(scanner.offset, (LOG_SCAN_POLL_BYTE_CAP * 2) as u64);
        assert!(scanner.poll_lines().expect("final bounded poll").is_empty());
        assert_eq!(scanner.offset, bytes.len() as u64);
        assert!(scanner.poll_lines().expect("drained poll").is_empty());
        assert_eq!(scanner.partial_line.len(), LOG_PARTIAL_LINE_CAP);
        assert!(scanner.partial_line.iter().all(|byte| *byte == b'z'));
    }

    #[test]
    fn scanner_tail_is_bounded_and_truncation_resets_state() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let mut handles = store.create_start_log().expect("start log");
        let absolute_path = absolute_log_path(&store, &handles);
        let oversized = vec![b'x'; LOG_DIAGNOSTIC_RETAIN_CAP + 257];

        handles
            .stdout_append
            .write_all(&oversized)
            .expect("oversized append");
        let mut scanner = IncrementalLogScanner::new(handles.read_handle);
        assert!(scanner.poll_lines().expect("oversized poll").is_empty());
        assert_eq!(scanner.diagnostic_tail().len(), LOG_DIAGNOSTIC_RETAIN_CAP);
        assert_eq!(
            scanner.diagnostic_tail(),
            &oversized[oversized.len() - LOG_DIAGNOSTIC_RETAIN_CAP..]
        );

        fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&absolute_path)
            .expect("open for truncate")
            .write_all(b"reset\n")
            .expect("write replacement");
        assert_eq!(scanner.poll_lines().expect("post-truncate poll"), ["reset"]);
        assert_eq!(scanner.diagnostic_tail(), b"reset\n");
    }

    #[test]
    fn scanner_partial_line_is_bounded_across_multiple_polls() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let mut handles = store.create_start_log().expect("start log");
        let first = vec![b'a'; LOG_PARTIAL_LINE_CAP - 7];
        let second = vec![b'b'; LOG_PARTIAL_LINE_CAP + 31];

        handles
            .stdout_append
            .write_all(&first)
            .expect("first unterminated append");
        let mut scanner = IncrementalLogScanner::new(handles.read_handle);
        assert!(scanner.poll_lines().expect("first poll").is_empty());
        assert_eq!(scanner.partial_line.len(), first.len());
        assert!(!scanner.partial_line_truncated);

        handles
            .stderr_append
            .write_all(&second)
            .expect("second unterminated append");
        assert!(scanner.poll_lines().expect("second poll").is_empty());
        assert_eq!(scanner.partial_line.len(), LOG_PARTIAL_LINE_CAP);
        assert!(scanner.partial_line_truncated);
        assert!(scanner.partial_line.iter().all(|byte| *byte == b'b'));
        assert_eq!(scanner.diagnostic_tail().len(), first.len() + second.len());

        handles
            .stdout_append
            .write_all(b"suffix")
            .expect("third unterminated append");
        assert!(scanner.poll_lines().expect("third poll").is_empty());
        assert_eq!(scanner.partial_line.len(), LOG_PARTIAL_LINE_CAP);
        assert!(scanner.partial_line.ends_with(b"suffix"));

        handles
            .stderr_append
            .write_all(b"\n")
            .expect("terminate oversized line");
        let lines = scanner.poll_lines().expect("terminating poll");
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with(TRUNCATED_LOG_LINE_PREFIX));
        assert!(lines[0].ends_with("suffix"));
        assert!(lines[0].len() <= TRUNCATED_LOG_LINE_PREFIX.len() + LOG_PARTIAL_LINE_CAP);
        assert!(scanner.partial_line.is_empty());
        assert!(!scanner.partial_line_truncated);
    }

    #[test]
    fn diagnostic_tail_redacts_fixed_raw_form_standard_and_hex_case_variants() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let mut handles = store.create_start_log().expect("start log");
        let secrets = ["tok en+/Az", "pass word+/By"];
        // This corpus is intentionally fixed rather than generated through the
        // helper under test. It covers raw, form '+', standard '%20', mixed
        // percent-hex case, and fully encoded representations.
        let variants = [
            "tok en+/Az",
            "tok+en%2B%2FAz",
            "tok%20en%2b%2fAz",
            "%74%6F%6b%20%65%6E%2B%2f%41%7a",
            "pass word+/By",
            "pass+word%2B%2FBy",
            "pass%20word%2b%2FBy",
            "%70%61%73%73%20%77%6f%72%64%2B%2f%42%79",
        ];
        let redactor = DiagnosticSecretRedactor::new(secrets);
        writeln!(
            handles.stdout_append,
            "safe-prefix {} safe-suffix",
            variants.join("\n")
        )
        .expect("write diagnostic variants");
        let mut scanner = IncrementalLogScanner::new(handles.read_handle);
        scanner.poll_lines().expect("scan diagnostics");
        let diagnostic = redacted_log_tail(&scanner, &redactor);
        assert!(diagnostic.contains("safe-prefix"));
        assert!(diagnostic.contains("safe-suffix"));
        assert!(diagnostic.contains("<redacted>"));
        for variant in variants {
            assert!(
                !diagnostic.contains(variant),
                "diagnostic leaked secret representation {variant:?}: {diagnostic:?}"
            );
        }
    }

    #[test]
    fn diagnostic_tail_redacts_secret_before_final_visible_tail_truncation() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let mut handles = store.create_start_log().expect("start log");
        let secret = "UNIQUE-BOUNDARY-LEFT+/%-UNIQUE-BOUNDARY-RIGHT";
        let split = secret.len() / 2;
        handles
            .stdout_append
            .write_all(secret.as_bytes())
            .expect("boundary secret");
        let suffix = vec![b'x'; LOG_DIAGNOSTIC_TAIL_CAP - (secret.len() - split)];
        handles.stdout_append.write_all(&suffix).expect("suffix");

        let mut scanner = IncrementalLogScanner::new(handles.read_handle);
        while scanner.offset < scanner.file.metadata().expect("log metadata").len() {
            scanner.poll_lines().expect("scan diagnostic");
        }
        let diagnostic = redacted_log_tail(&scanner, &DiagnosticSecretRedactor::new([secret]));
        assert!(diagnostic.len() <= LOG_DIAGNOSTIC_TAIL_CAP);
        assert!(diagnostic.contains("<redacted>"));
        assert!(!diagnostic.contains(&secret[..split]));
        assert!(!diagnostic.contains(&secret[split..]));
    }

    #[test]
    fn diagnostic_overlap_covers_fully_percent_encoded_boundary_secret() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let mut handles = store.create_start_log().expect("start log");
        let secret = "A+/%".repeat(32);
        let encoded = fully_percent_encoded_secret(&secret);
        assert_eq!(encoded.len(), secret.len() * 3);
        let split = encoded.len() / 2;
        handles
            .stdout_append
            .write_all(encoded.as_bytes())
            .expect("encoded secret");
        handles
            .stdout_append
            .write_all(&vec![
                b'y';
                LOG_DIAGNOSTIC_TAIL_CAP - (encoded.len() - split)
            ])
            .expect("suffix");

        let mut scanner = IncrementalLogScanner::new(handles.read_handle);
        scanner.poll_lines().expect("scan diagnostic");
        let diagnostic =
            redacted_log_tail(&scanner, &DiagnosticSecretRedactor::new([secret.as_str()]));
        assert!(diagnostic.contains("<redacted>"));
        assert!(!diagnostic.contains(&encoded[..split]));
        assert!(!diagnostic.contains(&encoded[split..]));
        assert!(diagnostic.len() <= LOG_DIAGNOSTIC_TAIL_CAP);
    }

    #[test]
    fn dense_percent_secret_redaction_is_single_pass_and_bounded() {
        let dense = "%".repeat(LOG_DIAGNOSTIC_RETAIN_CAP);
        let redacted = DiagnosticSecretRedactor::new(["%"]).redact(&dense);
        assert_eq!(redacted, "<redacted>");
    }

    #[test]
    fn redaction_shrinkage_never_pulls_overlap_bytes_into_visible_tail() {
        let tmp = TempDir::new().expect("temp dir");
        let store = test_store(&tmp);
        let mut handles = store.create_start_log().expect("start log");
        let overlap_secret = "B".repeat(4_096);
        let visible_secret = "A".repeat(4_096);
        handles
            .stdout_append
            .write_all(overlap_secret.as_bytes())
            .expect("overlap secret");
        for _ in 0..4 {
            handles
                .stdout_append
                .write_all(visible_secret.as_bytes())
                .expect("visible secret");
        }
        handles
            .stdout_append
            .write_all(&vec![b'x'; 2_048])
            .expect("visible suffix");

        let mut scanner = IncrementalLogScanner::new(handles.read_handle);
        while scanner.offset < scanner.file.metadata().expect("log metadata").len() {
            scanner.poll_lines().expect("scan diagnostic");
        }
        let redactor =
            DiagnosticSecretRedactor::new([overlap_secret.as_str(), visible_secret.as_str()]);
        let diagnostic = redacted_log_tail(&scanner, &redactor);
        assert!(!diagnostic.contains('A'));
        assert!(!diagnostic.contains('B'));
        assert!(diagnostic.ends_with(&"x".repeat(2_048)));
        assert!(diagnostic.len() <= LOG_DIAGNOSTIC_TAIL_CAP);
    }
}

#[cfg(test)]
mod startup_guard_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::process::Stdio;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Instant;
    use tempfile::TempDir;

    const FIXTURE_ROLE_ENV: &str = "GILA_B2A_FIXTURE_ROLE";
    const FIXTURE_MARKER_ENV: &str = "GILA_B2A_FIXTURE_MARKER";
    const FIXTURE_PLATFORM_ENV: &str = "GILA_B2A_FIXTURE_PLATFORM";

    #[derive(Debug, Clone, Copy)]
    enum InjectedTerminationFailure {
        Kind(io::ErrorKind),
        #[cfg(unix)]
        RawOs(i32),
    }

    #[derive(Debug)]
    struct FaultInjectingChild {
        termination_results: VecDeque<Option<InjectedTerminationFailure>>,
        wait_results: VecDeque<Option<io::ErrorKind>>,
        termination_calls: Arc<AtomicUsize>,
        wait_calls: Arc<AtomicUsize>,
    }

    impl process_wrap::std::ChildWrapper for FaultInjectingChild {
        fn inner(&self) -> &dyn process_wrap::std::ChildWrapper {
            self
        }

        fn inner_mut(&mut self) -> &mut dyn process_wrap::std::ChildWrapper {
            self
        }

        fn into_inner(self: Box<Self>) -> Box<dyn process_wrap::std::ChildWrapper> {
            self
        }

        fn start_kill(&mut self) -> io::Result<()> {
            self.termination_calls.fetch_add(1, Ordering::SeqCst);
            match self.termination_results.pop_front().flatten() {
                Some(InjectedTerminationFailure::Kind(kind)) => {
                    Err(io::Error::new(kind, "injected termination failure"))
                }
                #[cfg(unix)]
                Some(InjectedTerminationFailure::RawOs(code)) => {
                    Err(io::Error::from_raw_os_error(code))
                }
                None => Ok(()),
            }
        }

        fn wait(&mut self) -> io::Result<ExitStatus> {
            self.wait_calls.fetch_add(1, Ordering::SeqCst);
            match self.wait_results.pop_front().flatten() {
                Some(kind) => Err(io::Error::new(kind, "injected wait failure")),
                None => Ok(successful_exit_status()),
            }
        }
    }

    #[cfg(unix)]
    fn successful_exit_status() -> ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        ExitStatus::from_raw(0)
    }

    #[cfg(windows)]
    fn successful_exit_status() -> ExitStatus {
        use std::os::windows::process::ExitStatusExt;
        ExitStatus::from_raw(0)
    }

    fn fault_injecting_guard(
        termination_results: impl IntoIterator<Item = Option<InjectedTerminationFailure>>,
        wait_results: impl IntoIterator<Item = Option<io::ErrorKind>>,
    ) -> (StartupGuard, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let termination_calls = Arc::new(AtomicUsize::new(0));
        let wait_calls = Arc::new(AtomicUsize::new(0));
        let child = FaultInjectingChild {
            termination_results: termination_results.into_iter().collect(),
            wait_results: wait_results.into_iter().collect(),
            termination_calls: Arc::clone(&termination_calls),
            wait_calls: Arc::clone(&wait_calls),
        };
        (
            StartupGuard::armed(Box::new(child)),
            termination_calls,
            wait_calls,
        )
    }

    fn base_fixture_command(test_filter: &str, role: &str, marker: &Path) -> Command {
        let mut command = Command::new(std::env::current_exe().expect("current test executable"));
        command
            .arg(test_filter)
            .arg("--ignored")
            .arg("--test-threads=1")
            .env(FIXTURE_ROLE_ENV, role)
            .env(FIXTURE_MARKER_ENV, marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    #[cfg(unix)]
    fn fixture_command(test_filter: &str, role: &str, marker: &Path) -> Command {
        let mut command = base_fixture_command(test_filter, role, marker);
        command.env(FIXTURE_PLATFORM_ENV, "unix");
        command
    }

    #[cfg(windows)]
    fn fixture_command(test_filter: &str, role: &str, marker: &Path) -> Command {
        let mut command = base_fixture_command(test_filter, role, marker);
        command.env(FIXTURE_PLATFORM_ENV, "windows");
        command
    }

    fn assert_expected_fixture_platform() {
        #[cfg(unix)]
        assert_eq!(std::env::var(FIXTURE_PLATFORM_ENV).as_deref(), Ok("unix"));
        #[cfg(windows)]
        assert_eq!(
            std::env::var(FIXTURE_PLATFORM_ENV).as_deref(),
            Ok("windows")
        );
    }

    fn wait_for_marker(path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !path.is_file() {
            assert!(Instant::now() < deadline, "fixture did not become ready");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_listener(path: &Path) -> SocketAddr {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(contents) = fs::read_to_string(path) {
                if let Ok(address) = contents.parse() {
                    return address;
                }
            }
            assert!(
                Instant::now() < deadline,
                "descendant listener did not become ready"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "spawned as a process-management fixture"]
    fn long_lived_fixture() {
        if std::env::var(FIXTURE_ROLE_ENV).as_deref() != Ok("long-lived") {
            return;
        }
        assert_expected_fixture_platform();
        let marker = PathBuf::from(std::env::var_os(FIXTURE_MARKER_ENV).expect("marker path"));
        fs::write(marker, b"ready").expect("write ready marker");
        loop {
            thread::sleep(Duration::from_secs(60));
        }
    }

    #[test]
    #[ignore = "spawned as a process-management fixture"]
    fn descendant_parent_fixture() {
        if std::env::var(FIXTURE_ROLE_ENV).as_deref() != Ok("descendant-parent") {
            return;
        }
        assert_expected_fixture_platform();
        let marker = PathBuf::from(std::env::var_os(FIXTURE_MARKER_ENV).expect("marker path"));
        let mut descendant = fixture_command(
            "startup_guard_tests::descendant_listener_fixture",
            "descendant-listener",
            &marker,
        )
        .spawn()
        .expect("spawn descendant listener fixture");
        let _ = descendant.wait();
    }

    #[test]
    #[ignore = "spawned as a process-management fixture"]
    fn descendant_listener_fixture() {
        if std::env::var(FIXTURE_ROLE_ENV).as_deref() != Ok("descendant-listener") {
            return;
        }
        assert_expected_fixture_platform();
        let marker = PathBuf::from(std::env::var_os(FIXTURE_MARKER_ENV).expect("marker path"));
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind descendant listener");
        fs::write(
            marker,
            listener.local_addr().expect("listener address").to_string(),
        )
        .expect("write listener marker");
        for connection in listener.incoming() {
            drop(connection.expect("accept connection"));
        }
    }

    #[test]
    fn disarm_leaves_a_live_child_owned_by_the_caller() {
        let tmp = TempDir::new().expect("temp dir");
        let marker = tmp.path().join("ready");
        let command = fixture_command(
            "startup_guard_tests::long_lived_fixture",
            "long-lived",
            &marker,
        );
        let guard = StartupGuard::spawn(command).expect("spawn guarded child");
        wait_for_marker(&marker);

        let mut child = guard.disarm();
        assert!(
            child.try_wait().expect("check live child").is_none(),
            "disarming must not terminate the live child"
        );

        child.start_kill().expect("terminate disarmed child tree");
        let status = child.wait().expect("reap disarmed child");
        assert!(
            !status.success(),
            "fixture should exit by forced termination"
        );
        assert!(child.try_wait().expect("check reaped child").is_some());
    }

    /// A start polls many times before it gives up on a server that has exited.
    #[test]
    fn rollback_ends_however_often_the_child_was_polled() {
        let tmp = TempDir::new().expect("temp dir");
        // Without its role, the fixture returns at once.
        let command = fixture_command(
            "startup_guard_tests::long_lived_fixture",
            "exits",
            &tmp.path().join("unused"),
        );
        let mut guard = StartupGuard::spawn(command).expect("spawn guarded child");
        let deadline = Instant::now() + Duration::from_secs(30);
        while guard.try_wait().expect("poll child").is_none() {
            assert!(Instant::now() < deadline, "fixture did not exit");
            thread::sleep(Duration::from_millis(10));
        }
        for _ in 0..20 {
            assert!(guard.try_wait().expect("poll exited child").is_some());
        }

        let (done, rolled_back) = std::sync::mpsc::channel();
        thread::spawn(move || done.send(guard.rollback()));
        rolled_back
            .recv_timeout(Duration::from_secs(30))
            .expect("rollback must end")
            .expect("rollback an exited child");
    }

    #[test]
    fn rollback_retains_handle_and_drop_retries_after_termination_failure() {
        let (guard, termination_calls, wait_calls) = fault_injecting_guard(
            [
                Some(InjectedTerminationFailure::Kind(
                    io::ErrorKind::PermissionDenied,
                )),
                None,
            ],
            [None],
        );

        let error = guard.rollback().expect_err("termination must fail");

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(termination_calls.load(Ordering::SeqCst), 2);
        assert_eq!(wait_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn rollback_retries_transient_termination_then_reaps() {
        let (guard, termination_calls, wait_calls) = fault_injecting_guard(
            [
                Some(InjectedTerminationFailure::Kind(io::ErrorKind::WouldBlock)),
                None,
            ],
            [None],
        );

        guard.rollback().expect("transient retry must recover");

        assert_eq!(termination_calls.load(Ordering::SeqCst), 2);
        assert_eq!(wait_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn rollback_surfaces_persistent_termination_failure_after_final_drop_retry() {
        let (guard, termination_calls, wait_calls) = fault_injecting_guard(
            [
                Some(InjectedTerminationFailure::Kind(
                    io::ErrorKind::PermissionDenied,
                )),
                Some(InjectedTerminationFailure::Kind(
                    io::ErrorKind::PermissionDenied,
                )),
            ],
            std::iter::empty::<Option<io::ErrorKind>>(),
        );

        let error = guard.rollback().expect_err("persistent error must surface");

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(termination_calls.load(Ordering::SeqCst), 2);
        assert_eq!(wait_calls.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    #[test]
    fn rollback_reaps_after_unix_esrch_reports_an_already_exited_tree() {
        let (guard, termination_calls, wait_calls) = fault_injecting_guard(
            [
                Some(InjectedTerminationFailure::RawOs(ESRCH_RAW_OS_ERROR)),
                None,
            ],
            [Some(io::ErrorKind::BrokenPipe), None],
        );

        let error = guard
            .rollback()
            .expect_err("the injected reap failure must be surfaced");

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(termination_calls.load(Ordering::SeqCst), 1);
        assert_eq!(wait_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn rollback_surfaces_wait_failure_after_successful_termination() {
        let (guard, termination_calls, wait_calls) =
            fault_injecting_guard([None, None], [Some(io::ErrorKind::BrokenPipe), None]);

        let error = guard.rollback().expect_err("wait must fail");

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(termination_calls.load(Ordering::SeqCst), 1);
        assert_eq!(wait_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn dropping_guard_kills_and_reaps_the_descendant_process_tree() {
        let tmp = TempDir::new().expect("temp dir");
        let marker = tmp.path().join("listener-address");
        let command = fixture_command(
            "startup_guard_tests::descendant_parent_fixture",
            "descendant-parent",
            &marker,
        );
        let guard = StartupGuard::spawn(command).expect("spawn guarded process tree");
        let listener_address = wait_for_listener(&marker);
        TcpStream::connect_timeout(&listener_address, Duration::from_secs(1))
            .expect("descendant listener must be live before guard cleanup");

        drop(guard);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match TcpStream::connect_timeout(&listener_address, Duration::from_millis(100)) {
                Err(_) => break,
                Ok(connection) => drop(connection),
            }
            assert!(
                Instant::now() < deadline,
                "descendant listener survived process-tree cleanup"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

// ---- notebook execution -------------------------------------------------
