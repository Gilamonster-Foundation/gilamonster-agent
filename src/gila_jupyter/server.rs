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
use super::registry::*;
use super::serde_compat::*;
#[cfg(windows)]
use super::windows::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JupyterServerParams {
    /// Working directory for the server (default: current directory)
    pub working_dir: Option<String>,
    /// Port to run the server on (default: 8888)
    pub port: Option<u16>,
    /// Bind address. Defaults to `127.0.0.1`. MUST be a typed loopback IP —
    /// non-loopback hosts are rejected so the server is reachable only from the
    /// operator's own machine.
    pub host: Option<String>,
    /// Token for authentication. Headless starts require an explicit token,
    /// password, or password hash. Browser starts may generate a private token.
    pub token: Option<String>,
    /// Already-hashed password for authentication, in the form Jupyter's
    /// `--NotebookApp.password` expects (`argon2:$argon2id$…` PHC string).
    /// Passed through verbatim. Takes precedence over `password`.
    pub password_hash: Option<String>,
    /// Plaintext password for authentication. The tool hashes this with
    /// argon2 (matching Jupyter's `argon2:` scheme) and passes the resulting
    /// hash to `--NotebookApp.password`. Used only when `password_hash` is
    /// absent. Storing/transporting a plaintext password is discouraged;
    /// prefer `password_hash` for persistent configs.
    pub password: Option<String>,
    /// Whether to open a browser on startup (default: false). `Some(true)`
    /// omits `--no-browser` so Jupyter opens the operator's browser; anything
    /// else passes `--no-browser`.
    pub open_browser: Option<bool>,
    /// Additional Jupyter arguments. The production surface is an exact
    /// allowlist containing only `--ServerApp.default_url` (split or `=`
    /// spelling); Gila consumes it instead of forwarding it. Every positional,
    /// alias, abbreviation, subcommand, and other option is rejected before
    /// spawn so Traitlets cannot reinterpret it around Gila's controls.
    pub extra_args: Option<Vec<String>>,
}

/// Result of starting a Jupyter server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JupyterServerResult {
    /// Whether server started successfully
    pub success: bool,
    /// Opaque handle for later `stop_server` / `get_server_status` calls.
    pub handle_id: Option<u64>,
    /// Server URL (e.g. http://127.0.0.1:8888)
    pub url: Option<String>,
    /// Server process ID (informational; operations use `handle_id`)
    pub pid: Option<u32>,
    /// Port the server is running on
    pub port: Option<u16>,
    /// Compatibility field for older in-process callers. Authentication
    /// material is intentionally never serialized or returned by the current
    /// lifecycle; it lives only in the private registry.
    #[serde(skip)]
    pub token: Option<String>,
    /// Private durable log path, relative to `GILA_HOME`.
    pub log_path: Option<String>,
    /// Error message if any
    pub error: Option<String>,
}

/// Network-observed state of a durable registry entry.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JupyterServerState {
    Running,
    Unreachable,
    NotFound,
}

/// Status of a Jupyter server, queried by handle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JupyterServerStatus {
    /// Compatibility convenience: true only for a verified 2xx kernels API
    /// response containing valid kernels JSON.
    pub running: bool,
    pub state: JupyterServerState,
    /// The handle this status refers to
    pub handle_id: u64,
    /// Registered server URL, including an optional Jupyter base path.
    pub url: Option<String>,
    /// Registered port.
    pub port: Option<u16>,
    /// Private durable log path, relative to `GILA_HOME`.
    pub log_path: Option<String>,
    /// List of running kernels
    pub kernels: Vec<KernelInfo>,
    /// Bounded probe/validation diagnostic when the record is unreachable.
    pub error: Option<String>,
}

/// Information about a running kernel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KernelInfo {
    pub id: String,
    pub name: String,
    pub last_activity: String,
    pub execution_state: String,
    pub connections: usize,
}

/// Parsed endpoint from Jupyter server startup output
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JupyterEndpoint {
    pub url: String,
    pub host: String,
    pub port: u16,
    pub token: String,
}

/// Summary of an active Jupyter server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerSummary {
    pub handle_id: u64,
    pub url: String,
    pub port: u16,
    pub running: bool,
    pub state: JupyterServerState,
    pub log_path: Option<String>,
    pub error: Option<String>,
}

/// Result of listing Jupyter servers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JupyterListResult {
    pub servers: Vec<ServerSummary>,
}

pub(crate) fn is_loopback(host: &str) -> bool {
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub(crate) fn typed_loopback_host(parsed: &url::Url) -> Result<IpAddr> {
    match parsed.host() {
        Some(url::Host::Ipv4(ip)) if ip.is_loopback() => Ok(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) if ip.is_loopback() => Ok(IpAddr::V6(ip)),
        Some(url::Host::Ipv4(ip)) => anyhow::bail!("URL host {ip} is not loopback"),
        Some(url::Host::Ipv6(ip)) => anyhow::bail!("URL host {ip} is not loopback"),
        Some(url::Host::Domain(host)) => {
            anyhow::bail!("URL host must be a typed loopback IP address, got {host}")
        }
        None => anyhow::bail!("URL is missing a host"),
    }
}

pub(crate) fn explicit_port(input: &str) -> Option<u16> {
    let authority_start = input.find("://")?.checked_add(3)?;
    let authority_end = input[authority_start..]
        .find(['/', '?', '#'])
        .map_or(input.len(), |offset| authority_start + offset);
    let authority = &input[authority_start..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }

    let encoded_port = if let Some(rest) = authority.strip_prefix('[') {
        let close = rest.find(']')?;
        rest.get(close + 1..)?.strip_prefix(':')?
    } else {
        authority.rsplit_once(':')?.1
    };
    if encoded_port.is_empty() || !encoded_port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    encoded_port.parse().ok()
}

pub(crate) const CONTROLLED_DEFAULT_URL: &str = "/tree";
pub(crate) const CANONICAL_DEFAULT_URL_FLAG: &str = "--ServerApp.default_url";

pub(crate) fn normalize_expected_default_url(value: &str) -> Result<String> {
    let value = value.trim();
    if !value.starts_with('/') || value.starts_with("//") {
        anyhow::bail!("Jupyter default_url must be an absolute URL path beginning with one '/'");
    }
    if value.contains(['?', '#'])
        || value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        anyhow::bail!("Jupyter default_url must not contain a query, fragment, or whitespace");
    }
    let normalized = value.trim_end_matches('/');
    Ok(if normalized.is_empty() {
        "/".to_string()
    } else {
        normalized.to_string()
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ParsedExtraArgs {
    default_url: Option<String>,
    forwarded: Vec<String>,
}

/// Parse the deliberately tiny Jupyter extension surface. Traitlets accepts
/// abbreviations, positionals/subcommands, and migrates deprecated aliases
/// after parsing; therefore a denylist or "Gila flags come last" is not a
/// security boundary. Only the one documented default URL spelling is public.
pub(crate) fn parse_extra_args(extra_args: &[String]) -> Result<ParsedExtraArgs> {
    let mut default_url = None;
    #[cfg(feature = "jupyter-test-fixture")]
    let mut forwarded = Vec::new();
    #[cfg(not(feature = "jupyter-test-fixture"))]
    let forwarded = Vec::new();
    let mut index = 0;

    while index < extra_args.len() {
        let argument = &extra_args[index];
        let default_value = if argument == CANONICAL_DEFAULT_URL_FLAG {
            index += 1;
            Some(
                extra_args
                    .get(index)
                    .with_context(|| format!("{CANONICAL_DEFAULT_URL_FLAG} requires a value"))?
                    .as_str(),
            )
        } else {
            argument.strip_prefix(&format!("{CANONICAL_DEFAULT_URL_FLAG}="))
        };
        if let Some(value) = default_value {
            if default_url.is_some() {
                anyhow::bail!("extra_args may configure Jupyter default_url at most once");
            }
            default_url = Some(normalize_expected_default_url(value)?);
            index += 1;
            continue;
        }

        #[cfg(feature = "jupyter-test-fixture")]
        {
            const BOOLEAN_FLAGS: &[&str] =
                &["--fixture-spoof-candidates", "--fixture-invalid-only"];
            const VALUE_FLAGS: &[&str] = &["--fixture-descendant-port", "--fixture-break-registry"];

            if BOOLEAN_FLAGS.contains(&argument.as_str()) {
                forwarded.push(argument.clone());
                index += 1;
                continue;
            }
            let mut fixture_value = None;
            let mut fixture_flag = None;
            for flag in VALUE_FLAGS {
                if argument == flag {
                    index += 1;
                    fixture_value = Some(
                        extra_args
                            .get(index)
                            .with_context(|| format!("{flag} requires a value"))?
                            .clone(),
                    );
                    fixture_flag = Some((*flag).to_string());
                    break;
                }
                if let Some(value) = argument.strip_prefix(&format!("{flag}=")) {
                    if value.is_empty() {
                        anyhow::bail!("{flag} requires a non-empty value");
                    }
                    fixture_value = Some(value.to_string());
                    fixture_flag = Some((*flag).to_string());
                    break;
                }
            }
            if let (Some(flag), Some(value)) = (fixture_flag, fixture_value) {
                forwarded.push(flag);
                forwarded.push(value);
                index += 1;
                continue;
            }
        }

        anyhow::bail!(
            "Jupyter argument not in the exact allowlist: {argument}; only \
             {CANONICAL_DEFAULT_URL_FLAG} is supported"
        );
    }

    Ok(ParsedExtraArgs {
        default_url,
        forwarded,
    })
}

#[cfg(test)]
pub(crate) fn normalized_base_path<'a>(
    path: &'a str,
    expected_default_url: &str,
) -> Result<&'a str> {
    let without_trailing_slash = path.trim_end_matches('/');
    if expected_default_url == "/" {
        return Ok(without_trailing_slash);
    }
    // The suffix is either Gila's controlled `/tree` route or the single
    // caller-supplied default_url validated before spawn. Strip exactly that
    // known suffix, preserving a base path that happens to end the same way.
    without_trailing_slash
        .strip_suffix(expected_default_url)
        .context("endpoint URL does not end in the expected Jupyter default route")
}

#[cfg(test)]
pub(crate) fn format_base_url(
    parsed: &url::Url,
    ip: IpAddr,
    port: u16,
    expected_default_url: &str,
) -> Result<String> {
    let host = match ip {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    };
    Ok(format!(
        "{}://{}:{}{}",
        parsed.scheme(),
        host,
        port,
        normalized_base_path(parsed.path(), expected_default_url)?
    ))
}

#[cfg(test)]
pub(crate) fn parse_endpoint_candidate(
    candidate: &str,
    expected_token: &str,
    expected_default_url: &str,
) -> Result<JupyterEndpoint> {
    if expected_token.is_empty() {
        anyhow::bail!("expected Jupyter token must not be empty");
    }

    let parsed = url::Url::parse(candidate).context("failed to parse endpoint URL")?;
    if !matches!(parsed.scheme(), "http" | "https") {
        anyhow::bail!("endpoint scheme must be http or https");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        anyhow::bail!("endpoint URL must not contain user info");
    }
    let port = explicit_port(candidate).context("endpoint URL must contain an explicit port")?;
    if port == 0 {
        anyhow::bail!("endpoint URL port must not be zero");
    }
    let ip = typed_loopback_host(&parsed)?;
    let tokens: Vec<String> = parsed
        .query_pairs()
        .filter(|(key, _)| key == "token")
        .map(|(_, value)| value.into_owned())
        .collect();
    if tokens.len() != 1 || tokens[0].is_empty() || tokens[0] != expected_token {
        anyhow::bail!("endpoint token does not exactly match the expected token");
    }

    Ok(JupyterEndpoint {
        url: format_base_url(&parsed, ip, port, expected_default_url)?,
        host: ip.to_string(),
        port,
        token: tokens.into_iter().next().expect("exactly one token"),
    })
}

#[cfg(test)]
pub(crate) fn endpoint_candidate_strings(output: &str) -> Vec<&str> {
    let mut candidates = Vec::new();
    let mut remaining = output;
    while !remaining.is_empty() {
        let http = remaining.find("http://");
        let https = remaining.find("https://");
        let Some(start) = (match (http, https) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (Some(start), None) | (None, Some(start)) => Some(start),
            (None, None) => None,
        }) else {
            break;
        };
        let candidate = &remaining[start..];
        let end = candidate
            .char_indices()
            .find(|(index, ch)| {
                *index != 0
                    && (ch.is_ascii_whitespace()
                        || ch.is_control()
                        || matches!(ch, '\"' | '\'' | '<' | '>' | ')' | ','))
            })
            .map_or(candidate.len(), |(index, _)| index);
        candidates.push(&candidate[..end]);
        let advance = start.saturating_add(end.max(1));
        remaining = &remaining[advance..];
    }
    candidates
}

/// Scan every URL candidate and keep only endpoints that satisfy Gila's exact
/// typed-loopback, explicit-port, and token boundary. Rejected candidates do
/// not prevent a later legitimate announcement from being accepted.
#[cfg(test)]
pub(crate) fn parse_jupyter_endpoints(
    output: &str,
    expected_token: &str,
    expected_default_url: &str,
) -> Vec<JupyterEndpoint> {
    endpoint_candidate_strings(output)
        .into_iter()
        .filter_map(|candidate| {
            parse_endpoint_candidate(candidate, expected_token, expected_default_url).ok()
        })
        .collect()
}

#[derive(Debug)]
pub(crate) struct ValidatedStoredEndpoint {
    pub(crate) base_url: url::Url,
    pub(crate) socket_addr: SocketAddr,
}

pub(crate) fn validate_stored_record(record: &ServerRecord) -> Result<ValidatedStoredEndpoint> {
    if record.token.is_empty() {
        anyhow::bail!("registered Jupyter token is empty");
    }
    if record.token.len() > AUTH_SECRET_INPUT_CAP {
        anyhow::bail!("registered Jupyter token exceeds the {AUTH_SECRET_INPUT_CAP}-byte limit");
    }
    let parsed = url::Url::parse(&record.url).context("registered Jupyter URL is invalid")?;
    if !matches!(parsed.scheme(), "http" | "https") {
        anyhow::bail!("registered Jupyter URL must use http or https");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        anyhow::bail!("registered Jupyter URL must not contain user info");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        anyhow::bail!("registered Jupyter base URL must not contain a query or fragment");
    }
    let port = explicit_port(&record.url)
        .context("registered Jupyter URL must contain an explicit port")?;
    if port == 0 || record.port == 0 {
        anyhow::bail!("registered Jupyter port must not be zero");
    }
    if port != record.port {
        anyhow::bail!(
            "registered Jupyter URL port {port} does not match record port {}",
            record.port
        );
    }
    let ip = typed_loopback_host(&parsed)?;
    if record.identity_bound {
        let expected_base_path = instance_id_to_base_path(&record.instance_id);
        if parsed.path() != expected_base_path {
            anyhow::bail!(
                "registered Jupyter base path does not exactly match its instance identity"
            );
        }
        let expected_runtime = format!(
            "jupyter/instances/{}/runtime",
            instance_id_to_hex(&record.instance_id)
        );
        if record.runtime_path.as_deref() != Some(expected_runtime.as_str()) {
            anyhow::bail!("registered Jupyter runtime path does not match its instance identity");
        }
    }
    Ok(ValidatedStoredEndpoint {
        base_url: parsed,
        socket_addr: SocketAddr::new(ip, port),
    })
}

pub(crate) fn validate_registered_runtime(
    store: &RegistryStore,
    record: &ServerRecord,
    endpoint: &ValidatedStoredEndpoint,
) -> Result<()> {
    if !record.identity_bound {
        return Ok(());
    }
    let instance_hex = instance_id_to_hex(&record.instance_id);
    let runtime_dir = store
        .root
        .join("jupyter")
        .join("instances")
        .join(&instance_hex)
        .join("runtime");
    let expected_relative = format!("jupyter/instances/{instance_hex}/runtime");
    if record.runtime_path.as_deref() != Some(expected_relative.as_str()) {
        anyhow::bail!("registered runtime path is not bound to the instance identity");
    }
    let expected_ip = endpoint.socket_addr.ip();
    match discover_runtime_endpoint(
        &runtime_dir,
        &record.token,
        &instance_id_to_base_path(&record.instance_id),
        expected_ip,
    )? {
        RuntimeDiscovery::Pending => anyhow::bail!("registered Jupyter runtime file is missing"),
        RuntimeDiscovery::Ready(runtime, _runtime_pid) => {
            if runtime.url != record.url || runtime.port != record.port {
                anyhow::bail!("registered Jupyter runtime endpoint no longer matches its record");
            }
            Ok(())
        }
    }
}

