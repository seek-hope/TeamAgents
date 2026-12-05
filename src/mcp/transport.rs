//! A single in-flight exchange per peer. The cache lock never covers network or child I/O.
use super::{McpConfig, McpServerSpec};
use crate::Result;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    env, mem,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, OnceLock, TryLockError},
    thread,
    time::{Duration, Instant},
};

#[path = "transport_http.rs"]
mod http;
#[path = "transport_stdio.rs"]
mod stdio;

pub(super) const RESPONSE_LIMIT: usize = 2 * 1024 * 1024;
const CACHE_LIMIT: usize = 64;
const LATEST: &str = "2025-11-25";
const UNKNOWN: &str = "MCP tool outcome unknown: ";

pub(crate) fn call_outcome_unknown(error: &str) -> bool {
    error.starts_with(UNKNOWN)
}
pub(super) fn unknown(reason: &str) -> String {
    format!("{UNKNOWN}{reason}. Check the server for side effects before authorizing another call.")
}

fn remaining(deadline: Instant) -> Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| "MCP request timed out".into())
}

enum WireError {
    Local(String),
    Lost(String),
    Rpc(String),
}
type WireResult<T> = std::result::Result<T, WireError>;

impl WireError {
    fn explain(self, method: &str) -> String {
        match self {
            Self::Lost(e) if method == "tools/call" => unknown(&e),
            Self::Rpc(e) => e,
            Self::Local(e) | Self::Lost(e) => {
                format!("{e}. Check the MCP server and its configuration; the next operation will open a new session.")
            }
        }
    }
}

enum Peer {
    Stdio(stdio::StdioPeer),
    Http(Box<http::HttpPeer>),
}

fn frame(message: &Value) -> WireResult<Vec<u8>> {
    let mut bytes = serde_json::to_vec(message).map_err(|_| WireError::Local("invalid MCP request".into()))?;
    bytes.push(b'\n');
    if bytes.len() > RESPONSE_LIMIT {
        return Err(WireError::Local("MCP request exceeds 2 MiB".into()));
    }
    Ok(bytes)
}

impl Peer {
    fn send_oneway(&mut self, msg: &Value, deadline: Instant) -> WireResult<()> {
        let bytes = frame(msg)?;
        match self {
            Self::Stdio(p) => p.send(&bytes, deadline),
            Self::Http(p) => p.post(&bytes, false, deadline).and_then(|res| {
                if matches!(res.status(), 202 | 204) {
                    Ok(())
                } else {
                    Err(WireError::Lost(format!(
                        "expected HTTP 202/204 for MCP notification or reply, got {}",
                        res.status()
                    )))
                }
            }),
        }
    }

    fn handle(&mut self, mut msg: Value, id: u64, deadline: Instant) -> WireResult<Option<Value>> {
        if msg["jsonrpc"] != "2.0" {
            return Err(WireError::Lost("invalid MCP JSON-RPC version".into()));
        }
        if let Some(method) = msg["method"].as_str() {
            if let Some(server_id) = msg.get("id") {
                let reply = if method == "ping" {
                    json!({"jsonrpc":"2.0", "id":server_id, "result":{}})
                } else {
                    json!({"jsonrpc":"2.0", "id":server_id, "error":{"code":-32601,"message":"Method not supported"}})
                };
                // A failed reply here happens after the original request was sent.
                self.send_oneway(&reply, deadline).map_err(|e| WireError::Lost(e.explain("server request")))?;
            }
            // Discovery always requests a fresh list, including after list_changed notifications.
            return Ok(None);
        }
        if msg["id"].as_u64() != Some(id) {
            return Ok(None);
        }
        match (msg.get("result"), msg.get("error")) {
            (Some(result), None) if result.is_object() => Ok(Some(msg["result"].take())),
            (None, Some(err)) if err["code"].is_i64() && err["message"].is_string() => {
                Err(WireError::Rpc(format!("MCP RPC error ({}): {}", err["code"], err["message"].as_str().unwrap())))
            }
            _ => Err(WireError::Lost("malformed MCP RPC result or error".into())),
        }
    }

