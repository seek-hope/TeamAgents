//! User-managed MCP configuration. Parsing or listing a configuration never starts a server.
use crate::{
    model::{is_local_host, valid_env_var_name},
    Result,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

pub(super) const CONFIG_LIMIT: u64 = 256 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn timeout_seconds(seconds: f64) -> Result<Duration> {
    let duration = Duration::try_from_secs_f64(seconds).ok();
    duration
        .filter(|d| !d.is_zero() && *d <= Duration::from_secs(86400))
        .ok_or_else(|| "MCP timeout must be positive and at most 86400 seconds".into())
}

mod seconds {
    use super::*;
    pub fn serialize<S: serde::Serializer>(d: &Duration, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_f64(d.as_secs_f64())
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Duration, D::Error> {
        timeout_seconds(f64::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct McpServerSettings {
    pub enabled: bool,
    pub required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled_tools: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub disabled_tools: Vec<String>,
    #[serde(with = "seconds")]
    pub startup_timeout_sec: Duration,
    #[serde(with = "seconds")]
    pub tool_timeout_sec: Duration,
}
impl Default for McpServerSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            required: false,
            enabled_tools: None,
            disabled_tools: Vec::new(),
            startup_timeout_sec: DEFAULT_TIMEOUT,
            tool_timeout_sec: DEFAULT_TIMEOUT,
        }
    }
}
impl McpServerSettings {
    pub fn allows_tool(&self, name: &str) -> bool {
        self.enabled
            && self.enabled_tools.as_ref().is_none_or(|allow| allow.iter().any(|n| n == name))
            && !self.disabled_tools.iter().any(|n| n == name)
    }
    pub fn startup_timeout(&self) -> Duration {
        self.startup_timeout_sec
    }
    pub fn tool_timeout(&self) -> Duration {
        self.tool_timeout_sec
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum McpServerSpec {
    Stdio {
        command: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        env_vars: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<PathBuf>,
        #[serde(flatten)]
        settings: McpServerSettings,
    },
    Http {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bearer_token_env: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env_http_headers: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        oauth_client_id: Option<String>,
        #[serde(flatten)]
        settings: McpServerSettings,
    },
}
impl McpServerSpec {
    pub fn settings(&self) -> &McpServerSettings {
        match self {
            Self::Stdio { settings, .. } | Self::Http { settings, .. } => settings,
        }
    }
    fn needs_v2(&self) -> bool {
        self.settings() != &McpServerSettings::default()
            || match self {
                Self::Stdio { cwd, .. } => cwd.is_some(),
                Self::Http { env_http_headers, oauth_client_id, .. } => {
                    !env_http_headers.is_empty() || oauth_client_id.is_some()
                }
            }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct McpConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<u8>,
    #[serde(default)]
    pub servers: BTreeMap<String, McpServerSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct McpServerSummary {
    pub name: String,
    pub transport: String,
    pub target: String,
    pub env_refs: Vec<String>,
    pub ready: bool,
    pub status: String,
    #[serde(flatten)]
    pub settings: McpServerSettings,
}

pub(crate) fn valid_server_name(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    if !(1..=64).contains(&bytes.len())
        || !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        || !bytes[1..].iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err("invalid MCP server name: use 1..=64 lowercase [a-z0-9._-]".into());
    }
    Ok(())
}
fn env_ref(value: &str) -> Result<()> {
    valid_env_var_name(value).map_err(|_| "MCP credentials require an environment variable name".into())
}

pub(crate) fn validate_spec(name: &str, spec: &McpServerSpec) -> Result<()> {
    valid_server_name(name)?;
    let settings = spec.settings();
    if settings
        .enabled_tools
        .iter()
        .flatten()
        .chain(&settings.disabled_tools)
        .any(|s| s.trim().is_empty() || s.chars().any(char::is_control))
    {
        return Err("MCP tool filters require nonempty tool names without control characters".into());
    }
    match spec {
        McpServerSpec::Stdio { command, args, env_vars, cwd, .. } => {
            if command.trim().is_empty() || command.contains('\0') || args.iter().any(|arg| arg.contains('\0')) {
                return Err("MCP stdio requires a nonempty command and NUL-free arguments".into());
            }
            if cwd.as_ref().is_some_and(|p| !p.is_absolute() || p.as_os_str().as_encoded_bytes().contains(&0)) {
                return Err("MCP cwd must be an absolute path".into());
            }
            for var in env_vars {
                env_ref(var)?;
            }
        }
        McpServerSpec::Http { url, bearer_token_env, env_http_headers, oauth_client_id, .. } => {
            let parsed = url::Url::parse(url).map_err(|_| "invalid MCP URL")?;
            if url.trim() != url
                || url.chars().any(char::is_control)
                || parsed.host().is_none()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
                || parsed.fragment().is_some()
            {
                return Err("invalid MCP endpoint: provide a URL without credentials or fragment".into());
            }
            if parsed.query_pairs().any(|(k, _)| {
                matches!(
                    k.to_ascii_lowercase().as_str(),
                    "access_token"
                        | "token"
                        | "api_key"
                        | "apikey"
                        | "api-key"
                        | "key"
                        | "password"
                        | "signature"
                        | "sig"
                        | "client_secret"
                )
            }) {
                return Err("MCP endpoint credentials must use an environment reference or OAuth".into());
            }
            let local = parsed.host_str().is_some_and(is_local_host);
            if parsed.scheme() != "https" && !(local && parsed.scheme() == "http") {
                return Err("MCP requires HTTPS except on loopback".into());
            }
            if let Some(var) = bearer_token_env {
                env_ref(var)?;
            }
            let mut headers = BTreeSet::new();
            for (header, var) in env_http_headers {
                let h = header.to_ascii_lowercase();
                if h.is_empty()
                    || !h.bytes().all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c))
                    || matches!(
                        h.as_str(),
                        "host"
                            | "content-length"
                            | "transfer-encoding"
                            | "connection"
                            | "accept"
                            | "content-type"
                            | "mcp-protocol-version"
                            | "mcp-session-id"
                            | "upgrade"
                            | "te"
                            | "trailer"
                            | "proxy-authorization"
                            | "proxy-connection"
                    )
                    || !headers.insert(h)
                {
                    return Err("MCP HTTP header name is invalid, reserved, or repeated".into());
                }
                env_ref(var)?;
            }
            if usize::from(headers.contains("authorization"))
                + usize::from(bearer_token_env.is_some())
                + usize::from(oauth_client_id.is_some())
                > 1
            {
                return Err(
                    "choose one MCP Authorization source: bearer token env, Authorization header env, or OAuth".into(),
                );
            }
            if oauth_client_id.as_ref().is_some_and(|s| s.trim().is_empty() || s.chars().any(char::is_control)) {
                return Err("invalid MCP OAuth client ID".into());
            }
        }
    }
    Ok(())
}

pub(crate) fn config_path() -> Result<PathBuf> {
    if let Some(explicit) = env::var_os("TEAMAGENTS_MCP_FILE").filter(|v| !v.is_empty()) {
        return Ok(explicit.into());
    }
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute()) {
        return Ok(xdg.join("teamagents/mcp.json"));
    }
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or("set HOME, XDG_CONFIG_HOME, or TEAMAGENTS_MCP_FILE to manage MCP servers")?;
    Ok(home.join(".config/teamagents/mcp.json"))
}
pub(crate) fn mcp_config_path_display() -> Option<String> {
    config_path().ok().map(|p| p.display().to_string())
}

pub(super) fn read_bounded(file: File) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(CONFIG_LIMIT + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > CONFIG_LIMIT {
        return Err("MCP configuration exceeds 256 KiB".into());
    }
    Ok(bytes)
}
pub(super) fn open_config_file(path: &Path) -> std::io::Result<File> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("MCP configuration must be a regular file"));
    }
    Ok(file)
}