pub(crate) fn api_url(base_url: &url::Url, endpoint: &str) -> url::Url {
    let mut url = base_url.clone();
    let path = format!(
        "{}/{}",
        base_url.path().trim_end_matches('/'),
        endpoint.trim_start_matches('/')
    );
    url.set_path(&path);
    url.set_query(None);
    url.set_fragment(None);
    url
}

/// Detect environment manager in a directory and return appropriate launcher.
///
/// Searches for pixi.toml, pyproject.toml (uv), requirements.txt (venv),
/// environment.yml (conda), or .venv directory. Returns a command wrapper
/// that will activate the environment before running jupyter.
///
/// The wrapper is constructed so that we can still append `notebook --port XXX` etc.
pub(crate) fn detect_and_wrap_jupyter_cmd(working_dir: &Path) -> (String, Vec<String>) {
    // Check for pixi.toml
    if working_dir.join("pixi.toml").exists() {
        return (
            "pixi".to_string(),
            vec!["run".to_string(), "jupyter".to_string()],
        );
    }

    // Check for uv (pyproject.toml with [tool.uv])
    if let Ok(content) = fs::read_to_string(working_dir.join("pyproject.toml")) {
        if content.contains("[tool.uv]") {
            return (
                "uv".to_string(),
                vec!["run".to_string(), "jupyter".to_string()],
            );
        }
    }

    // Check for conda environment.yml
    if working_dir.join("environment.yml").exists() {
        return (
            "conda".to_string(),
            vec![
                "run".to_string(),
                "--file".to_string(),
                working_dir
                    .join("environment.yml")
                    .to_string_lossy()
                    .to_string(),
                "jupyter".to_string(),
            ],
        );
    }

    // Check for .venv directory with platform-specific executable
    if working_dir.join(".venv").exists() {
        #[cfg(unix)]
        let venv_exe = working_dir.join(".venv/bin/jupyter");
        #[cfg(windows)]
        let venv_exe = working_dir.join(".venv/Scripts/jupyter.exe");

        if venv_exe.exists() {
            return (venv_exe.to_string_lossy().to_string(), vec![]);
        }
    }

    // Check for requirements.txt (assume venv exists or will be created)
    if working_dir.join("requirements.txt").exists() {
        #[cfg(unix)]
        let venv_exe = working_dir.join(".venv/bin/jupyter");
        #[cfg(windows)]
        let venv_exe = working_dir.join(".venv/Scripts/jupyter.exe");

        if venv_exe.exists() {
            return (venv_exe.to_string_lossy().to_string(), vec![]);
        }
    }

    // Fallback: plain jupyter (with minimal environment)
    ("jupyter".to_string(), vec![])
}

/// Build the base `jupyter` command with the inherited environment scrubbed
/// and only a minimal, safe allowlist passed back through.
pub(crate) fn jupyter_cmd() -> Command {
    let mut cmd = Command::new("jupyter");
    // Scrub the whole inherited environment, then pass back ONLY the minimal
    // allowlist jupyter needs to locate its binary, write config, and render.
    // No gila control-plane env reaches the child.
    cmd.env_clear();
    copy_safe_child_environment(&mut cmd);
    cmd
}

/// Hash a plaintext password into the `argon2:$argon2id$…` PHC string that
/// Jupyter's `--NotebookApp.password` expects and `notebook.auth.passwd_check`
/// verifies. Matches Jupyter's `argon2:` prefix scheme (the `argon2-cffi`
/// `PasswordHasher` produces the suffix after the colon); the argon2id
/// parameters are the crate defaults, which verify cleanly because
/// `passwd_check` reads them back from the encoded string.
pub(crate) fn hash_password(plaintext: &str) -> Result<String> {
    use argon2::password_hash::{rand_core::OsRng, PasswordHasher, SaltString};
    let salt = SaltString::generate(&mut OsRng);
    let argon = argon2::Argon2::default();
    let hash = argon
        .hash_password(plaintext.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("Failed to hash server password: {e}"))?;
    Ok(format!("argon2:{hash}"))
}

pub(crate) fn instance_id_to_base_path(instance_id: &[u8; 16]) -> String {
    format!("/__gila/{}/", instance_id_to_hex(instance_id))
}

pub(crate) fn instance_id_to_hex(instance_id: &[u8; 16]) -> String {
    instance_id
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect::<String>()
}

#[derive(Debug)]
pub(crate) struct InstanceArtifacts {
    instance_id: [u8; 16],
    pub(crate) instance_dir: PathBuf,
    instance_identity: OwnedFileIdentity,
    pub(crate) runtime_dir: PathBuf,
    pub(crate) token_file: PathBuf,
    token_handle: std::sync::Mutex<Option<fs::File>>,
    pub(crate) config_file: PathBuf,
    config_handle: std::sync::Mutex<Option<fs::File>>,
    runtime_relative: String,
}

pub(crate) const INSTANCE_OWNER_MARKER_NAME: &str = ".gila-instance-owner";

pub(crate) fn instance_owner_marker(instance_id: &[u8; 16]) -> String {
    format!(
        "gila-jupyter-instance-v1:{}\n",
        instance_id_to_hex(instance_id)
    )
}

pub(crate) fn create_secure_file(
    path: &Path,
    contents: &[u8],
    description: &str,
) -> Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("failed to create {description} {}", path.display()))?;
    #[cfg(windows)]
    {
        let secured = windows_private::enforce_private_path(path, false)
            .with_context(|| format!("failed to secure {description} {}", path.display()))?;
        validate_windows_file_identity(&file, &secured)
            .with_context(|| format!("{description} changed while securing it"))?;
    }
    file.write_all(contents)
        .with_context(|| format!("failed to write {description} {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to sync {description} {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata()?.permissions().mode() & 0o777 != 0o600 {
            anyhow::bail!("{description} was not created with mode 0600");
        }
    }
    Ok(file)
}

pub(crate) fn protected_jupyter_config(
    base_path: &str,
    password_hash: Option<&str>,
) -> Result<Vec<u8>> {
    let encoded_base = serde_json::to_string(base_path)?;
    let mut config = format!(
        "# Generated by Gila; contains no token.\n\
c.ServerApp.base_url = {encoded_base}\n\
c.NotebookApp.base_url = {encoded_base}\n\
c.JupyterNotebookApp.base_url = {encoded_base}\n\
c.ServerApp.custom_display_url = {encoded_base}\n\
c.NotebookApp.custom_display_url = {encoded_base}\n\
c.JupyterNotebookApp.custom_display_url = {encoded_base}\n"
    );
    if let Some(password_hash) = password_hash {
        let encoded_hash = serde_json::to_string(password_hash)?;
        config.push_str(&format!(
            "c.NotebookApp.password = {encoded_hash}\n\
c.PasswordIdentityProvider.hashed_password = {encoded_hash}\n"
        ));
    }
    Ok(config.into_bytes())
}

pub(crate) fn create_instance_artifacts(
    store: &RegistryStore,
    instance_id: &[u8; 16],
    token: &str,
    base_path: &str,
    password_hash: Option<&str>,
) -> Result<InstanceArtifacts> {
    initialize_registry_root(&store.root)?;
    let jupyter_dir = store.root.join("jupyter");
    ensure_private_directory(&jupyter_dir, "Jupyter state")?;
    let instances_dir = jupyter_dir.join("instances");
    ensure_private_directory(&instances_dir, "Jupyter instances")?;

    let instance_hex = instance_id_to_hex(instance_id);
    let instance_dir = instances_dir.join(&instance_hex);
    match create_private_directory(&instance_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            anyhow::bail!("Jupyter instance directory already exists for random identity")
        }
        Err(error) => return Err(error).context("failed to create private instance directory"),
    }
    ensure_private_directory(&instance_dir, "Jupyter instance")?;
    #[cfg(windows)]
    let instance_handle = windows_private::open_path_for_security(&instance_dir, true)
        .context("failed to retain private Jupyter instance identity")?;
    #[cfg(not(windows))]
    let instance_handle = fs::File::open(&instance_dir)
        .context("failed to retain private Jupyter instance identity")?;
    let instance_identity = owned_file_identity(&instance_handle)
        .context("failed to capture private Jupyter instance identity")?;

    let owner_marker = instance_dir.join(INSTANCE_OWNER_MARKER_NAME);
    let runtime_dir = instance_dir.join("runtime");
    let token_file = instance_dir.join("token");
    let config_file = instance_dir.join("jupyter_config.py");
    let creation = (|| -> Result<(fs::File, fs::File)> {
        create_secure_file(
            &owner_marker,
            instance_owner_marker(instance_id).as_bytes(),
            "Jupyter instance ownership marker",
        )?;
        create_private_directory(&runtime_dir)
            .context("failed to create private runtime directory")?;
        ensure_private_directory(&runtime_dir, "Jupyter runtime")?;
        let token_handle = create_secure_file(&token_file, token.as_bytes(), "Jupyter token file")?;
        let config = protected_jupyter_config(base_path, password_hash)?;
        let config_handle = create_secure_file(&config_file, &config, "Jupyter config file")?;
        Ok((token_handle, config_handle))
    })();
    let (token_handle, config_handle) = match creation {
        Ok(handles) => handles,
        Err(error) => {
            let cleanup = remove_private_tree(&instance_dir, instance_id, Some(&instance_identity));
            return match cleanup {
                Ok(()) => Err(error),
                Err(cleanup_error) => Err(anyhow::anyhow!(
                    "{error:#}; partial instance cleanup also failed: {cleanup_error:#}"
                )),
            };
        }
    };

    Ok(InstanceArtifacts {
        instance_id: *instance_id,
        instance_dir,
        instance_identity,
        runtime_dir,
        token_file,
        token_handle: std::sync::Mutex::new(Some(token_handle)),
        config_file,
        config_handle: std::sync::Mutex::new(Some(config_handle)),
        runtime_relative: format!("jupyter/instances/{instance_hex}/runtime"),
    })
}

#[cfg(unix)]
pub(crate) fn random_cleanup_quarantine(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .context("cleanup path has no parent directory")?;
    use rand::RngCore;
    use std::os::unix::fs::DirBuilderExt;
    for _ in 0..16 {
        let mut random = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut random);
        let container = parent.join(format!(
            ".gila-cleanup-{}",
            random
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        ));
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(&container) {
            Ok(()) => return Ok(container.join("owned")),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).context("failed to create cleanup quarantine"),
        }
    }
    anyhow::bail!("failed to allocate a unique cleanup quarantine path")
}

#[cfg(unix)]
pub(crate) fn remove_empty_quarantine_container(quarantine: &Path) -> Result<()> {
    let container = quarantine
        .parent()
        .context("cleanup quarantine has no container")?;
    fs::remove_dir(container).with_context(|| {
        format!(
            "failed to remove empty cleanup quarantine {}",
            container.display()
        )
    })
}

#[cfg(unix)]
pub(crate) fn restore_quarantined_replacement(
    original: &Path,
    quarantine: &Path,
    description: &str,
) -> Result<()> {
    match fs::symlink_metadata(original) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::rename(quarantine, original)
                .with_context(|| format!("failed to restore preserved {description}"))?;
            remove_empty_quarantine_container(quarantine)
        }
        Ok(_) => anyhow::bail!(
            "{description} changed concurrently; unknown replacement preserved at {}",
            quarantine.display()
        ),
        Err(error) => Err(error).with_context(|| {
            format!("failed to inspect original path while preserving {description}")
        }),
    }
}

/// Move the exact opened Unix object to an unpredictable same-directory name,
/// then re-verify its device/inode before any recursive or unlink operation.
/// If the public path was swapped after validation, the unknown replacement is
/// restored (or retained under the quarantine name) and is never deleted.
#[cfg(unix)]
pub(crate) fn quarantine_verified_unix_path(
    path: &Path,
    expected: &OwnedFileIdentity,
    is_directory: bool,
    description: &str,
) -> Result<PathBuf> {
    let quarantine = random_cleanup_quarantine(path)?;
    if let Err(error) = fs::rename(path, &quarantine) {
        // A concurrent cleaner may have moved `path` first. Never leave the
        // container just created for this attempt behind.
        let error = anyhow::Error::new(error)
            .context(format!("failed to quarantine {description} before cleanup"));
        return match remove_empty_quarantine_container(&quarantine) {
            Ok(()) => Err(error),
            Err(cleanup) => Err(anyhow::anyhow!("{error:#}; {cleanup:#}")),
        };
    }

    let verification = (|| -> Result<()> {
        let metadata = fs::symlink_metadata(&quarantine)
            .with_context(|| format!("failed to inspect quarantined {description}"))?;
        if metadata.file_type().is_symlink()
            || (is_directory && !metadata.is_dir())
            || (!is_directory && !metadata.is_file())
        {
            anyhow::bail!("quarantined {description} has an unsafe replacement type");
        }
        let retained = fs::File::open(&quarantine)
            .with_context(|| format!("failed to retain quarantined {description}"))?;
        validate_owned_file_identity(expected, &retained)
            .with_context(|| format!("{description} changed before quarantine"))?;
        let final_metadata = fs::symlink_metadata(&quarantine)
            .with_context(|| format!("failed to re-inspect quarantined {description}"))?;
        if final_metadata.file_type().is_symlink()
            || (is_directory && !final_metadata.is_dir())
            || (!is_directory && !final_metadata.is_file())
        {
            anyhow::bail!("quarantined {description} changed into an unsafe replacement type");
        }
        let final_handle = fs::File::open(&quarantine)
            .with_context(|| format!("failed to re-open quarantined {description}"))?;
        validate_owned_file_identity(expected, &final_handle)
            .with_context(|| format!("{description} changed after quarantine"))
    })();
    if let Err(error) = verification {
        return match restore_quarantined_replacement(path, &quarantine, description) {
            Ok(()) => Err(error),
            Err(restore) => Err(anyhow::anyhow!("{error:#}; {restore:#}")),
        };
    }
    Ok(quarantine)
}

pub(crate) fn erase_owned_secret(expected: &fs::File, description: &str) -> Result<()> {
    expected
        .set_len(0)
        .with_context(|| format!("failed to erase exact {description}"))?;
    expected
        .sync_all()
        .with_context(|| format!("failed to sync erased {description}"))
}

pub(crate) fn remove_owned_secret_file(
    path: &Path,
    expected: &fs::File,
    description: &str,
) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => anyhow::bail!(
            "{description} was replaced by a symlink; replacement preserved: {}",
            path.display()
        ),
        Ok(metadata) if metadata.is_file() => {
            #[cfg(windows)]
            let opened = windows_private::open_path_for_delete(path, false).with_context(|| {
                format!("{description} is a reparse point or unsafe replacement; preserved")
            })?;
            #[cfg(not(windows))]
            let opened = fs::File::open(path)
                .with_context(|| format!("failed to open {description} for safe cleanup"))?;
            validate_file_identity(&metadata, &opened.metadata()?)
                .with_context(|| format!("{description} changed during cleanup; preserved"))?;
            validate_open_file_identity(expected, &opened)
                .with_context(|| format!("{description} is not the created object; preserved"))?;
            let final_metadata = fs::symlink_metadata(path)
                .with_context(|| format!("failed to re-inspect {description} during cleanup"))?;
            if final_metadata.file_type().is_symlink() || !final_metadata.is_file() {
                anyhow::bail!("{description} changed into an unsafe replacement; preserved");
            }
            validate_file_identity(&opened.metadata()?, &final_metadata)
                .with_context(|| format!("{description} changed during cleanup; preserved"))?;
            #[cfg(windows)]
            {
                let final_handle = windows_private::open_path_for_security(path, false)
                    .with_context(|| format!("{description} became a reparse point; preserved"))?;
                validate_windows_file_identity(&opened, &final_handle)
                    .with_context(|| format!("{description} changed during cleanup; preserved"))?;
                windows_private::delete_open_path(&opened).with_context(|| {
                    format!(
                        "failed to remove {description} {} by handle",
                        path.display()
                    )
                })
            }
            #[cfg(unix)]
            {
                let expected_identity = owned_file_identity(expected)
                    .with_context(|| format!("failed to identify exact {description}"))?;
                let quarantine =
                    quarantine_verified_unix_path(path, &expected_identity, false, description)?;
                fs::remove_file(&quarantine).with_context(|| {
                    format!(
                        "failed to remove quarantined {description} {}",
                        quarantine.display()
                    )
                })?;
                remove_empty_quarantine_container(&quarantine)
            }
            #[cfg(all(not(unix), not(windows)))]
            fs::remove_file(path)
                .with_context(|| format!("failed to remove {description} {}", path.display()))
        }
        Ok(_) => anyhow::bail!(
            "{description} cleanup path is not a file: {}",
            path.display()
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => anyhow::bail!(
            "{description} disappeared before removal; its exact contents were erased"
        ),
        Err(error) => Err(error).with_context(|| format!("failed to inspect {description}")),
    }
}