    fn exchange(&mut self, id: u64, method: &str, params: Value, deadline: Instant) -> WireResult<Value> {
        let bytes = frame(&json!({"jsonrpc":"2.0", "id":id,"method":method,"params":params}))?;
        match self {
            Self::Stdio(p) => {
                p.send(&bytes, deadline)?;
                let mut budget = RESPONSE_LIMIT;
                loop {
                    let Self::Stdio(p) = self else { unreachable!() };
                    let msg = p.receive(&mut budget, deadline).map_err(WireError::Lost)?;
                    if let Some(v) = self.handle(msg, id, deadline)? {
                        return Ok(v);
                    }
                }
            }
            Self::Http(p) => {
                let response = p.post(&bytes, method == "initialize", deadline)?;
                http::response(response, id, deadline, |msg| self.handle(msg, id, deadline))
            }
        }
    }
}

pub(super) struct Session {
    peer: Peer,
    spec: McpServerSpec,
    next_id: u64,
    tools: bool,
    resources: bool,
    broken: bool,
}

fn deadline(timeout: Duration, limit: Option<Instant>) -> Instant {
    let d = Instant::now() + timeout;
    limit.map_or(d, |limit| limit.min(d))
}

impl Session {
    pub(super) fn has_tools(&self) -> bool {
        self.tools
    }

    fn start(workspace: &Path, name: &str, spec: &McpServerSpec, limit: Option<Instant>) -> Result<Self> {
        let deadline = deadline(spec.settings().startup_timeout(), limit);
        remaining(deadline)?;
        let mut peer = match spec {
            McpServerSpec::Stdio { command, args, env_vars, cwd, .. } => Peer::Stdio(stdio::StdioPeer::open(
                command,
                args,
                env_vars,
                &workspace.join(cwd.as_deref().unwrap_or(Path::new("."))),
            )?),
            McpServerSpec::Http { url, bearer_token_env, env_http_headers, oauth_client_id, .. } => {
                Peer::Http(Box::new(http::HttpPeer::open(
                    name,
                    url,
                    bearer_token_env.clone(),
                    env_http_headers.clone(),
                    oauth_client_id.clone(),
                )?))
            }
        };
        let init = peer.exchange(1, "initialize", json!({"protocolVersion":LATEST, "capabilities":{}, "clientInfo":{"name":"teamagents","version":env!("CARGO_PKG_VERSION")}}), deadline).map_err(|e| e.explain("initialize"))?;
        let version = init["protocolVersion"].as_str().ok_or("MCP initialize response is missing protocolVersion")?;
        let supported = matches!(version, LATEST | "2025-06-18" | "2025-03-26")
            || (version == "2024-11-05" && matches!(peer, Peer::Stdio(_)));
        if !supported {
            return Err(format!("unsupported MCP protocol version {version:?}; update the MCP server or client"));
        }
        let caps =
            init["capabilities"].as_object().ok_or("invalid MCP initialize response: missing capabilities object")?;
        if let Peer::Http(p) = &mut peer {
            p.protocol = Some(version.into());
        }
        peer.send_oneway(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}), deadline)
            .map_err(|e| e.explain("initialize"))?;
        Ok(Self {
            peer,
            spec: spec.clone(),
            next_id: 2,
            tools: caps.get("tools").is_some_and(Value::is_object),
            resources: caps.get("resources").is_some_and(Value::is_object),
            broken: false,
        })
    }

    pub(super) fn request(&mut self, method: &str, params: Value, deadline: Instant) -> Result<Value> {
        let (cap, supported) =
            if method.starts_with("tools/") { ("tools", self.tools) } else { ("resources", self.resources) };
        if !supported {
            return Err(format!("MCP server does not advertise the {cap} capability"));
        }
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).ok_or("MCP request ID exhausted")?;
        self.peer.exchange(id, method, params, deadline).map_err(|e| {
            self.broken = !matches!(e, WireError::Rpc(_));
            e.explain(method)
        })
    }
}

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
struct Key {
    workspace: PathBuf,
    config: PathBuf,
    name: String,
}
type Slot = Arc<Mutex<Option<Session>>>;
static CACHE: LazyLock<Mutex<BTreeMap<Key, (Instant, Slot)>>> = LazyLock::new(Mutex::default);
static WORKSPACE: OnceLock<PathBuf> = OnceLock::new();