// Walk pinned directories so a link swap between checking the parent and opening the
// registration cannot redirect automatic discovery into the model-writable workspace.
fn open_daemon_config(path: &Path, workspace: &Path) -> std::io::Result<File> {
    use crate::fs_util::{fd_path, pin};
    use std::{io::Error, os::unix::fs::MetadataExt, path::Component};
    let path = std::path::absolute(path)?;
    let mut pinned = pin(Path::new("/"))?;
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(name) => pinned = pin(&fd_path(&pinned).join(name))?,
            _ => return Err(Error::other("MCP config path cannot contain parent traversal")),
        }
        if pinned.metadata()?.is_symlink() {
            return Err(Error::other("MCP daemon config cannot follow symlinks"));
        }
    }
    let meta = pinned.metadata()?;
    let fd = fd_path(&pinned);
    if path.starts_with(workspace) || fs::read_link(&fd)?.starts_with(workspace) {
        return Err(Error::other("MCP daemon config must be outside the workspace"));
    }
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(Error::other("MCP daemon config must be a regular file without hard links"));
    }
    File::open(fd)
}

pub(crate) fn load_config_at(path: &Path) -> Result<McpConfig> {
    load_for_workspace(path, None)
}
pub(super) fn load_for_workspace(path: &Path, workspace: Option<&Path>) -> Result<McpConfig> {
    let opened = match workspace {
        Some(ws) => open_daemon_config(path, ws),
        None => open_config_file(path),
    };
    let file = match opened {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(McpConfig::default()),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let cfg: McpConfig = serde_json::from_slice(&read_bounded(file)?).map_err(|e| {
        format!(
            "invalid MCP config at line {}, column {}: check fields, types and env references",
            e.line(),
            e.column()
        )
    })?;
    if !matches!(cfg.version, None | Some(1 | 2)) {
        return Err("unsupported MCP config version".into());
    }
    for (name, spec) in &cfg.servers {
        validate_spec(name, spec)?;
    }
    Ok(cfg)
}
pub(crate) fn load_config() -> Result<McpConfig> {
    match config_path() {
        Ok(path) => load_for_workspace(&path, super::transport::daemon_workspace()),
        Err(_) => Ok(McpConfig::default()),
    }
}
fn config_dir(path: &Path) -> Result<&Path> {
    let dir = path.parent().ok_or("invalid MCP config path")?;
    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| e.to_string())?;
    Ok(dir)
}
fn save_config_at(path: &Path, cfg: &mut McpConfig) -> Result<()> {
    for (name, spec) in &cfg.servers {
        validate_spec(name, spec)?;
    }
    // The legacy daemon rejects unknown top-level fields. Prevent it from silently ignoring a policy.
    cfg.version = cfg.servers.values().any(McpServerSpec::needs_v2).then_some(2);
    let mut bytes = serde_json::to_vec_pretty(cfg).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    if bytes.len() as u64 > CONFIG_LIMIT {
        return Err("MCP configuration exceeds 256 KiB".into());
    }
    let dir = config_dir(path)?;
    let tmp = dir.join(format!(".mcp-{}.tmp", uuid::Uuid::new_v4()));
    let mut file = OpenOptions::new().create_new(true).write(true).mode(0o600).open(&tmp).map_err(|e| e.to_string())?;
    let result = (|| {
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        File::open(dir)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|e| format!("save MCP config: {e}"))
}
pub(super) fn update_config_at<T>(path: &Path, operation: impl FnOnce(&mut McpConfig) -> Result<T>) -> Result<T> {
    let dir = config_dir(path)?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(".teamagents-mcp.lock"))
        .map_err(|e| format!("open MCP config lock: {e}"))?;
    lock.lock().map_err(|e| format!("lock MCP config: {e}"))?;
    let mut cfg = load_config_at(path)?;
    let result = operation(&mut cfg)?;
    save_config_at(path, &mut cfg)?;
    Ok(result)
}
pub(crate) fn upsert_server(name: &str, spec: McpServerSpec) -> Result<PathBuf> {
    validate_spec(name, &spec)?;
    let path = config_path()?;
    update_config_at(&path, |cfg| {
        cfg.servers.insert(name.to_owned(), spec);
        Ok(())
    })?;
    Ok(path)
}
pub(crate) fn get_server(name: &str) -> Result<McpServerSpec> {
    valid_server_name(name)?;
    load_config()?.servers.remove(name).ok_or_else(|| format!("unknown MCP server {name:?}"))
}
pub(crate) fn set_enabled(name: &str, enabled: bool) -> Result<PathBuf> {
    valid_server_name(name)?;
    let path = config_path()?;
    update_config_at(&path, |cfg| {
        let spec = cfg.servers.get_mut(name).ok_or_else(|| format!("unknown MCP server {name:?}"))?;
        match spec {
            McpServerSpec::Stdio { settings, .. } | McpServerSpec::Http { settings, .. } => settings.enabled = enabled,
        }
        Ok(())
    })?;
    Ok(path)
}
pub(crate) fn remove_server(name: &str) -> Result<PathBuf> {
    valid_server_name(name)?;
    let path = config_path()?;
    update_config_at(&path, |cfg| cfg.servers.remove(name).ok_or_else(|| format!("unknown MCP server {name:?}")))?;
    Ok(path)
}
pub(crate) fn configured_server_names() -> Vec<String> {
    load_config()
        .map(|c| c.servers.into_iter().filter(|(_, s)| s.settings().enabled).map(|(n, _)| n).collect())
        .unwrap_or_default()
}
pub(crate) fn list_servers() -> Result<Vec<McpServerSummary>> {
    load_config()?
        .servers
        .into_iter()
        .map(|(name, spec)| {
            let settings = spec.settings().clone();
            let (transport, target, mut env_refs) = match spec {
                McpServerSpec::Stdio { command, env_vars, .. } => ("stdio", command, env_vars),
                McpServerSpec::Http { url, bearer_token_env, env_http_headers, .. } => {
                    ("http", url, bearer_token_env.into_iter().chain(env_http_headers.into_values()).collect())
                }
            };
            env_refs.sort();
            env_refs.dedup();
            let missing: Vec<_> =
                env_refs.iter().filter(|v| env::var_os(v).is_none_or(|s| s.is_empty())).cloned().collect();
            let (ready, status) = if !settings.enabled {
                (false, "disabled".into())
            } else if !missing.is_empty() {
                (false, format!("missing env: {}", missing.join(", ")))
            } else {
                (true, format!("configured ({transport})"))
            };
            Ok(McpServerSummary { name, transport: transport.into(), target, env_refs, ready, status, settings })
        })
        .collect()
}