#[cfg(not(windows))]
pub(crate) fn validate_instance_owner_marker(path: &Path, instance_id: &[u8; 16]) -> Result<()> {
    let expected_name = instance_id_to_hex(instance_id);
    if path.file_name().and_then(|name| name.to_str()) != Some(expected_name.as_str()) {
        anyhow::bail!("private instance cleanup path is not named for its instance identity");
    }
    let path_metadata = fs::symlink_metadata(path)
        .context("failed to inspect private instance tree before ownership validation")?;
    if path_metadata.file_type().is_symlink() || !path_metadata.is_dir() {
        anyhow::bail!("private instance cleanup path is a symlink or non-directory; preserved");
    }
    let directory_handle =
        fs::File::open(path).context("failed to retain private instance directory identity")?;
    validate_file_identity(&path_metadata, &directory_handle.metadata()?)
        .context("private instance directory changed while validating ownership")?;

    let marker_path = path.join(INSTANCE_OWNER_MARKER_NAME);
    let marker_metadata = fs::symlink_metadata(&marker_path)
        .context("private instance ownership marker is missing; replacement preserved")?;
    if marker_metadata.file_type().is_symlink() || !marker_metadata.is_file() {
        anyhow::bail!(
            "private instance ownership marker is not a regular file; replacement preserved"
        );
    }
    if marker_metadata.len() > 128 {
        anyhow::bail!("private instance ownership marker is oversized; replacement preserved");
    }
    let mut marker =
        fs::File::open(&marker_path).context("failed to open private instance ownership marker")?;
    validate_file_identity(&marker_metadata, &marker.metadata()?)
        .context("private instance ownership marker changed while opening")?;
    let mut contents = String::new();
    (&mut marker)
        .take(129)
        .read_to_string(&mut contents)
        .context("failed to read private instance ownership marker")?;
    if contents != instance_owner_marker(instance_id) {
        anyhow::bail!("private instance ownership marker does not match; replacement preserved");
    }
    let final_path_metadata = fs::symlink_metadata(path)
        .context("private instance directory disappeared during ownership validation")?;
    validate_file_identity(&directory_handle.metadata()?, &final_path_metadata)
        .context("private instance directory changed during ownership validation")?;
    Ok(())
}