pub(super) fn daemon_workspace() -> Option<&'static Path> {
    WORKSPACE.get().map(PathBuf::as_path)
}

pub(crate) fn set_workspace(path: &Path) -> Result<()> {
    let path = path.canonicalize().map_err(|e| format!("resolve MCP workspace: {e}"))?;
    if WORKSPACE.get_or_init(|| path.clone()) != &path {
        return Err("MCP workspace already bound to another directory".into());
    }
    Ok(())
}

pub(crate) fn close_sessions() {
    let previous = mem::take(&mut *CACHE.lock().unwrap_or_else(|e| e.into_inner()));
    drop(previous);
}

pub(super) struct Scope {
    workspace: PathBuf,
    config: PathBuf,
}
impl Scope {
    pub(super) fn current() -> Result<Self> {
        let workspace = WORKSPACE.get().cloned().map_or_else(|| env::current_dir().map_err(|e| e.to_string()), Ok)?;
        Ok(Self { workspace, config: std::path::absolute(super::config_path()?).map_err(|e| e.to_string())? })
    }

    pub(super) fn prune(&self, cfg: &McpConfig) {
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<_> = cache
            .keys()
            .filter(|k| {
                k.workspace == self.workspace
                    && k.config == self.config
                    && !cfg.servers.get(&k.name).is_some_and(|s| s.settings().enabled)
            })
            .cloned()
            .collect();
        let removed: Vec<_> = keys.iter().filter_map(|k| cache.remove(k)).collect();
        drop(cache);
        drop(removed);
    }

    pub(super) fn with<T>(
        &self,
        name: &str,
        spec: &McpServerSpec,
        limit: Option<Instant>,
        f: impl FnOnce(&mut Session, Instant) -> Result<T>,
    ) -> Result<T> {
        if !spec.settings().enabled {
            return Err(format!("MCP server {name:?} is disabled"));
        }
        let key = Key { workspace: self.workspace.clone(), config: self.config.clone(), name: name.into() };
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let evicted = if cache.len() >= CACHE_LIMIT && !cache.contains_key(&key) {
            let oldest = cache
                .iter()
                .filter(|(_, (_, slot))| Arc::strong_count(slot) == 1)
                .min_by_key(|(_, (t, _))| *t)
                .map(|(k, _)| k.clone())
                .ok_or("too many concurrent MCP sessions")?;
            cache.remove(&oldest)
        } else {
            None
        };
        let entry = cache.entry(key).or_insert_with(|| (Instant::now(), Arc::default()));
        entry.0 = Instant::now();
        let slot = entry.1.clone();
        drop(cache);
        drop(evicted);
        let wait_until = deadline(spec.settings().tool_timeout(), limit);
        let mut guard = loop {
            match slot.try_lock() {
                Ok(g) => break g,
                Err(TryLockError::Poisoned(e)) => break e.into_inner(),
                Err(TryLockError::WouldBlock) => thread::sleep(
                    remaining(wait_until)
                        .map_err(|_| "MCP server is busy; timed out waiting for the previous operation")?
                        .min(Duration::from_millis(10)),
                ),
            }
        };
        if !guard.as_ref().is_some_and(|s| s.spec == *spec) {
            guard.take();
            *guard = Some(Session::start(&self.workspace, name, spec, limit)?);
        }
        let session = guard.as_mut().expect("initialized session");
        let res = f(session, deadline(spec.settings().tool_timeout(), limit));
        if session.broken {
            guard.take();
        }
        res
    }
}
