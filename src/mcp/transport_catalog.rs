//! Bound model-facing discovery separately from an explicit `mcp tools SERVER`.
use super::{load_config, server_tools, McpConfig, McpToolInfo, Scope};
use crate::Result;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

const SERVER_LIMIT: usize = 16;
const TOOL_LIMIT: usize = 128;
const BYTE_LIMIT: usize = 256 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);
static WORKERS: AtomicUsize = AtomicUsize::new(0);

enum Progress {
    Tools(Vec<McpToolInfo>),
    RequiredDone,
    Done(Result<()>),
}

fn discover(scope: Scope, cfg: McpConfig, tx: &mpsc::Sender<Progress>, deadline: Instant) -> Result<()> {
    scope.prune(&cfg);
    let mut visited = 0;
    let mut count = 0;
    let mut bytes = 2;
    for required in [true, false] {
        for (name, spec) in
            cfg.servers.iter().filter(|(_, s)| s.settings().enabled && s.settings().required == required)
        {
            if visited >= SERVER_LIMIT || Instant::now() >= deadline {
                if required {
                    return Err("required MCP discovery exceeded its server or time limit".into());
                }
                break;
            }
            visited += 1;
            let tools = match server_tools(&scope, name, spec, Some(deadline)) {
                Ok(tools) => tools,
                Err(e) if required => return Err(format!("required MCP server {name}: {e}")),
                Err(_) => continue,
            };
            let mut entries = Vec::new();
            for tool in tools {
                if tool.input_schema.is_null() {
                    continue;
                }
                let size = serde_json::to_vec(&tool).map_err(|e| e.to_string())?.len() + 1;
                if count >= TOOL_LIMIT || bytes + size > BYTE_LIMIT {
                    if required {
                        return Err(format!("required MCP server {name} exceeds the model catalog limit"));
                    }
                    continue;
                }
                count += 1;
                bytes += size;
                entries.push(tool);
            }
            if tx.send(Progress::Tools(entries)).is_err() {
                return Ok(());
            }
        }
        if required && tx.send(Progress::RequiredDone).is_err() {
            return Ok(());
        }
    }
    Ok(())
}

// A slow credential provider, DNS lookup or process cleanup cannot hold up a model turn.
// Absolute deadlines also reach the transport. Bound outstanding workers process-wide.
pub(crate) fn list_model_tools() -> Result<Vec<McpToolInfo>> {
    let deadline = Instant::now() + TIMEOUT;
    let cfg = load_config()?;
    if cfg.servers.is_empty() {
        return Ok(Vec::new());
    }
    let scope = Scope::current()?;
    let required = cfg.servers.values().any(|s| s.settings().enabled && s.settings().required);
    if WORKERS.try_update(Ordering::AcqRel, Ordering::Relaxed, |v| (v < 4).then_some(v + 1)).is_err() {
        return if required {
            Err("MCP discovery is busy; required servers could not be inspected".into())
        } else {
            Ok(Vec::new())
        };
    }
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::Builder::new().name("mcp-catalog".into()).spawn(move || {
        struct Worker;
        impl Drop for Worker {
            fn drop(&mut self) {
                WORKERS.fetch_sub(1, Ordering::Release);
            }
        }
        let _worker = Worker;
        let result = discover(scope, cfg, &tx, deadline);
        let _ = tx.send(Progress::Done(result));
    });
    if let Err(e) = handle {
        WORKERS.fetch_sub(1, Ordering::Release);
        return Err(format!("start MCP discovery: {e}"));
    }
    let mut partial = Vec::new();
    let mut waiting = required;
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Progress::Tools(tools)) => partial.extend(tools),
            Ok(Progress::RequiredDone) => waiting = false,
            Ok(Progress::Done(result)) => return result.map(|_| partial),
            Err(_) if waiting => return Err("required MCP discovery timed out or closed before completion".into()),
            Err(_) => return Ok(partial),
        }
    }
}