#[cfg(not(windows))]
pub(crate) fn validate_owned_instance_tree_contents(path: &Path) -> Result<()> {
    for entry in fs::read_dir(path).context("failed to inspect owned instance contents")? {
        let entry = entry.context("failed to inspect owned instance entry")?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .context("owned instance entry name is not valid UTF-8")?;
        let entry_path = entry.path();
        let metadata = fs::symlink_metadata(&entry_path)
            .with_context(|| format!("failed to inspect owned instance entry {name}"))?;
        if metadata.file_type().is_symlink() {
            anyhow::bail!("owned instance entry {name} is a replacement symlink; tree preserved");
        }
        match name {
            INSTANCE_OWNER_MARKER_NAME | "token" | "jupyter_config.py" => {
                if !metadata.is_file() {
                    anyhow::bail!(
                        "owned instance entry {name} is not an expected regular file; tree preserved"
                    );
                }
                #[cfg(windows)]
                windows_private::open_path_for_security(&entry_path, false).with_context(|| {
                    format!("owned instance entry {name} is a reparse point; tree preserved")
                })?;
            }
            "runtime" => {
                if !metadata.is_dir() {
                    anyhow::bail!("owned runtime entry is not a directory; tree preserved");
                }
                #[cfg(windows)]
                windows_private::open_path_for_security(&entry_path, true)
                    .context("owned runtime entry is a reparse point; tree preserved")?;
                let mut runtime_entries = 0usize;
                for runtime_entry in
                    fs::read_dir(&entry_path).context("failed to inspect owned runtime contents")?
                {
                    runtime_entries += 1;
                    if runtime_entries > 4_096 {
                        anyhow::bail!("owned runtime cleanup exceeds the 4096-entry safety limit");
                    }
                    let runtime_entry =
                        runtime_entry.context("failed to inspect owned runtime cleanup entry")?;
                    let runtime_path = runtime_entry.path();
                    let runtime_metadata = fs::symlink_metadata(&runtime_path)
                        .context("failed to inspect owned runtime cleanup path")?;
                    if runtime_metadata.file_type().is_symlink() || !runtime_metadata.is_file() {
                        anyhow::bail!(
                            "owned runtime contains a symlink, reparse point, or non-file replacement; tree preserved"
                        );
                    }
                    #[cfg(windows)]
                    windows_private::open_path_for_security(&runtime_path, false)
                        .context("owned runtime contains a reparse point; tree preserved")?;
                }
            }
            _ => anyhow::bail!("owned instance contains unrecognized entry {name}; tree preserved"),
        }
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn pin_windows_instance_ancestors(path: &Path) -> Result<Vec<fs::File>> {
    let instances = path
        .parent()
        .context("private instance path has no instances parent")?;
    let jupyter = instances
        .parent()
        .context("private instance path has no Jupyter parent")?;
    let root = jupyter
        .parent()
        .context("private instance path has no registry root")?;
    if instances.file_name().and_then(|name| name.to_str()) != Some("instances")
        || jupyter.file_name().and_then(|name| name.to_str()) != Some("jupyter")
    {
        anyhow::bail!("private instance path is outside the managed Jupyter hierarchy");
    }

    let mut pins = Vec::with_capacity(3);
    // Pin from the managed root downward. Once a parent is pinned without
    // delete sharing, opening the next descendant by path cannot be redirected
    // through a renamed/replaced managed ancestor.
    for (ancestor, description) in [
        (root, "registry root"),
        (jupyter, "Jupyter state directory"),
        (instances, "Jupyter instances directory"),
    ] {
        let metadata = fs::symlink_metadata(ancestor)
            .with_context(|| format!("failed to inspect managed {description}"))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            anyhow::bail!("managed {description} is a symlink or non-directory; tree preserved");
        }
        let handle = windows_private::pin_directory_for_cleanup(ancestor)
            .with_context(|| format!("failed to pin managed {description}; tree preserved"))?;
        validate_file_identity(&metadata, &handle.metadata()?)
            .with_context(|| format!("managed {description} changed while pinning"))?;
        pins.push(handle);
    }
    Ok(pins)
}

pub(crate) fn remove_private_tree(
    path: &Path,
    instance_id: &[u8; 16],
    expected_root: Option<&OwnedFileIdentity>,
) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => anyhow::bail!(
            "private instance directory was replaced by a symlink; replacement preserved"
        ),
        Ok(metadata) if !metadata.is_dir() => {
            anyhow::bail!("private instance cleanup path is not a directory; replacement preserved")
        }
        Ok(_metadata) => {
            #[cfg(windows)]
            let _ancestor_pins = pin_windows_instance_ancestors(path)?;
            #[cfg(windows)]
            let directory_handle = {
                let handle = windows_private::open_path_for_delete(path, true).context(
                    "private instance cleanup path is a reparse point or unsafe directory",
                )?;
                validate_file_identity(&_metadata, &handle.metadata()?)
                    .context("private instance directory changed before cleanup")?;
                if let Some(expected) = expected_root {
                    validate_owned_file_identity(expected, &handle).context(
                        "private instance directory is not the created object; replacement preserved",
                    )?;
                }
                handle
            };
            #[cfg(windows)]
            {
                let cleanup = (|| -> Result<()> {
                    let owned = open_private_tree_windows(path, instance_id, directory_handle)?;
                    remove_private_tree_windows(owned)
                })();
                match cleanup {
                    Ok(()) => Ok(()),
                    Err(_error)
                        if expected_root.is_none()
                            && matches!(
                                fs::symlink_metadata(path),
                                Err(ref missing) if missing.kind() == io::ErrorKind::NotFound
                            ) =>
                    {
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            }
            #[cfg(not(windows))]
            {
                let cleanup = (|| -> Result<()> {
                    let expected = match expected_root.copied() {
                        Some(expected) => expected,
                        None => {
                            let opened = fs::File::open(path)
                                .context("failed to retain private instance directory identity")?;
                            owned_file_identity(&opened)
                                .context("failed to identify private instance directory")?
                        }
                    };
                    validate_owned_file_identity(
                        &expected,
                        &fs::File::open(path).context(
                            "failed to verify current private instance directory identity",
                        )?,
                    )
                    .context(
                        "private instance directory is not the created object; replacement preserved",
                    )?;
                    validate_instance_owner_marker(path, instance_id)?;
                    validate_owned_instance_tree_contents(path)?;
                    #[cfg(unix)]
                    let cleanup_path = quarantine_verified_unix_path(
                        path,
                        &expected,
                        true,
                        "private instance tree",
                    )?;
                    #[cfg(not(unix))]
                    let cleanup_path = path.to_path_buf();
                    match fs::remove_dir_all(&cleanup_path) {
                        Ok(()) => {
                            #[cfg(unix)]
                            remove_empty_quarantine_container(&cleanup_path)?;
                            Ok(())
                        }
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {
                            #[cfg(unix)]
                            remove_empty_quarantine_container(&cleanup_path)?;
                            Ok(())
                        }
                        Err(error) => Err(error).with_context(|| {
                            format!(
                                "failed to remove private instance tree {}",
                                cleanup_path.display()
                            )
                        }),
                    }
                })();
                match cleanup {
                    Ok(()) => Ok(()),
                    Err(_error)
                        if expected_root.is_none()
                            && matches!(
                                fs::symlink_metadata(path),
                                Err(ref missing) if missing.kind() == io::ErrorKind::NotFound
                            ) =>
                    {
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("failed to inspect private instance tree"),
    }
}

#[cfg(windows)]
pub(crate) struct WindowsOwnedInstanceTree {
    root: fs::File,
    runtime: Option<fs::File>,
    runtime_files: Vec<fs::File>,
    top_level_files: Vec<fs::File>,
}

#[cfg(windows)]
pub(crate) fn open_windows_cleanup_file(path: &Path, description: &str) -> Result<fs::File> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("failed to inspect {description}; tree preserved"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        anyhow::bail!("{description} is a symlink, reparse point, or non-file; tree preserved");
    }
    let handle = windows_private::open_path_for_delete(path, false)
        .with_context(|| format!("failed to pin {description}; tree preserved"))?;
    let current = windows_private::open_path_for_security(path, false)
        .with_context(|| format!("failed to verify {description}; tree preserved"))?;
    validate_windows_file_identity(&handle, &current)
        .with_context(|| format!("{description} changed while pinning; tree preserved"))?;
    Ok(handle)
}

#[cfg(windows)]
pub(crate) fn open_private_tree_windows(
    path: &Path,
    instance_id: &[u8; 16],
    root: fs::File,
) -> Result<WindowsOwnedInstanceTree> {
    windows_private::validate_private_handle(&root, true)
        .context("private instance directory ACL/owner is unsafe; tree preserved")?;
    let mut runtime = None;
    let mut runtime_files = Vec::new();
    let mut top_level_files = Vec::new();
    let mut marker_seen = false;

    for entry in fs::read_dir(path).context("failed to inspect owned instance contents")? {
        let entry = entry.context("failed to inspect owned instance entry")?;
        let name = entry
            .file_name()
            .to_str()
            .context("owned instance entry name is not valid UTF-8")?
            .to_string();
        let entry_path = entry.path();
        match name.as_str() {
            INSTANCE_OWNER_MARKER_NAME | "token" | "jupyter_config.py" => {
                let mut handle = open_windows_cleanup_file(
                    &entry_path,
                    &format!("owned instance entry {name}"),
                )?;
                windows_private::validate_private_handle(&handle, false).with_context(|| {
                    format!("owned instance entry {name} ACL/owner is unsafe; tree preserved")
                })?;
                if name == INSTANCE_OWNER_MARKER_NAME {
                    if handle.metadata()?.len() > 128 {
                        anyhow::bail!(
                            "private instance ownership marker is oversized; replacement preserved"
                        );
                    }
                    let mut contents = String::new();
                    (&mut handle)
                        .take(129)
                        .read_to_string(&mut contents)
                        .context("failed to read private instance ownership marker")?;
                    if contents != instance_owner_marker(instance_id) {
                        anyhow::bail!(
                            "private instance ownership marker does not match; replacement preserved"
                        );
                    }
                    marker_seen = true;
                }
                top_level_files.push(handle);
            }
            "runtime" => {
                let metadata = fs::symlink_metadata(&entry_path)
                    .context("failed to inspect owned runtime entry")?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    anyhow::bail!("owned runtime entry is unsafe; tree preserved");
                }
                let handle = windows_private::open_path_for_delete(&entry_path, true)
                    .context("failed to pin owned runtime; tree preserved")?;
                windows_private::validate_private_handle(&handle, true)
                    .context("owned runtime ACL/owner is unsafe; tree preserved")?;
                let current = windows_private::open_path_for_security(&entry_path, true)
                    .context("failed to verify owned runtime; tree preserved")?;
                validate_windows_file_identity(&handle, &current)
                    .context("owned runtime changed while pinning; tree preserved")?;

                let mut entries = 0usize;
                for runtime_entry in
                    fs::read_dir(&entry_path).context("failed to inspect owned runtime contents")?
                {
                    entries += 1;
                    if entries > 4_096 {
                        anyhow::bail!("owned runtime cleanup exceeds the 4096-entry safety limit");
                    }
                    let runtime_entry =
                        runtime_entry.context("failed to inspect owned runtime cleanup entry")?;
                    runtime_files.push(open_windows_cleanup_file(
                        &runtime_entry.path(),
                        "Jupyter runtime file",
                    )?);
                }
                runtime = Some(handle);
            }
            _ => anyhow::bail!("owned instance contains unrecognized entry {name}; tree preserved"),
        }
    }
    if !marker_seen {
        anyhow::bail!("private instance ownership marker is missing; replacement preserved");
    }
    Ok(WindowsOwnedInstanceTree {
        root,
        runtime,
        runtime_files,
        top_level_files,
    })
}

#[cfg(windows)]
pub(crate) fn remove_private_tree_windows(mut owned: WindowsOwnedInstanceTree) -> Result<()> {
    for file in &owned.runtime_files {
        windows_private::delete_open_path(file)
            .context("failed to remove Jupyter runtime file by handle")?;
    }
    owned.runtime_files.clear();
    if let Some(runtime) = owned.runtime.take() {
        windows_private::delete_open_path(&runtime)
            .context("failed to remove owned runtime directory by handle")?;
        drop(runtime);
    }
    for file in &owned.top_level_files {
        windows_private::delete_open_path(file)
            .context("failed to remove owned instance file by handle")?;
    }
    owned.top_level_files.clear();
    windows_private::delete_open_path(&owned.root)
        .context("failed to remove private instance directory by handle")
}

impl InstanceArtifacts {
    fn take_secret_handle(
        slot: &std::sync::Mutex<Option<fs::File>>,
        description: &str,
    ) -> Result<Option<fs::File>> {
        slot.lock()
            .map_err(|_| anyhow::anyhow!("{description} handle lock was poisoned"))
            .map(|mut handle| handle.take())
    }

    fn cleanup_secrets(&self) -> Result<()> {
        // Erase both exact create_new objects before consulting any path. A
        // live child can rename its instance directory, but it cannot make us
        // return early while either retained secret still has contents.
        let mut errors = Vec::new();
        let token_handle = match Self::take_secret_handle(&self.token_handle, "Jupyter token file")
        {
            Ok(Some(handle)) => Some(handle),
            Ok(None) => {
                errors.push("Jupyter token file handle was already released".to_string());
                None
            }
            Err(error) => {
                errors.push(format!("{error:#}"));
                None
            }
        };
        let config_handle =
            match Self::take_secret_handle(&self.config_handle, "Jupyter config file") {
                Ok(Some(handle)) => Some(handle),
                Ok(None) => {
                    errors.push("Jupyter config file handle was already released".to_string());
                    None
                }
                Err(error) => {
                    errors.push(format!("{error:#}"));
                    None
                }
            };
        if let Some(handle) = &token_handle {
            if let Err(error) = erase_owned_secret(handle, "Jupyter token file") {
                errors.push(format!("{error:#}"));
            }
        }
        if let Some(handle) = &config_handle {
            if let Err(error) = erase_owned_secret(handle, "Jupyter config file") {
                errors.push(format!("{error:#}"));
            }
        }

        #[cfg(windows)]
        let pins = (|| -> Result<(Vec<fs::File>, fs::File)> {
            let ancestors = pin_windows_instance_ancestors(&self.instance_dir)?;
            let instance = windows_private::pin_directory_for_cleanup(&self.instance_dir)
                .context("failed to pin private instance directory during secret cleanup")?;
            validate_owned_file_identity(&self.instance_identity, &instance).context(
                "private instance directory changed before secret cleanup; replacement preserved",
            )?;
            Ok((ancestors, instance))
        })();
        #[cfg(windows)]
        if let Err(error) = &pins {
            errors.push(format!("{error:#}"));
        }
        #[cfg(windows)]
        let paths_are_pinned = pins.is_ok();
        #[cfg(not(windows))]
        let paths_are_pinned = true;

        if paths_are_pinned {
            if let Some(handle) = &token_handle {
                if let Err(error) =
                    remove_owned_secret_file(&self.token_file, handle, "Jupyter token file")
                {
                    errors.push(format!("{error:#}"));
                }
            }
            if let Some(handle) = &config_handle {
                if let Err(error) =
                    remove_owned_secret_file(&self.config_file, handle, "Jupyter config file")
                {
                    errors.push(format!("{error:#}"));
                }
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(anyhow::anyhow!(errors.join("; ")))
        }
    }

    pub(crate) fn cleanup_all(&self) -> Result<()> {
        let mut errors = Vec::new();
        for (slot, description) in [
            (&self.token_handle, "Jupyter token file"),
            (&self.config_handle, "Jupyter config file"),
        ] {
            match Self::take_secret_handle(slot, description) {
                Ok(Some(handle)) => {
                    if let Err(error) = erase_owned_secret(&handle, description) {
                        errors.push(format!("{error:#}"));
                    }
                    // Close the retained handle before Windows checks whether
                    // the instance directory is empty and dispositions it.
                    drop(handle);
                }
                Ok(None) => {}
                Err(error) => errors.push(format!("{error:#}")),
            }
        }
        if let Err(error) = remove_private_tree(
            &self.instance_dir,
            &self.instance_id,
            Some(&self.instance_identity),
        ) {
            errors.push(format!("{error:#}"));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(anyhow::anyhow!(errors.join("; ")))
        }
    }
}

#[cfg(test)]
mod instance_cleanup_tests {
    use super::*;
    use tempfile::TempDir;

    fn artifacts(tmp: &TempDir, id: [u8; 16]) -> InstanceArtifacts {
        let store = RegistryStore::for_test(tmp.path().join("registry")).expect("test registry");
        create_instance_artifacts(
            &store,
            &id,
            "cleanup-test-token",
            &instance_id_to_base_path(&id),
            None,
        )
        .expect("instance artifacts")
    }

    #[test]
    fn cleanup_requires_the_exact_owner_marker() {
        let tmp = TempDir::new().expect("temp dir");
        let id = [0x31; 16];
        let artifacts = artifacts(&tmp, id);
        fs::write(
            artifacts.instance_dir.join(INSTANCE_OWNER_MARKER_NAME),
            instance_owner_marker(&[0x32; 16]),
        )
        .expect("replace marker contents");

        let error = artifacts
            .cleanup_all()
            .expect_err("mismatched owner must survive");
        assert!(error.to_string().contains("does not match"));
        assert!(artifacts.instance_dir.exists());
        fs::write(
            artifacts.instance_dir.join(INSTANCE_OWNER_MARKER_NAME),
            instance_owner_marker(&id),
        )
        .expect("restore marker");
        artifacts.cleanup_all().expect("owned cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_preserves_a_replacement_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().expect("temp dir");
        let id = [0x41; 16];
        let artifacts = artifacts(&tmp, id);
        let retained = tmp.path().join("retained-owned-instance");
        fs::rename(&artifacts.instance_dir, &retained).expect("retain owner");
        let unrelated = tmp.path().join("unrelated");
        fs::create_dir(&unrelated).expect("unrelated directory");
        fs::write(unrelated.join("sentinel"), b"preserve").expect("sentinel");
        symlink(&unrelated, &artifacts.instance_dir).expect("replacement symlink");

        let error = artifacts.cleanup_all().expect_err("symlink must survive");
        assert!(error.to_string().contains("symlink"));
        assert!(fs::symlink_metadata(&artifacts.instance_dir)
            .expect("replacement metadata")
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(unrelated.join("sentinel")).unwrap(), b"preserve");

        fs::remove_file(&artifacts.instance_dir).expect("remove test symlink");
        fs::rename(&retained, &artifacts.instance_dir).expect("restore owner");
        artifacts.cleanup_all().expect("owned cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_preserves_an_ordinary_directory_replacing_the_created_instance() {
        let tmp = TempDir::new().expect("temp dir");
        let id = [0x44; 16];
        let artifacts = artifacts(&tmp, id);
        let retained = tmp.path().join("retained-created-instance");
        fs::rename(&artifacts.instance_dir, &retained).expect("retain created instance");
        create_private_directory(&artifacts.instance_dir).expect("replacement directory");
        fs::write(artifacts.instance_dir.join("sentinel"), b"preserve")
            .expect("replacement sentinel");

        let error = artifacts
            .cleanup_all()
            .expect_err("ordinary replacement must survive");
        assert!(error.to_string().contains("not the created object"));
        assert_eq!(
            fs::read(artifacts.instance_dir.join("sentinel")).unwrap(),
            b"preserve"
        );
        assert!(retained.is_dir(), "created instance must remain retained");

        fs::remove_dir_all(&artifacts.instance_dir).expect("remove test replacement");
        fs::rename(&retained, &artifacts.instance_dir).expect("restore created instance");
        artifacts.cleanup_all().expect("owned cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn unix_quarantine_restores_a_replacement_selected_after_identity_capture() {
        let tmp = TempDir::new().expect("temp dir");
        let original = tmp.path().join("owned-directory");
        fs::create_dir(&original).expect("owned directory");
        let expected = fs::File::open(&original).expect("retain owned identity");
        let expected_identity = owned_file_identity(&expected).expect("capture owned identity");
        let retained = tmp.path().join("retained-owned-directory");
        fs::rename(&original, &retained).expect("retain exact directory");
        fs::create_dir(&original).expect("replacement directory");
        fs::write(original.join("sentinel"), b"preserve").expect("replacement sentinel");

        let error = quarantine_verified_unix_path(
            &original,
            &expected_identity,
            true,
            "owned directory fixture",
        )
        .expect_err("replacement identity must be restored");
        assert!(error.to_string().contains("changed before quarantine"));
        assert_eq!(fs::read(original.join("sentinel")).unwrap(), b"preserve");
        assert!(retained.is_dir());
    }

    /// Regression (lane-79): two duplicate stops race to clean one instance.
    /// The loser can pass validation, then lose the rename to the winner; it
    /// used to return without removing the `.gila-cleanup-*` container it had
    /// just created, and the stop still reported success, leaving that empty
    /// directory under `instances/`. Reproduced deterministically here: the
    /// winner has already moved the path away before the loser's rename.
    #[cfg(unix)]
    #[test]
    fn unix_quarantine_that_loses_the_rename_leaves_no_container_behind() {
        let tmp = TempDir::new().expect("temp dir");
        let original = tmp.path().join("owned-directory");
        fs::create_dir(&original).expect("owned directory");
        let expected = fs::File::open(&original).expect("retain owned identity");
        let expected_identity = owned_file_identity(&expected).expect("capture owned identity");
        fs::rename(&original, tmp.path().join("moved-by-the-winner"))
            .expect("concurrent winner moves the directory");

        let error = quarantine_verified_unix_path(
            &original,
            &expected_identity,
            true,
            "owned directory fixture",
        )
        .expect_err("a vanished path cannot be quarantined");
        assert!(
            error.to_string().contains("failed to quarantine"),
            "{error:#}"
        );
        let leftovers: Vec<_> = fs::read_dir(tmp.path())
            .expect("list parent")
            .map(|entry| entry.expect("entry").file_name())
            .filter(|name| name.to_string_lossy().starts_with(".gila-cleanup-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "leaked quarantine containers: {leftovers:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_preserves_a_symlink_replacing_an_owned_secret_file() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().expect("temp dir");
        let id = [0x43; 16];
        let artifacts = artifacts(&tmp, id);
        fs::remove_file(&artifacts.token_file).expect("remove owned token");
        let unrelated = tmp.path().join("unrelated-token-target");
        fs::write(&unrelated, b"preserve").expect("unrelated target");
        symlink(&unrelated, &artifacts.token_file).expect("replacement token symlink");

        let error = artifacts
            .cleanup_all()
            .expect_err("child symlink must survive");
        assert!(error.to_string().contains("symlink"));
        assert_eq!(fs::read(&unrelated).unwrap(), b"preserve");
        assert!(fs::symlink_metadata(&artifacts.token_file)
            .expect("replacement metadata")
            .file_type()
            .is_symlink());

        fs::remove_file(&artifacts.token_file).expect("remove test symlink");
        create_secure_file(
            &artifacts.token_file,
            b"cleanup-test-token",
            "restored token fixture",
        )
        .expect("restore token");
        artifacts.cleanup_all().expect("owned cleanup");
    }

    #[test]
    fn secret_cleanup_erases_the_created_file_and_preserves_a_regular_replacement() {
        let tmp = TempDir::new().expect("temp dir");
        let id = [0x45; 16];
        let artifacts = artifacts(&tmp, id);
        let retained = tmp.path().join("renamed-created-token");
        fs::rename(&artifacts.token_file, &retained).expect("rename created token");
        create_secure_file(
            &artifacts.token_file,
            b"unrelated replacement",
            "replacement token fixture",
        )
        .expect("replacement token");

        let error = artifacts
            .cleanup_secrets()
            .expect_err("regular replacement must survive");
        assert!(error.to_string().contains("not the created object"));
        assert_eq!(fs::metadata(&retained).unwrap().len(), 0);
        assert_eq!(
            fs::read(&artifacts.token_file).unwrap(),
            b"unrelated replacement"
        );
        assert!(
            !artifacts.config_file.exists(),
            "the other exact secret should still be removed"
        );

        fs::remove_file(&artifacts.token_file).expect("remove test replacement");
        fs::remove_file(&retained).expect("remove erased retained token");
        artifacts.cleanup_all().expect("owned cleanup");
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_preserves_a_replacement_directory_reparse_point() {
        use std::os::windows::fs::symlink_dir;

        let tmp = TempDir::new().expect("temp dir");
        let id = [0x42; 16];
        let artifacts = artifacts(&tmp, id);
        // Windows cannot rename a directory containing open descendant files,
        // but it can move those files with delete sharing. Every move of the
        // owner directory while `artifacts` holds the secrets open goes through
        // here, so the exact open secrets travel with it legally.
        let move_owner = |from: &Path, to: &Path| {
            for name in ["token", "jupyter_config.py"] {
                fs::rename(from.join(name), tmp.path().join(name)).expect("stage open secret");
            }
            fs::rename(from, to).expect("move owner directory");
            for name in ["token", "jupyter_config.py"] {
                fs::rename(tmp.path().join(name), to.join(name)).expect("move open secret back");
            }
        };
        let retained = tmp.path().join("retained-owned-instance");
        move_owner(&artifacts.instance_dir, &retained);
        let unrelated = tmp.path().join("unrelated");
        fs::create_dir(&unrelated).expect("unrelated directory");
        fs::write(unrelated.join("sentinel"), b"preserve").expect("sentinel");
        match symlink_dir(&unrelated, &artifacts.instance_dir) {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(1314) => {
                // Creating symlinks requires Developer Mode or
                // SeCreateSymbolicLinkPrivilege. The separate direct-handle
                // test below still covers safe exact-object deletion. The
                // secrets are still open here, so restore like the first move.
                move_owner(&retained, &artifacts.instance_dir);
                artifacts.cleanup_all().expect("owned cleanup");
                return;
            }
            Err(error) => panic!("unexpected symlink creation error: {error}"),
        }

        let error = artifacts
            .cleanup_all()
            .expect_err("reparse point must survive");
        assert!(error.to_string().contains("symlink") || error.to_string().contains("reparse"));
        assert_eq!(fs::read(unrelated.join("sentinel")).unwrap(), b"preserve");

        fs::remove_dir(&artifacts.instance_dir).expect("remove test reparse point");
        fs::rename(&retained, &artifacts.instance_dir).expect("restore owner");
        artifacts.cleanup_all().expect("owned cleanup");
    }

    #[cfg(windows)]
    #[test]
    fn windows_cleanup_deletes_the_open_identity_and_blocks_path_replacement() {
        let tmp = TempDir::new().expect("temp dir");
        let path = tmp.path().join("owned-file");
        create_secure_file(&path, b"owned", "owned fixture").expect("secure file");
        let opened = windows_private::open_path_for_delete(&path, false).expect("delete handle");
        let replacement = tmp.path().join("replacement");
        create_secure_file(&replacement, b"replacement", "replacement fixture")
            .expect("replacement");
        let moved = tmp.path().join("moved-owned-file");
        assert!(
            fs::rename(&path, &moved).is_err(),
            "delete-exclusive handle must prevent a same-path replacement"
        );
        windows_private::delete_open_path(&opened).expect("delete exact handle");
        drop(opened);
        assert!(!path.exists());
        assert_eq!(fs::read(&replacement).unwrap(), b"replacement");
    }

    #[cfg(windows)]
    #[test]
    fn windows_cleanup_pins_every_managed_ancestor_against_replacement() {
        let tmp = TempDir::new().expect("temp dir");
        let id = [0x63; 16];
        let artifacts = artifacts(&tmp, id);
        let pins = pin_windows_instance_ancestors(&artifacts.instance_dir).expect("ancestor pins");
        assert_eq!(pins.len(), 3);
        let instances = artifacts.instance_dir.parent().unwrap();
        let moved = tmp.path().join("moved-instances");
        assert!(
            fs::rename(instances, &moved).is_err(),
            "pinned managed ancestor must not be renameable"
        );
        drop(pins);
        artifacts.cleanup_all().expect("owned cleanup");
    }

    #[cfg(windows)]
    #[test]
    fn windows_private_open_rejects_an_unprivileged_directory_junction() {
        let tmp = TempDir::new().expect("temp dir");
        let target = tmp.path().join("junction-target");
        let junction = tmp.path().join("junction");
        fs::create_dir(&target).expect("junction target");
        use std::os::windows::process::CommandExt;
        let system_root = std::env::var_os("SYSTEMROOT").expect("SYSTEMROOT");
        // cmd.exe re-parses its whole command line, argv[0] included, so the
        // program path uses only backslashes, and the two paths reach mklink
        // through quoted environment expansions instead of argv quoting.
        let output = Command::new(PathBuf::from(system_root).join("System32").join("cmd.exe"))
            .env("GILA_TEST_JUNCTION", &junction)
            .env("GILA_TEST_JUNCTION_TARGET", &target)
            .raw_arg(r#"/D /C mklink /J "%GILA_TEST_JUNCTION%" "%GILA_TEST_JUNCTION_TARGET%""#)
            .output()
            .expect("launch mklink junction");
        assert!(
            output.status.success(),
            "mklink /J failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let error = windows_private::open_path_for_security(&junction, true)
            .expect_err("directory junction must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        fs::remove_dir(&junction).expect("remove junction without traversal");
    }

    #[test]
    fn runtime_directory_entry_work_has_an_exact_cap() {
        let tmp = TempDir::new().expect("temp dir");
        let id = [0x51; 16];
        let artifacts = artifacts(&tmp, id);
        for index in 0..RUNTIME_DIRECTORY_ENTRY_CAP {
            create_secure_file(
                &artifacts.runtime_dir.join(format!("noise-{index:04}")),
                b"noise",
                "runtime noise fixture",
            )
            .expect("noise entry");
        }
        assert!(matches!(
            discover_runtime_endpoint(
                &artifacts.runtime_dir,
                "cleanup-test-token",
                &instance_id_to_base_path(&id),
                "127.0.0.1".parse().unwrap(),
            )
            .expect("exact entry cap"),
            RuntimeDiscovery::Pending
        ));
        create_secure_file(
            &artifacts.runtime_dir.join("noise-over-cap"),
            b"noise",
            "runtime noise fixture",
        )
        .expect("over-cap entry");
        let error = discover_runtime_endpoint(
            &artifacts.runtime_dir,
            "cleanup-test-token",
            &instance_id_to_base_path(&id),
            "127.0.0.1".parse().unwrap(),
        )
        .err()
        .expect("entry flood rejected");
        assert!(error.to_string().contains("entry work limit"));
        artifacts.cleanup_all().expect("owned cleanup");
    }
}

pub(crate) const RUNTIME_FILE_SIZE_CAP: u64 = 64 * 1024;
/// Bound hostile or broken runtime-directory work before inspecting metadata.
pub(crate) const RUNTIME_DIRECTORY_ENTRY_CAP: usize = 256;

#[derive(Debug, Deserialize)]
struct RuntimeServerFile {
    base_url: String,
    pid: u64,
    port: u64,
    token: String,
    url: String,
}

pub(crate) enum RuntimeDiscovery {
    Pending,
    Ready(JupyterEndpoint, u32),
}

pub(crate) fn runtime_file_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
        return false;
    };
    (name.starts_with("jpserver-") || name.starts_with("nbserver-")) && name.ends_with(".json")
}

pub(crate) fn runtime_file_pid(path: &Path) -> Option<u32> {
    let name = path.file_name()?.to_str()?;
    let stem = name
        .strip_prefix("jpserver-")
        .or_else(|| name.strip_prefix("nbserver-"))?
        .strip_suffix(".json")?;
    stem.parse::<u32>().ok().filter(|pid| *pid != 0)
}

pub(crate) fn validate_private_directory(path: &Path, description: &str) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("failed to inspect {description} directory"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        anyhow::bail!("{description} must be a regular non-symlink directory");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o777 != 0o700 {
            anyhow::bail!("{description} directory must have mode 0700");
        }
    }
    #[cfg(windows)]
    {
        windows_private::enforce_private_path(path, true).with_context(|| {
            format!("failed to enforce private Windows ACL on {description} directory")
        })?;
    }
    Ok(())
}

pub(crate) fn discover_runtime_endpoint(
    runtime_dir: &Path,
    expected_token: &str,
    expected_base_path: &str,
    expected_ip: IpAddr,
) -> Result<RuntimeDiscovery> {
    validate_private_directory(runtime_dir, "Jupyter runtime")?;
    let mut candidates = Vec::new();
    let mut entries_seen = 0usize;
    for entry in
        fs::read_dir(runtime_dir).context("failed to read private Jupyter runtime directory")?
    {
        entries_seen += 1;
        if entries_seen > RUNTIME_DIRECTORY_ENTRY_CAP {
            anyhow::bail!(
                "Jupyter runtime directory exceeds the {RUNTIME_DIRECTORY_ENTRY_CAP}-entry work limit"
            );
        }
        let entry = entry.context("failed to inspect Jupyter runtime directory entry")?;
        if runtime_file_name(&entry.path()) {
            candidates.push(entry.path());
            if candidates.len() > 1 {
                anyhow::bail!(
                    "expected exactly one Jupyter runtime server file, found more than one"
                );
            }
        }
    }
    if candidates.is_empty() {
        return Ok(RuntimeDiscovery::Pending);
    }
    let path = &candidates[0];
    let filename_pid = runtime_file_pid(path)
        .context("Jupyter runtime server filename must contain a positive numeric pid")?;
    let path_metadata =
        fs::symlink_metadata(path).context("failed to inspect Jupyter runtime file")?;
    if path_metadata.file_type().is_symlink() || !path_metadata.is_file() {
        anyhow::bail!("Jupyter runtime server file must be a regular non-symlink file");
    }
    if path_metadata.len() > RUNTIME_FILE_SIZE_CAP {
        anyhow::bail!("Jupyter runtime server file exceeds the 64 KiB limit");
    }
    #[cfg(windows)]
    let mut file = windows_private::enforce_private_path(path, false)
        .context("failed to securely open Jupyter runtime server file")?;
    #[cfg(not(windows))]
    let mut file = fs::OpenOptions::new()
        .read(true)
        .open(path)
        .context("failed to open Jupyter runtime server file")?;
    let opened_metadata = file
        .metadata()
        .context("failed to inspect opened runtime file")?;
    validate_file_identity(&path_metadata, &opened_metadata)
        .context("Jupyter runtime file changed while opening")?;
    let mut bytes = Vec::with_capacity(usize::try_from(path_metadata.len()).unwrap_or(0));
    (&mut file)
        .take(RUNTIME_FILE_SIZE_CAP + 1)
        .read_to_end(&mut bytes)
        .context("failed to read Jupyter runtime server file")?;
    let final_path_metadata =
        fs::symlink_metadata(path).context("failed to re-inspect Jupyter runtime file")?;
    if final_path_metadata.file_type().is_symlink() || !final_path_metadata.is_file() {
        anyhow::bail!("Jupyter runtime server file changed into a non-regular file");
    }
    validate_file_identity(&opened_metadata, &final_path_metadata)
        .context("Jupyter runtime file changed while reading")?;
    #[cfg(windows)]
    {
        let final_handle = windows_private::open_path_for_security(path, false)
            .context("failed to re-open Jupyter runtime server file without reparsing")?;
        validate_windows_file_identity(&file, &final_handle)
            .context("Jupyter runtime file changed while reading")?;
    }
    if bytes.len() as u64 > RUNTIME_FILE_SIZE_CAP {
        anyhow::bail!("Jupyter runtime server file grew beyond the 64 KiB limit");
    }
    let runtime: RuntimeServerFile = match serde_json::from_slice(&bytes) {
        Ok(runtime) => runtime,
        Err(error) if error.is_eof() => return Ok(RuntimeDiscovery::Pending),
        Err(error) => return Err(error).context("malformed Jupyter runtime server JSON"),
    };
    if runtime.token != expected_token {
        anyhow::bail!("Jupyter runtime token does not exactly match the expected token");
    }
    if runtime.base_url != expected_base_path {
        anyhow::bail!(
            "Jupyter runtime base_url mismatch: expected {expected_base_path}, got {}",
            runtime.base_url
        );
    }
    let port = u16::try_from(runtime.port).context("Jupyter runtime port is not a nonzero u16")?;
    if port == 0 {
        anyhow::bail!("Jupyter runtime port must not be zero");
    }
    let pid = u32::try_from(runtime.pid).context("Jupyter runtime pid is not a positive u32")?;
    if pid == 0 {
        anyhow::bail!("Jupyter runtime pid must not be zero");
    }
    if pid != filename_pid {
        anyhow::bail!("Jupyter runtime filename pid does not match its JSON pid field");
    }
    let parsed = url::Url::parse(&runtime.url).context("Jupyter runtime URL is invalid")?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        anyhow::bail!("Jupyter runtime URL has an unsafe scheme or authority component");
    }
    let ip = typed_loopback_host(&parsed)?;
    if ip != expected_ip {
        anyhow::bail!("Jupyter runtime URL host does not match the controlled bind address");
    }
    let url_port =
        explicit_port(&runtime.url).context("Jupyter runtime URL needs an explicit port")?;
    if url_port != port {
        anyhow::bail!("Jupyter runtime URL port does not match its numeric port field");
    }
    if parsed.path() != expected_base_path {
        anyhow::bail!("Jupyter runtime URL does not use the exact instance base path");
    }

    Ok(RuntimeDiscovery::Ready(
        JupyterEndpoint {
            url: runtime.url,
            host: ip.to_string(),
            port,
            token: runtime.token,
        },
        pid,
    ))
}

/// Default bound on how long `start` waits for the spawned server to answer an
/// authenticated readiness probe.
pub(crate) const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
/// Operator override for [`STARTUP_TIMEOUT`], in whole seconds, read once per
/// `start`; for hosts too loaded to bring Jupyter up inside the default.
pub(crate) const STARTUP_TIMEOUT_ENV: &str = "GILA_JUPYTER_STARTUP_TIMEOUT_SECS";
pub(crate) const STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(100);
pub(crate) const STARTUP_HTTP_TIMEOUT: Duration = Duration::from_millis(500);
pub(crate) const LIFECYCLE_HTTP_TIMEOUT: Duration = Duration::from_secs(5);
/// A kernels response is diagnostic lifecycle data, not an unbounded notebook
/// payload. Eight list workers can therefore retain at most 512 KiB of response
/// bodies in aggregate before decoding.
pub(crate) const LIFECYCLE_JSON_BODY_CAP: usize = 64 * 1024;
/// Default aggregate deadline for one `list`: probes still outstanding when it
/// passes are reported as having missed it.
pub(crate) const LIST_AGGREGATE_TIMEOUT: Duration = Duration::from_secs(3);
/// Operator override for [`LIST_AGGREGATE_TIMEOUT`], in whole seconds, read once
/// per `list`.
pub(crate) const LIST_TIMEOUT_ENV: &str = "GILA_JUPYTER_LIST_TIMEOUT_SECS";
pub(crate) const LIST_PROBE_CONCURRENCY: usize = 8;
// Winsock retries refused loopback connects before reporting WSAECONNREFUSED
// (about two seconds on native Windows). Restarting every 250 ms prevents a
// definitive refusal forever. A timeout remains ambiguous on every platform.
#[cfg(windows)]
pub(crate) const LISTENER_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(not(windows))]
pub(crate) const LISTENER_CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
pub(crate) const SHUTDOWN_CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const DUPLICATE_STOP_RACE_TIMEOUT: Duration = Duration::from_millis(750);

pub(crate) fn lifecycle_http_client(timeout: Duration) -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(timeout)
        .connect_timeout(timeout.min(Duration::from_secs(1)))
        // Registry URLs are typed loopback endpoints. Never route the
        // authentication token through HTTP(S)/ALL_PROXY environment state.
        .no_proxy()
        // A registered loopback endpoint must never redirect a privileged
        // authenticated request to a different origin.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("failed to build Jupyter HTTP client")
}

pub(crate) fn bounded_text(text: impl AsRef<str>, cap: usize) -> String {
    let text = text.as_ref();
    if text.len() <= cap {
        return text.to_string();
    }
    const PREFIX: &str = "[...truncated...] ";
    if cap <= PREFIX.len() {
        return PREFIX[..cap].to_string();
    }
    let suffix_cap = cap - PREFIX.len();
    let mut start = text.len() - suffix_cap;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!("{PREFIX}{}", &text[start..])
}

pub(crate) fn form_urlencoded_secret(secret: &str) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer.append_pair("secret", secret);
    serializer
        .finish()
        .strip_prefix("secret=")
        .unwrap_or_default()
        .to_string()
}

pub(crate) fn percent_hex_case(value: &str, uppercase: bool) -> String {
    let mut encoded = value.as_bytes().to_vec();
    let mut index = 0;
    while index + 2 < encoded.len() {
        if encoded[index] == b'%'
            && encoded[index + 1].is_ascii_hexdigit()
            && encoded[index + 2].is_ascii_hexdigit()
        {
            encoded[index + 1] = if uppercase {
                encoded[index + 1].to_ascii_uppercase()
            } else {
                encoded[index + 1].to_ascii_lowercase()
            };
            encoded[index + 2] = if uppercase {
                encoded[index + 2].to_ascii_uppercase()
            } else {
                encoded[index + 2].to_ascii_lowercase()
            };
            index += 3;
        } else {
            index += 1;
        }
    }
    String::from_utf8(encoded).expect("URL encodings are ASCII")
}

pub(crate) fn fully_percent_encoded_secret(secret: &str) -> String {
    use std::fmt::Write as _;

    let mut encoded = String::with_capacity(secret.len().saturating_mul(3));
    for byte in secret.as_bytes() {
        let _ = write!(encoded, "%{byte:02X}");
    }
    encoded
}

pub(crate) fn standard_percent_encoded_secret(secret: &str) -> String {
    use std::fmt::Write as _;

    let mut encoded = String::with_capacity(secret.len().saturating_mul(3));
    for byte in secret.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(*byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

pub(crate) fn secret_representations(secret: &str) -> Vec<String> {
    if secret.is_empty() {
        return Vec::new();
    }
    let standard = standard_percent_encoded_secret(secret);
    let form = form_urlencoded_secret(secret);
    let fully_encoded = fully_percent_encoded_secret(secret);
    let mut variants = HashSet::new();
    variants.insert(secret.to_string());
    for encoded in [standard, form, fully_encoded] {
        variants.insert(encoded.clone());
        variants.insert(percent_hex_case(&encoded, false));
        variants.insert(percent_hex_case(&encoded, true));
    }
    let mut variants: Vec<_> = variants
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect();
    variants.sort_by_key(|value| std::cmp::Reverse(value.len()));
    variants
}

#[derive(Debug)]
pub(crate) struct DiagnosticSecretRedactor {
    literal_patterns: Vec<String>,
    percent_patterns: Vec<String>,
}

impl DiagnosticSecretRedactor {
    pub(crate) fn new<'a>(secrets: impl IntoIterator<Item = &'a str>) -> Self {
        let mut literal_patterns = HashSet::new();
        let mut percent_patterns = HashSet::new();
        for secret in secrets {
            for pattern in secret_representations(secret) {
                if pattern.contains('%') {
                    // Only the two hexadecimal nibbles following '%' are
                    // case-insensitive. Normalizing those exact positions
                    // covers mixed encodings without weakening the case of
                    // ordinary secret bytes.
                    percent_patterns.insert(normalize_percent_hex_nibbles(&pattern));
                } else {
                    literal_patterns.insert(pattern);
                }
            }
        }
        let mut literal_patterns: Vec<_> = literal_patterns.into_iter().collect();
        literal_patterns.sort_by_key(|value| std::cmp::Reverse(value.len()));
        let mut percent_patterns: Vec<_> = percent_patterns.into_iter().collect();
        percent_patterns.sort_by_key(|value| std::cmp::Reverse(value.len()));
        Self {
            literal_patterns,
            percent_patterns,
        }
    }

    #[cfg(test)]
    pub(crate) fn redact(&self, text: &str) -> String {
        self.redact_from(text, 0)
    }

    /// Redact matches against the retained overlap, but emit only the raw
    /// suffix beginning at `visible_start`. Redaction shrinkage must never pull
    /// earlier raw bytes into the operator-visible tail.
    fn redact_from(&self, text: &str, visible_start: usize) -> String {
        let percent_normalized = normalize_percent_hex_nibbles(text);
        let mut matches = Vec::new();
        for pattern in &self.literal_patterns {
            matches.extend(
                text.match_indices(pattern.as_str())
                    .map(|(start, value)| (start, start + value.len())),
            );
        }
        for pattern in &self.percent_patterns {
            matches.extend(
                percent_normalized
                    .match_indices(pattern.as_str())
                    .map(|(start, value)| (start, start + value.len())),
            );
        }
        if matches.is_empty() {
            return text[visible_start..].to_string();
        }
        matches.sort_unstable_by_key(|(start, end)| (*start, std::cmp::Reverse(*end)));
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(matches.len());
        for (start, end) in matches {
            if let Some((_, prior_end)) = merged.last_mut() {
                if start <= *prior_end {
                    *prior_end = (*prior_end).max(end);
                    continue;
                }
            }
            merged.push((start, end));
        }
        let mut redacted = String::with_capacity(text.len().saturating_sub(visible_start));
        let mut cursor = visible_start;
        for (start, end) in merged {
            if end <= visible_start {
                continue;
            }
            if start < visible_start {
                redacted.push_str("<redacted>");
                cursor = end;
                continue;
            }
            redacted.push_str(&text[cursor..start]);
            redacted.push_str("<redacted>");
            cursor = end;
        }
        redacted.push_str(&text[cursor..]);
        redacted
    }
}

pub(crate) fn normalize_percent_hex_nibbles(value: &str) -> String {
    let mut normalized = value.as_bytes().to_vec();
    let mut index = 0usize;
    while index + 2 < normalized.len() {
        if normalized[index] == b'%'
            && normalized[index + 1].is_ascii_hexdigit()
            && normalized[index + 2].is_ascii_hexdigit()
        {
            normalized[index + 1] = normalized[index + 1].to_ascii_lowercase();
            normalized[index + 2] = normalized[index + 2].to_ascii_lowercase();
            index += 3;
        } else {
            index += 1;
        }
    }
    String::from_utf8(normalized).expect("percent normalization preserves UTF-8")
}

pub(crate) fn redacted_log_tail(
    scanner: &IncrementalLogScanner,
    redactor: &DiagnosticSecretRedactor,
) -> String {
    let tail = String::from_utf8_lossy(scanner.diagnostic_tail());
    let mut visible_start = tail.len().saturating_sub(LOG_DIAGNOSTIC_TAIL_CAP);
    while !tail.is_char_boundary(visible_start) {
        visible_start += 1;
    }
    let redacted = redactor.redact_from(&tail, visible_start);
    bounded_text(redacted, LOG_DIAGNOSTIC_TAIL_CAP)
}

pub(crate) fn authorization_header(token: &str) -> Result<reqwest::header::HeaderValue> {
    if token.is_empty() {
        anyhow::bail!("Jupyter authentication token must not be empty");
    }
    if token.len() > AUTH_SECRET_INPUT_CAP {
        anyhow::bail!(
            "Jupyter authentication token exceeds the {AUTH_SECRET_INPUT_CAP}-byte limit"
        );
    }
    reqwest::header::HeaderValue::from_str(&format!("token {token}"))
        .context("Jupyter token contains bytes that are invalid in an HTTP authorization header")
}

pub(crate) fn validate_auth_input(value: &str, description: &str) -> Result<()> {
    if value.is_empty() {
        anyhow::bail!("{description} must not be empty");
    }
    if value.len() > AUTH_SECRET_INPUT_CAP {
        anyhow::bail!("{description} exceeds the {AUTH_SECRET_INPUT_CAP}-byte limit");
    }
    Ok(())
}

pub(crate) fn decode_bounded_lifecycle_json<T>(
    mut response: reqwest::blocking::Response,
    description: &str,
) -> std::result::Result<T, String>
where
    T: serde::de::DeserializeOwned,
{
    if declared_length_exceeds_lifecycle_cap(&response) {
        return Err(lifecycle_body_cap_error(description));
    }
    let mut body = Vec::with_capacity(
        response
            .content_length()
            .and_then(|length| usize::try_from(length).ok())
            .unwrap_or(0)
            .min(LIFECYCLE_JSON_BODY_CAP),
    );
    response
        .by_ref()
        .take(LIFECYCLE_JSON_BODY_CAP as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|error| format!("failed to read {description} response: {error}"))?;
    if body.len() > LIFECYCLE_JSON_BODY_CAP {
        return Err(lifecycle_body_cap_error(description));
    }
    serde_json::from_slice(&body).map_err(|error| {
        format!(
            "{description} returned malformed JSON: {}",
            bounded_text(error.to_string(), 512)
        )
    })
}

pub(crate) fn failed_start(
    error: impl Into<String>,
    pid: u32,
    log_path: String,
) -> JupyterServerResult {
    JupyterServerResult {
        success: false,
        handle_id: None,
        url: None,
        pid: Some(pid),
        port: None,
        token: None,
        log_path: Some(log_path),
        error: Some(error.into()),
    }
}

pub(crate) fn rollback_start_with_artifacts(
    guard: StartupGuard,
    artifacts: &InstanceArtifacts,
    cause: anyhow::Error,
) -> anyhow::Error {
    let process_result = guard.rollback();
    let artifact_result = artifacts.cleanup_all();
    match (process_result, artifact_result) {
        (Ok(()), Ok(())) => cause,
        (Err(process), Ok(())) => anyhow::anyhow!(
            "{cause:#}; process-tree rollback also failed and may require operator cleanup: {process}"
        ),
        (Ok(()), Err(artifacts)) => {
            anyhow::anyhow!("{cause:#}; private runtime cleanup also failed: {artifacts:#}")
        }
        (Err(process), Err(artifacts)) => anyhow::anyhow!(
            "{cause:#}; process-tree rollback failed: {process}; private runtime cleanup failed: {artifacts:#}"
        ),
    }
}

pub(crate) fn failed_start_with_artifact_rollback(
    guard: StartupGuard,
    artifacts: &InstanceArtifacts,
    error: impl Into<String>,
    pid: u32,
    log_path: String,
) -> JupyterServerResult {
    let cause = anyhow::anyhow!(error.into());
    failed_start(
        rollback_start_with_artifacts(guard, artifacts, cause).to_string(),
        pid,
        log_path,
    )
}

pub(crate) fn lifecycle_body_cap_error(description: &str) -> String {
    format!(
        "{description} response exceeds the {LIFECYCLE_JSON_BODY_CAP}-byte lifecycle body limit"
    )
}

pub(crate) fn declared_length_exceeds_lifecycle_cap(
    response: &reqwest::blocking::Response,
) -> bool {
    response
        .content_length()
        .is_some_and(|length| length > LIFECYCLE_JSON_BODY_CAP as u64)
}

/// Why one startup readiness probe did not find the server ready.
#[derive(Debug)]
pub(crate) enum ReadinessMiss {
    /// Not ready yet (refused, timed out, non-2xx, unreadable body): probe
    /// again until the startup deadline.
    Retry(String),
    /// The authenticated endpoint answered 2xx with a declared body over the
    /// lifecycle cap. Probing again gets the same answer, so startup rolls back
    /// now instead of spending the whole deadline and reporting whichever probe
    /// happened to be last.
    Reject(String),
}

pub(crate) fn startup_endpoint_ready(
    client: &reqwest::blocking::Client,
    endpoint: &JupyterEndpoint,
) -> std::result::Result<(), ReadinessMiss> {
    let base_url = url::Url::parse(&endpoint.url).map_err(|error| {
        ReadinessMiss::Retry(format!(
            "validated startup URL could not be reopened: {error}"
        ))
    })?;
    let kernels_url = api_url(&base_url, "api/kernels");
    let authorization = authorization_header(&endpoint.token)
        .map_err(|error| ReadinessMiss::Retry(error.to_string()))?;
    match client
        .get(kernels_url)
        .header("Authorization", authorization)
        .send()
    {
        Ok(response) if response.status().is_success() => {
            if declared_length_exceeds_lifecycle_cap(&response) {
                return Err(ReadinessMiss::Reject(lifecycle_body_cap_error(
                    "readiness endpoint",
                )));
            }
            decode_bounded_lifecycle_json::<Vec<KernelInfo>>(response, "readiness endpoint")
                .map(|_| ())
                .map_err(ReadinessMiss::Retry)
        }
        Ok(response) => Err(ReadinessMiss::Retry(format!(
            "readiness endpoint returned HTTP {}",
            response.status()
        ))),
        Err(error) if error.is_timeout() => Err(ReadinessMiss::Retry(
            "readiness request timed out".to_string(),
        )),
        Err(error) => Err(ReadinessMiss::Retry(format!(
            "readiness connection failed: {error}"
        ))),
    }
}

/// Start a durable Jupyter server.
///
/// Parameters, the registry, secure log handles, command, and HTTP client are
/// validated before spawn. After spawn, `StartupGuard` owns the complete tree
/// until a typed-loopback announcement with the exact expected token passes an
/// authenticated readiness probe and one allocate+insert registry transaction
/// commits atomically.
pub fn start_server(params: JupyterServerParams) -> Result<JupyterServerResult> {
    let JupyterServerParams {
        working_dir,
        port,
        host,
        token,
        password_hash,
        password,
        open_browser,
        extra_args,
    } = params;

    let working_dir = fs::canonicalize(
        working_dir
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(".")),
    )
    .context("failed to resolve Jupyter working directory")?;
    if !fs::metadata(&working_dir)
        .context("failed to inspect Jupyter working directory")?
        .is_dir()
    {
        anyhow::bail!(
            "Jupyter working directory is not a directory: {}",
            working_dir.display()
        );
    }

    let requested_port = port.unwrap_or(8888);
    let host = host.unwrap_or_else(|| "127.0.0.1".to_string());
    if !is_loopback(&host) {
        anyhow::bail!("refusing Jupyter host '{host}': use a typed IPv4 or IPv6 loopback address");
    }
    let expected_host_ip: IpAddr = host
        .parse()
        .context("failed to parse typed Jupyter loopback host")?;
    let extra_args = extra_args.unwrap_or_default();
    let parsed_extra = parse_extra_args(&extra_args).context("invalid extra Jupyter arguments")?;
    let expected_default_url = parsed_extra
        .default_url
        .unwrap_or_else(|| CONTROLLED_DEFAULT_URL.to_string());
    for (value, description) in [
        (token.as_deref(), "Jupyter authentication token"),
        (password.as_deref(), "Jupyter plaintext password"),
        (password_hash.as_deref(), "Jupyter password hash"),
    ] {
        if let Some(value) = value {
            validate_auth_input(value, description)?;
        }
    }
    if token.is_none()
        && password.is_none()
        && password_hash.is_none()
        && !matches!(open_browser, Some(true))
    {
        anyhow::bail!(
            "headless Jupyter start requires --token, --password, or --password-hash; use --open-browser to let Gila generate private browser authentication"
        );
    }
    let token = token.unwrap_or_else(|| {
        use rand::Rng;
        rand::thread_rng()
            .sample_iter(&rand::distributions::Alphanumeric)
            .take(32)
            .map(char::from)
            .collect()
    });
    // Reject control characters/header-invalid bytes before any child exists.
    let _authorization = authorization_header(&token)?;

    let mut instance_id = [0u8; 16];
    {
        use rand::RngCore;
        rand::thread_rng().fill_bytes(&mut instance_id);
    }
    let instance_base_path = instance_id_to_base_path(&instance_id);

    let password_hash = match (password_hash, password.as_deref()) {
        (Some(hash), _) => Some(hash),
        (None, Some(plaintext)) => Some(hash_password(plaintext)?),
        (None, None) => None,
    };
    let diagnostic_redactor = DiagnosticSecretRedactor::new(
        [
            Some(token.as_str()),
            password.as_deref(),
            password_hash.as_deref(),
        ]
        .into_iter()
        .flatten(),
    );

    let startup_timeout = seconds_override(
        STARTUP_TIMEOUT_ENV,
        std::env::var_os(STARTUP_TIMEOUT_ENV).as_deref(),
        STARTUP_TIMEOUT,
    )?;
    // Validate the current on-disk schema/corruption state before creating a
    // process. This read-only snapshot releases its lock immediately.
    let store = RegistryStore::new().context("failed to initialize Jupyter registry")?;
    let _validated_snapshot = store
        .snapshot()
        .context("failed to validate Jupyter registry before start")?;
    let http_client = lifecycle_http_client(STARTUP_HTTP_TIMEOUT)?;
    let LogHandles {
        stdout_append,
        stderr_append,
        read_handle,
        log_path,
    } = store.create_start_log()?;

    let artifacts = create_instance_artifacts(
        &store,
        &instance_id,
        &token,
        &instance_base_path,
        password_hash.as_deref(),
    )
    .context("failed to create private Jupyter instance state")?;

    use crate::gila_pixi;
    let mut command = if gila_pixi::has_pixi_manifest(&working_dir) {
        let mut command = Command::new("pixi");
        command
            .arg("run")
            .arg("--executable")
            .arg("jupyter")
            .arg("notebook");
        command
    } else {
        let (launcher, launcher_args) = detect_and_wrap_jupyter_cmd(&working_dir);
        let mut command = Command::new(launcher);
        command.args(launcher_args).arg("notebook");
        command
    };

    command.args(&parsed_extra.forwarded);
    if !matches!(open_browser, Some(true)) {
        command.arg("--no-browser");
    }
    command
        // This final Gila-controlled option selects the only config file. The
        // public extra-arg parser rejects config/base/runtime/display aliases.
        .arg("--config")
        .arg(&artifacts.config_file)
        .arg("--NotebookApp.default_url")
        .arg(&expected_default_url)
        .arg("--ServerApp.default_url")
        .arg(&expected_default_url)
        .arg("--JupyterNotebookApp.default_url")
        .arg(&expected_default_url)
        .arg("--port")
        .arg(requested_port.to_string())
        .arg("--ip")
        .arg(&host)
        .current_dir(&working_dir)
        .env_clear();
    copy_safe_child_environment(&mut command);
    command
        .env("JUPYTER_TOKEN_FILE", &artifacts.token_file)
        .env("JUPYTER_RUNTIME_DIR", &artifacts.runtime_dir);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_append))
        .stderr(Stdio::from(stderr_append));

    let mut guard = match StartupGuard::spawn(command) {
        Ok(guard) => guard,
        Err(error) => {
            let cause = anyhow::Error::new(error)
                .context("failed to start Jupyter server; is Jupyter installed?");
            return match artifacts.cleanup_all() {
                Ok(()) => Err(cause),
                Err(cleanup) => Err(anyhow::anyhow!(
                    "{cause:#}; private instance cleanup also failed: {cleanup:#}"
                )),
            };
        }
    };
    let pid = guard.id();
    let mut scanner = IncrementalLogScanner::new(read_handle);
    let mut last_probe_error: Option<String> = None;
    let deadline = Instant::now() + startup_timeout;

    let (endpoint, runtime_pid) = loop {
        match scanner.poll_lines() {
            Ok(_) => {}
            Err(error) => {
                return Ok(failed_start_with_artifact_rollback(
                    guard,
                    &artifacts,
                    format!("failed to scan durable Jupyter log: {error}"),
                    pid,
                    log_path,
                ));
            }
        }
        match discover_runtime_endpoint(
            &artifacts.runtime_dir,
            &token,
            &instance_base_path,
            expected_host_ip,
        ) {
            Ok(RuntimeDiscovery::Ready(candidate, runtime_pid)) => {
                match startup_endpoint_ready(&http_client, &candidate) {
                    Ok(()) => {
                        break (candidate, runtime_pid);
                    }
                    Err(ReadinessMiss::Retry(error)) => last_probe_error = Some(error),
                    Err(ReadinessMiss::Reject(error)) => {
                        let diagnostic = redacted_log_tail(&scanner, &diagnostic_redactor);
                        return Ok(failed_start_with_artifact_rollback(
                            guard,
                            &artifacts,
                            format!(
                                "rejected Jupyter readiness response: {error}; durable log tail:\n{diagnostic}"
                            ),
                            pid,
                            log_path,
                        ));
                    }
                }
            }
            Ok(RuntimeDiscovery::Pending) => {}
            Err(error) => {
                let diagnostic = redacted_log_tail(&scanner, &diagnostic_redactor);
                return Ok(failed_start_with_artifact_rollback(
                    guard,
                    &artifacts,
                    format!(
                        "rejected Jupyter runtime metadata: {error:#}; durable log tail:\n{diagnostic}"
                    ),
                    pid,
                    log_path,
                ));
            }
        }

        match guard.try_wait() {
            Ok(Some(status)) => {
                let diagnostic = redacted_log_tail(&scanner, &diagnostic_redactor);
                let probe = last_probe_error
                    .as_deref()
                    .unwrap_or("no valid endpoint candidate was announced");
                return Ok(failed_start_with_artifact_rollback(
                    guard,
                    &artifacts,
                    format!(
                        "Jupyter exited during startup with status {status}; last readiness result: {probe}; durable log tail:\n{diagnostic}"
                    ),
                    pid,
                    log_path,
                ));
            }
            Err(error) => {
                return Ok(failed_start_with_artifact_rollback(
                    guard,
                    &artifacts,
                    format!("failed to inspect Jupyter child during startup: {error}"),
                    pid,
                    log_path,
                ));
            }
            Ok(None) => {}
        }

        if Instant::now() >= deadline {
            let diagnostic = redacted_log_tail(&scanner, &diagnostic_redactor);
            let probe = last_probe_error
                .as_deref()
                .unwrap_or("no complete runtime server file was discovered");
            return Ok(failed_start_with_artifact_rollback(
                guard,
                &artifacts,
                format!(
                    "Jupyter did not become ready within {} seconds ({probe}); durable log tail:\n{diagnostic}",
                    startup_timeout.as_secs()
                ),
                pid,
                log_path,
            ));
        }
        thread::sleep(STARTUP_POLL_INTERVAL);
    };

    let registration = (|| -> Result<u64> {
        let registered_at_unix_ms = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .context("system clock is before the Unix epoch")?
                .as_millis(),
        )
        .context("registration timestamp exceeds u64 milliseconds")?;

        // Allocation and insertion deliberately share this single short
        // transaction after readiness.
        let mut transaction = store
            .begin_transaction()
            .context("failed to open registry transaction for ready Jupyter server")?;
        let validated = validate_stored_record(&ServerRecord {
            handle_id: 1,
            instance_id,
            url: endpoint.url.clone(),
            port: endpoint.port,
            token: token.clone(),
            pid: Some(runtime_pid),
            registered_at_unix_ms,
            log_path: Some(log_path.clone()),
            identity_bound: true,
            runtime_path: Some(artifacts.runtime_relative.clone()),
        })?;
        transaction.ensure_socket_available(validated.socket_addr)?;
        let handle_id = transaction.allocate_handle()?;
        transaction.insert(ServerRecord {
            handle_id,
            instance_id,
            url: endpoint.url.clone(),
            port: endpoint.port,
            token: token.clone(),
            pid: Some(runtime_pid),
            registered_at_unix_ms,
            log_path: Some(log_path.clone()),
            identity_bound: true,
            runtime_path: Some(artifacts.runtime_relative.clone()),
        })?;
        transaction
            .commit()
            .context("ready Jupyter server could not be persisted; startup was rolled back")?;
        Ok(handle_id)
    })();
    let handle_id = match registration {
        Ok(handle_id) => handle_id,
        Err(error) => {
            return Err(rollback_start_with_artifacts(guard, &artifacts, error));
        }
    };

    if let Err(secret_error) = artifacts.cleanup_secrets() {
        let rollback = guard.rollback();
        let runtime_cleanup = artifacts.cleanup_all();
        let registry_cleanup = (|| -> Result<()> {
            let mut transaction = store.begin_transaction()?;
            if transaction.compare_and_delete(handle_id, instance_id)? {
                transaction.commit()?;
            }
            Ok(())
        })();
        anyhow::bail!(
            "registered Jupyter server could not remove private startup secrets: {secret_error:#}; rollback={rollback:?}; runtime_cleanup={runtime_cleanup:?}; registry_cleanup={registry_cleanup:?}"
        );
    }

    // Dropping an unwrapped std child does not kill it. On Windows JobObject is
    // configured without kill-on-close; on Unix the process group remains.
    drop(guard.disarm());
    Ok(JupyterServerResult {
        success: true,
        handle_id: Some(handle_id),
        url: Some(endpoint.url),
        pid: Some(runtime_pid),
        port: Some(endpoint.port),
        token: None,
        log_path: Some(log_path),
        error: None,
    })
}

#[derive(Debug)]
pub(crate) enum ProbeOutcome {
    Running(Vec<KernelInfo>),
    Unreachable(String),
}

pub(crate) fn probe_registered_server(
    store: &RegistryStore,
    client: &reqwest::blocking::Client,
    record: &ServerRecord,
    timeout: Duration,
) -> ProbeOutcome {
    if !record.identity_bound {
        return ProbeOutcome::Unreachable(
            "legacy Jupyter record has no instance-bound identity; status was not probed and stored credentials were not sent"
                .to_string(),
        );
    }
    let endpoint = match validate_stored_record(record) {
        Ok(endpoint) => endpoint,
        Err(error) => return ProbeOutcome::Unreachable(format!("invalid registry entry: {error}")),
    };
    if let Err(error) = validate_registered_runtime(store, record, &endpoint) {
        return ProbeOutcome::Unreachable(format!(
            "registered runtime identity could not be verified: {error}"
        ));
    }
    let kernels_url = api_url(&endpoint.base_url, "api/kernels");
    let authorization = match authorization_header(&record.token) {
        Ok(value) => value,
        Err(error) => {
            return ProbeOutcome::Unreachable(format!("invalid registry entry: {error}"));
        }
    };
    let response = match client
        .get(kernels_url)
        .timeout(timeout)
        .header("Authorization", authorization)
        .send()
    {
        Ok(response) => response,
        Err(error) if error.is_timeout() => {
            return ProbeOutcome::Unreachable("kernels request timed out".to_string());
        }
        Err(error) => {
            return ProbeOutcome::Unreachable(format!("kernels connection failed: {error:#}"));
        }
    };
    if !response.status().is_success() {
        return ProbeOutcome::Unreachable(format!(
            "kernels endpoint returned HTTP {}",
            response.status()
        ));
    }
    match decode_bounded_lifecycle_json::<Vec<KernelInfo>>(response, "kernels endpoint") {
        Ok(kernels) => ProbeOutcome::Running(kernels),
        Err(error) => ProbeOutcome::Unreachable(error),
    }
}

pub(crate) fn status_for_record(
    store: &RegistryStore,
    client: &reqwest::blocking::Client,
    record: ServerRecord,
    timeout: Duration,
) -> JupyterServerStatus {
    match probe_registered_server(store, client, &record, timeout) {
        ProbeOutcome::Running(kernels) => JupyterServerStatus {
            running: true,
            state: JupyterServerState::Running,
            handle_id: record.handle_id,
            url: Some(record.url),
            port: Some(record.port),
            log_path: record.log_path,
            kernels,
            error: None,
        },
        ProbeOutcome::Unreachable(error) => JupyterServerStatus {
            running: false,
            state: JupyterServerState::Unreachable,
            handle_id: record.handle_id,
            url: Some(record.url),
            port: Some(record.port),
            log_path: record.log_path,
            kernels: Vec::new(),
            error: Some(bounded_text(error, 1_024)),
        },
    }
}

pub(crate) fn summary_from_status(status: JupyterServerStatus) -> ServerSummary {
    let JupyterServerStatus {
        running,
        state,
        handle_id,
        url,
        port,
        log_path,
        kernels: _,
        error,
    } = status;
    ServerSummary {
        handle_id,
        url: url.expect("record status always retains URL"),
        port: port.expect("record status always retains port"),
        running,
        state,
        log_path,
        error,
    }
}

pub(crate) fn deadline_summary(record: ServerRecord) -> ServerSummary {
    ServerSummary {
        handle_id: record.handle_id,
        url: record.url,
        port: record.port,
        running: false,
        state: JupyterServerState::Unreachable,
        log_path: record.log_path,
        error: Some("list aggregate deadline exceeded".to_string()),
    }
}

/// Snapshot one durable record under the registry lock, release the lock, and
/// then probe its authenticated kernels endpoint. Network/auth/JSON failures
/// are represented as `Unreachable`; they never delete the record.
pub fn get_server_status(handle_id: u64) -> Result<JupyterServerStatus> {
    let store = RegistryStore::new()?;
    let snapshot = store.snapshot()?;
    let Some(record) = snapshot.servers.get(&handle_id).cloned() else {
        return Ok(JupyterServerStatus {
            running: false,
            state: JupyterServerState::NotFound,
            handle_id,
            url: None,
            port: None,
            log_path: None,
            kernels: Vec::new(),
            error: None,
        });
    };
    let client = lifecycle_http_client(LIFECYCLE_HTTP_TIMEOUT)?;
    Ok(status_for_record(
        &store,
        &client,
        record,
        LIFECYCLE_HTTP_TIMEOUT,
    ))
}

/// List every durable registry entry. A failed probe is visible as
/// `Unreachable` and is never treated as permission to delete the entry.
pub fn list_servers() -> Result<JupyterListResult> {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    let list_timeout = seconds_override(
        LIST_TIMEOUT_ENV,
        std::env::var_os(LIST_TIMEOUT_ENV).as_deref(),
        LIST_AGGREGATE_TIMEOUT,
    )?;
    let store = RegistryStore::new()?;
    let records: Vec<_> = store.snapshot()?.servers.into_values().collect();
    if records.is_empty() {
        return Ok(JupyterListResult {
            servers: Vec::new(),
        });
    }
    let record_count = records.len();
    let deadline = Instant::now() + list_timeout;
    // Move the only per-probe credential copy into the queue. Workers convert
    // decoded kernel vectors into small summaries immediately, so at most the
    // active worker count can retain bounded lifecycle bodies.
    let work = Mutex::new(VecDeque::from_iter(records.into_iter().enumerate()));
    let results = Mutex::new(vec![None; record_count]);
    let worker_count = record_count.min(LIST_PROBE_CONCURRENCY);

    thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                let Ok(client) = lifecycle_http_client(list_timeout) else {
                    return;
                };
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return;
                    }
                    let item = work.lock().expect("list work mutex poisoned").pop_front();
                    let Some((index, record)) = item else {
                        return;
                    };
                    let status = status_for_record(&store, &client, record, remaining);
                    let summary = summary_from_status(status);
                    results.lock().expect("list result mutex poisoned")[index] = Some(summary);
                }
            });
        }
    });

    let mut statuses = results.into_inner().context("list result mutex poisoned")?;
    for (index, record) in work.into_inner().context("list work mutex poisoned")? {
        statuses[index] = Some(deadline_summary(record));
    }
    let servers = statuses
        .into_iter()
        .map(|status| status.expect("every list record is probed or deadline-summarized"))
        .collect();
    Ok(JupyterListResult { servers })
}

#[derive(Debug)]
pub(crate) enum ListenerState {
    Accepting,
    Refused,
    Ambiguous(String),
}

pub(crate) fn listener_state(socket_addr: SocketAddr) -> ListenerState {
    listener_state_with_timeout(socket_addr, LISTENER_CONNECT_TIMEOUT)
}

pub(crate) fn listener_state_with_timeout(
    socket_addr: SocketAddr,
    timeout: Duration,
) -> ListenerState {
    if timeout.is_zero() {
        return ListenerState::Ambiguous("listener probe deadline exceeded".to_string());
    }
    match TcpStream::connect_timeout(&socket_addr, timeout.min(LISTENER_CONNECT_TIMEOUT)) {
        Ok(stream) => {
            drop(stream);
            ListenerState::Accepting
        }
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => ListenerState::Refused,
        Err(error) => ListenerState::Ambiguous(error.to_string()),
    }
}

pub(crate) fn cleanup_registered_runtime(
    store: &RegistryStore,
    record: &ServerRecord,
) -> Result<()> {
    if !record.identity_bound {
        return Ok(());
    }
    let instance_hex = instance_id_to_hex(&record.instance_id);
    let expected_relative = format!("jupyter/instances/{instance_hex}/runtime");
    if record.runtime_path.as_deref() != Some(expected_relative.as_str()) {
        anyhow::bail!("refusing to clean a runtime path not bound to the instance identity");
    }
    let instance_dir = store
        .root
        .join("jupyter")
        .join("instances")
        .join(instance_hex);
    remove_private_tree(&instance_dir, &record.instance_id, None)
}

/// Clean up a stopped instance and remove its registry record. A concurrent
/// stopper may win the cleanup race after this caller has already confirmed
/// listener refusal; once the exact record disappears, that is an idempotent
/// not-running result rather than an error from the losing filesystem cleanup.
pub(crate) fn cleanup_then_delete_registered_instance(
    store: &RegistryStore,
    record: &ServerRecord,
    shutdown_succeeded: bool,
) -> Result<bool> {
    match cleanup_registered_runtime(store, record) {
        Ok(()) => delete_registered_instance(
            store,
            record.handle_id,
            record.instance_id,
            shutdown_succeeded,
        ),
        Err(cleanup_error) => {
            let deadline = Instant::now() + DUPLICATE_STOP_RACE_TIMEOUT;
            loop {
                match store.snapshot()?.servers.get(&record.handle_id) {
                    None => return Ok(false),
                    Some(current) if current.instance_id != record.instance_id => {
                        return Err(cleanup_error).context(
                            "registered instance changed during concurrent cleanup; replacement preserved",
                        )
                    }
                    Some(_) if Instant::now() >= deadline => return Err(cleanup_error),
                    Some(_) => thread::sleep(STARTUP_POLL_INTERVAL),
                }
            }
        }
    }
}

pub(crate) fn delete_registered_instance(
    store: &RegistryStore,
    handle_id: u64,
    instance_id: [u8; 16],
    shutdown_succeeded: bool,
) -> Result<bool> {
    let partial_context = if shutdown_succeeded {
        format!("Jupyter shutdown succeeded, but registry cleanup for handle {handle_id} failed")
    } else {
        format!(
            "Jupyter was already stopped, but stale registry cleanup for handle {handle_id} failed"
        )
    };
    let mut transaction = store
        .begin_transaction()
        .with_context(|| partial_context.clone())?;
    match transaction.snapshot().servers.get(&handle_id) {
        None => return Ok(false),
        Some(record) if record.instance_id != instance_id => {
            anyhow::bail!(
                "Jupyter registry entry {handle_id} changed during shutdown; replacement was preserved"
            )
        }
        Some(_) => {}
    }
    if !transaction.compare_and_delete(handle_id, instance_id)? {
        anyhow::bail!("Jupyter registry entry changed during locked cleanup");
    }
    transaction.commit().with_context(|| partial_context)?;
    Ok(true)
}

pub(crate) fn confirm_listener_refused(socket_addr: SocketAddr) -> Result<()> {
    let deadline = Instant::now() + SHUTDOWN_CONFIRM_TIMEOUT;
    let mut last_ambiguous = None;
    loop {
        match listener_state_with_timeout(
            socket_addr,
            deadline.saturating_duration_since(Instant::now()),
        ) {
            ListenerState::Refused => return Ok(()),
            ListenerState::Accepting => {}
            ListenerState::Ambiguous(error) => last_ambiguous = Some(error),
        }
        if Instant::now() >= deadline {
            let diagnostic = last_ambiguous
                .map(|error| format!("; last listener error: {error}"))
                .unwrap_or_default();
            anyhow::bail!(
                "Jupyter shutdown response succeeded, but listener exit was not confirmed within {} seconds{diagnostic}",
                SHUTDOWN_CONFIRM_TIMEOUT.as_secs()
            );
        }
        thread::sleep(STARTUP_POLL_INTERVAL);
    }
}

pub(crate) fn listener_becomes_refused(socket_addr: SocketAddr, timeout: Duration) -> Result<bool> {
    let deadline = Instant::now() + timeout;
    let mut last_ambiguous = None;
    loop {
        match listener_state_with_timeout(
            socket_addr,
            deadline.saturating_duration_since(Instant::now()),
        ) {
            ListenerState::Refused => return Ok(true),
            ListenerState::Accepting => {}
            ListenerState::Ambiguous(error) => last_ambiguous = Some(error),
        }
        if Instant::now() >= deadline {
            if let Some(error) = last_ambiguous {
                anyhow::bail!("listener state remained ambiguous: {error}");
            }
            return Ok(false);
        }
        thread::sleep(STARTUP_POLL_INTERVAL);
    }
}

/// Stop the exact durable server instance through its authenticated shutdown
/// API. Bare PIDs are never trusted or killed. Ambiguous network/auth/server
/// failures preserve the record; only definite listener refusal permits CAS
/// cleanup.
pub fn stop_server(handle_id: u64) -> Result<bool> {
    let store = RegistryStore::new()?;
    let snapshot = store.snapshot()?;
    let Some(record) = snapshot.servers.get(&handle_id).cloned() else {
        return Ok(false);
    };
    let endpoint = validate_stored_record(&record)?;

    match listener_state(endpoint.socket_addr) {
        ListenerState::Refused => {
            let _ = cleanup_then_delete_registered_instance(&store, &record, false).with_context(
                || {
                    format!(
                        "Jupyter handle {handle_id} is definitely stopped, but private runtime cleanup failed; registry entry preserved"
                    )
                },
            )?;
            return Ok(false);
        }
        ListenerState::Ambiguous(error) => {
            anyhow::bail!(
                "could not determine whether Jupyter handle {handle_id} is listening; registry entry preserved: {error}"
            );
        }
        ListenerState::Accepting => {}
    }

    if !record.identity_bound {
        anyhow::bail!(
            "Jupyter handle {handle_id} predates instance-bound shutdown; its accepting socket was preserved and no authenticated request was sent"
        );
    }
    validate_registered_runtime(&store, &record, &endpoint).with_context(|| {
        format!(
            "Jupyter handle {handle_id} runtime identity could not be verified; registry entry preserved and no authenticated request was sent"
        )
    })?;

    let client = lifecycle_http_client(LIFECYCLE_HTTP_TIMEOUT)?;
    match probe_registered_server(&store, &client, &record, LIFECYCLE_HTTP_TIMEOUT) {
        ProbeOutcome::Running(_) => {}
        ProbeOutcome::Unreachable(error) => {
            if listener_becomes_refused(
                endpoint.socket_addr,
                LISTENER_CONNECT_TIMEOUT + DUPLICATE_STOP_RACE_TIMEOUT,
            )? {
                return cleanup_then_delete_registered_instance(&store, &record, false);
            }
            anyhow::bail!(
                "Jupyter handle {handle_id} failed its authenticated readiness probe; registry entry preserved and shutdown was not sent: {error}"
            )
        }
    }
    let shutdown_url = api_url(&endpoint.base_url, "api/shutdown");
    let response = match client
        .post(shutdown_url)
        .header("Authorization", authorization_header(&record.token)?)
        .send()
    {
        Ok(response) => response,
        Err(error) => {
            // Another stop may have taken the server down, and its port can
            // still be closing. Only a definite refusal makes cleanup safe.
            if listener_becomes_refused(
                endpoint.socket_addr,
                LISTENER_CONNECT_TIMEOUT + DUPLICATE_STOP_RACE_TIMEOUT,
            )? {
                return cleanup_then_delete_registered_instance(&store, &record, false);
            }
            if error.is_timeout() {
                anyhow::bail!(
                    "Jupyter shutdown request timed out; registry entry {handle_id} preserved"
                );
            }
            anyhow::bail!(
                "Jupyter shutdown connection failed; registry entry {handle_id} preserved: {error:#}"
            );
        }
    };
    if !response.status().is_success() {
        anyhow::bail!(
            "Jupyter shutdown returned HTTP {}; registry entry {handle_id} preserved",
            response.status()
        );
    }

    confirm_listener_refused(endpoint.socket_addr)?;
    cleanup_then_delete_registered_instance(&store, &record, true).with_context(|| {
        format!(
            "Jupyter shutdown succeeded for handle {handle_id}, but private runtime cleanup failed; registry entry preserved"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_loopback_listener_is_definitely_refused() {
        let listener =
            std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback listener");
        let address = listener.local_addr().expect("listener address");
        assert!(matches!(listener_state(address), ListenerState::Accepting));
        drop(listener);
        // A child forked by a parallel test can hold the socket open until its
        // exec, so allow a bounded wait for the port to close.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut state = listener_state(address);
        while !matches!(state, ListenerState::Refused) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
            state = listener_state(address);
        }
        assert!(
            matches!(state, ListenerState::Refused),
            "closed listener: {state:?}"
        );
    }

    #[test]
    fn authentication_inputs_have_an_exact_pre_spawn_size_boundary() {
        let exact = "x".repeat(AUTH_SECRET_INPUT_CAP);
        let oversized = "x".repeat(AUTH_SECRET_INPUT_CAP + 1);
        for description in [
            "Jupyter authentication token",
            "Jupyter plaintext password",
            "Jupyter password hash",
        ] {
            validate_auth_input(&exact, description).expect("exact cap accepted");
            let error =
                validate_auth_input(&oversized, description).expect_err("cap plus one rejected");
            assert!(error.to_string().contains("exceeds"));
        }
    }

    #[test]
    fn list_summary_consumes_kernel_payload_and_preserves_record_fields() {
        let status = JupyterServerStatus {
            running: true,
            state: JupyterServerState::Running,
            handle_id: 17,
            url: Some("http://127.0.0.1:8123/__gila/example/".to_string()),
            port: Some(8123),
            log_path: Some("jupyter/logs/start-example.log".to_string()),
            kernels: vec![KernelInfo {
                id: "large-payload-is-not-retained-in-summary".repeat(256),
                name: "python3".to_string(),
                last_activity: "2026-08-24T00:00:00Z".to_string(),
                execution_state: "idle".to_string(),
                connections: 1,
            }],
            error: None,
        };

        let summary = summary_from_status(status);
        assert_eq!(summary.handle_id, 17);
        assert_eq!(summary.port, 8123);
        assert!(summary.running);
        assert_eq!(summary.state, JupyterServerState::Running);
        assert_eq!(
            summary.log_path.as_deref(),
            Some("jupyter/logs/start-example.log")
        );
    }

    #[test]
    fn test_jupyter_params_serialization() {
        let params = JupyterExecuteParams {
            notebook_path: "test.ipynb".to_string(),
            working_dir: Some("/tmp".to_string()),
            timeout_seconds: Some(60),
            save_outputs: Some(true),
            kernel_name: Some("python3".to_string()),
        };

        let json = serde_json::to_string(&params).unwrap();
        assert!(json.contains("test.ipynb"));
        assert!(json.contains("/tmp"));
    }

    #[test]
    fn test_server_params_serialization() {
        let params = JupyterServerParams {
            working_dir: Some("/tmp".to_string()),
            port: Some(8888),
            host: Some("127.0.0.1".to_string()),
            token: Some("test-token".to_string()),
            password_hash: None,
            password: None,
            open_browser: Some(false),
            extra_args: None,
        };

        let json = serde_json::to_string(&params).unwrap();
        assert!(json.contains("8888"));
        assert!(json.contains("test-token"));
    }

    /// Loopback boundary: only true loopback addresses are accepted.
    #[test]
    fn test_loopback_boundaries() {
        for ok in ["127.0.0.1", "127.42.7.9", "::1"] {
            assert!(is_loopback(ok), "expected '{ok}' to be loopback");
        }
        for bad in [
            "0.0.0.0",
            "::",
            "localhost",
            "example.com",
            "10.0.0.1",
            "192.168.1.1",
        ] {
            assert!(!is_loopback(bad), "expected '{bad}' to NOT be loopback");
        }
    }

    /// `start_server` must refuse a non-loopback host *before* spawning — so
    /// this test needs no jupyter install and leaves no process behind.
    #[test]
    fn test_start_server_rejects_non_loopback() {
        let err = start_server(JupyterServerParams {
            working_dir: None,
            port: None,
            host: Some("0.0.0.0".to_string()),
            token: None,
            password_hash: None,
            password: None,
            open_browser: None,
            extra_args: None,
        })
        .expect_err("should refuse non-loopback host with an error");
        let msg = err.to_string();
        assert!(
            msg.contains("loopback"),
            "error should explain the loopback requirement: {msg}"
        );
    }

    fn announced_url(host: &str, port: u16, path: &str, token: &str) -> String {
        let mut url =
            url::Url::parse(&format!("http://{host}:{port}{path}")).expect("test URL must parse");
        url.query_pairs_mut().append_pair("token", token);
        url.into()
    }

    #[test]
    fn endpoint_parser_accepts_typed_ipv4_and_ipv6_loopback() {
        let ipv4 = parse_endpoint_candidate(
            "http://127.9.8.7:8888/tree?token=expected",
            "expected",
            "/tree",
        )
        .expect("127/8 is loopback");
        assert_eq!(ipv4.host, "127.9.8.7");
        assert_eq!(ipv4.url, "http://127.9.8.7:8888");

        let ipv6 = parse_endpoint_candidate(
            "https://[::1]:9443/tree?token=expected",
            "expected",
            "/tree",
        )
        .expect("IPv6 loopback parses");
        assert_eq!(ipv6.host, "::1");
        assert_eq!(ipv6.url, "https://[::1]:9443");
    }

    #[test]
    fn endpoint_token_is_percent_decoded_and_compared_exactly() {
        let token = "punctuation +/%&=?#!";
        let announced = announced_url("127.0.0.1", 8888, "/tree", token);
        let endpoint =
            parse_endpoint_candidate(&announced, token, "/tree").expect("exact decoded token");
        assert_eq!(endpoint.token, token);
        assert!(parse_endpoint_candidate(&announced, "punctuation", "/tree").is_err());

        let duplicate = format!("{announced}&token={token}");
        assert!(parse_endpoint_candidate(&duplicate, token, "/tree").is_err());
    }

    #[test]
    fn endpoint_scanner_skips_spoofs_and_keeps_searching() {
        let output = concat!(
            "docs: https://example.com:443/lab?token=expected\n",
            "wrong: http://127.0.0.1:7777/lab?token=wrong\n",
            "empty: http://127.0.0.1:7777/lab?token=\n",
            "ready: http://127.0.0.1:7777/user/alice/tree?token=expected\n"
        );
        let endpoints = parse_jupyter_endpoints(output, "expected", "/tree");
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].url, "http://127.0.0.1:7777/user/alice");
    }

    #[test]
    fn base_path_is_preserved_for_api_urls() {
        let endpoint = parse_endpoint_candidate(
            "http://127.0.0.1:8888/user/alice/tree/?token=t",
            "t",
            "/tree",
        )
        .expect("base-path endpoint");
        assert_eq!(endpoint.url, "http://127.0.0.1:8888/user/alice");
        let base = url::Url::parse(&endpoint.url).unwrap();
        assert_eq!(
            api_url(&base, "api/kernels").as_str(),
            "http://127.0.0.1:8888/user/alice/api/kernels"
        );

        let non_ui = parse_endpoint_candidate(
            "http://127.0.0.1:8888/user/lab-notebook/tree?token=t",
            "t",
            "/tree",
        )
        .expect("non-UI base suffix");
        assert_eq!(non_ui.url, "http://127.0.0.1:8888/user/lab-notebook");

        let base_ending_in_lab =
            parse_endpoint_candidate("http://127.0.0.1:8888/user/lab/tree?token=t", "t", "/tree")
                .expect("controlled route after base ending in lab");
        assert_eq!(base_ending_in_lab.url, "http://127.0.0.1:8888/user/lab");

        let base_ending_in_tree =
            parse_endpoint_candidate("http://127.0.0.1:8888/user/tree/tree?token=t", "t", "/tree")
                .expect("controlled route after base ending in tree");
        assert_eq!(base_ending_in_tree.url, "http://127.0.0.1:8888/user/tree");

        let custom_route = parse_endpoint_candidate(
            "http://127.0.0.1:8888/user/tree/voila?token=t",
            "t",
            "/voila",
        )
        .expect("explicit custom default route");
        assert_eq!(custom_route.url, "http://127.0.0.1:8888/user/tree");

        assert_eq!(
            parse_extra_args(&["--ServerApp.default_url".to_string(), "/voila".to_string(),])
                .unwrap()
                .default_url
                .as_deref(),
            Some("/voila")
        );
        assert!(parse_extra_args(&[
            "--ServerApp.default_url=/voila".to_string(),
            "--NotebookApp.default_url=/tree".to_string(),
        ])
        .is_err());
    }

    fn validation_record(url: &str, port: u16, token: &str) -> ServerRecord {
        ServerRecord {
            handle_id: 1,
            instance_id: [7; 16],
            url: url.to_string(),
            port,
            token: token.to_string(),
            pid: Some(123),
            registered_at_unix_ms: 1,
            log_path: Some("jupyter/logs/start-test.log".to_string()),
            identity_bound: false,
            runtime_path: None,
        }
    }

    #[test]
    fn stored_record_validation_rejects_port_mismatch_and_untyped_host() {
        let mismatch = validation_record("http://127.0.0.1:8889/base", 8888, "token");
        assert!(validate_stored_record(&mismatch)
            .unwrap_err()
            .to_string()
            .contains("does not match"));

        let hostname = validation_record("http://localhost:8888/base", 8888, "token");
        assert!(validate_stored_record(&hostname)
            .unwrap_err()
            .to_string()
            .contains("typed loopback"));

        let empty_token = validation_record("http://127.0.0.1:8888/base", 8888, "");
        assert!(validate_stored_record(&empty_token).is_err());
    }

    #[test]
    fn start_result_serialization_never_exposes_token_compatibility_field() {
        let result = JupyterServerResult {
            success: true,
            handle_id: Some(1),
            url: Some("http://127.0.0.1:8888".to_string()),
            pid: Some(123),
            port: Some(8888),
            token: Some("must-not-serialize".to_string()),
            log_path: Some("jupyter/logs/start-test.log".to_string()),
            error: None,
        };
        let encoded = serde_json::to_string(&result).unwrap();
        assert!(!encoded.contains("must-not-serialize"));
        assert!(!encoded.contains("token"));
    }

    /// `hash_password` must produce a `argon2:$argon2id$…` PHC string that
    /// Jupyter's `passwd_check` accepts, and it must verify round-trip.
    #[test]
    fn test_hash_password_produces_verifiable_argon2() {
        use argon2::{Argon2, PasswordHash, PasswordVerifier};
        let plaintext = "hunter2";
        let encoded = hash_password(plaintext).unwrap();
        assert!(
            encoded.starts_with("argon2:$argon2id$"),
            "expected argon2 PHC with jupyter prefix, got: {encoded}"
        );
        // Jupyter strips the `argon2:` prefix before verifying, so do the
        // same here to confirm the encoded suffix is a valid argon2 hash.
        let phc = &encoded["argon2:".len()..];
        let parsed = PasswordHash::new(phc).unwrap();
        Argon2::default()
            .verify_password(plaintext.as_bytes(), &parsed)
            .expect("hash must verify against the original plaintext");
    }

    /// P1 Fix: Unique base path derived from instance_id prevents stale socket reuse
    #[test]
    fn p1_unique_base_path_from_instance_id() {
        let instance_id1 = [1u8; 16];
        let instance_id2 = [2u8; 16];
        let path1 = instance_id_to_base_path(&instance_id1);
        let path2 = instance_id_to_base_path(&instance_id2);
        assert!(path1.starts_with("/__gila/"));
        assert_eq!(path1.len(), "/__gila//".len() + 32);
        assert_ne!(
            path1, path2,
            "different instance IDs must produce different paths"
        );
        assert!(
            path1.starts_with("/") && path1.ends_with("/"),
            "base path must be properly bounded"
        );
    }

    /// P1 Fix: Argument allowlist rejects bare `--` and dangerous flags
    #[test]
    fn p1_argument_allowlist_rejects_bare_double_dash() {
        let args = vec!["--no-browser".to_string(), "--".to_string()];
        let result = parse_extra_args(&args);
        assert!(result.is_err(), "bare `--` should be rejected");
        assert!(result.unwrap_err().to_string().contains("--"));
    }

    /// P1 Fix: Argument exact-match allowlist rejects dangerous flags
    #[test]
    fn p1_argument_allowlist_rejects_dangerous_flags() {
        let args = vec![
            "--no-browser".to_string(),
            "--token".to_string(),
            "secret-token".to_string(),
        ];
        let result = parse_extra_args(&args);
        assert!(
            result.is_err(),
            "dangerous flags like --token should be rejected by exact-match allowlist"
        );
        assert!(
            result.unwrap_err().to_string().contains("allowlist"),
            "error should mention allowlist rejection"
        );
    }

    #[test]
    fn extra_argument_surface_rejects_traitlets_aliases_abbreviations_and_positionals() {
        for rejected in [
            "--",
            "-h",
            "--help",
            "--help-all",
            "--version",
            "--show-config",
            "--show-config-json",
            "--generate-config",
            "notebook",
            "lab",
            "--ip=0.0.0.0",
            "--NotebookApp.ip=0.0.0.0",
            "--ServerApp.ip=0.0.0.0",
            "--ServerApp.i=0.0.0.0",
            "--NotebookApp.default_url=/lab",
            "--JupyterNotebookApp.default_url=/lab",
            "--ServerApp.base_url=/attacker",
            "--ServerApp.runtime_dir=/tmp/attacker",
            "--ServerApp.custom_display_url=http://attacker.invalid/",
            "--config=/tmp/attacker.py",
        ] {
            assert!(
                parse_extra_args(&[rejected.to_string()]).is_err(),
                "unexpectedly accepted {rejected}"
            );
        }
        let allowed = parse_extra_args(&["--ServerApp.default_url=/voila".to_string()])
            .expect("canonical default URL");
        assert_eq!(allowed.default_url.as_deref(), Some("/voila"));
        assert!(allowed.forwarded.is_empty());
    }

    /// P1 Fix: Hex conversion for instance_id
    #[test]
    fn p1_instance_id_hex_encoding() {
        let id = [
            0xabu8, 0xcd, 0xef, 0x12, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11,
        ];
        let hex = instance_id_to_hex(&id);
        assert_eq!(hex.len(), 32, "should be 32 hex chars for 16 bytes");
        assert!(
            hex.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()),
            "hex must be lowercase"
        );
    }

    /// Validation must reject invalid registry records without deleting them.
    #[test]
    fn validation_preserves_malformed_records() {
        let malformed = validation_record("not-a-url", 8888, "token");
        let result = validate_stored_record(&malformed);
        assert!(
            result.is_err(),
            "malformed record should fail validation without deletion"
        );
    }
}
