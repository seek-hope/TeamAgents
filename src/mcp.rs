//! MCP configuration, session-scoped discovery and invocation.
mod config;
mod config_import;
pub(crate) mod oauth;
mod transport;
mod transport_catalog;
#[cfg(test)]
mod transport_tests;

use crate::Result;
pub(crate) use config::*;
pub(crate) use config_import::import_codex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{collections::BTreeSet, time::Instant};
pub(crate) use transport::{call_outcome_unknown, close_sessions, set_workspace};
use transport::{Scope, Session, RESPONSE_LIMIT};
pub(crate) use transport_catalog::list_model_tools;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct McpToolInfo {
    pub server: String,
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

const PAGE_LIMIT: usize = 32;
const ITEM_LIMIT: usize = 4096;

fn pages(session: &mut Session, method: &str, key: &str, deadline: Instant) -> Result<Vec<Value>> {
    let mut cursors = BTreeSet::new();
    let mut params = json!({});
    let mut out = Vec::new();
    let mut bytes = 0;
    for _ in 0..PAGE_LIMIT {
        let mut page = session.request(method, params, deadline)?;
        bytes += serde_json::to_vec(&page).map_err(|e| e.to_string())?.len();
        if bytes > RESPONSE_LIMIT {
            return Err("MCP paginated catalog exceeds 2 MiB".into());
        }
        let items = page.get_mut(key).ok_or_else(|| format!("invalid MCP {method} response: missing {key}"))?;
        let Value::Array(items) = items.take() else {
            return Err(format!("invalid MCP {method} response: expected {key} array"));
        };
        if out.len() + items.len() > ITEM_LIMIT {
            return Err(format!("MCP catalog exceeds {ITEM_LIMIT} entries"));
        }
        out.extend(items);
        match page.get("nextCursor") {
            None => return Ok(out),
            Some(Value::String(s)) if cursors.insert(s.clone()) => params = json!({"cursor":s}),
            Some(_) => return Err(format!("invalid or repeated MCP cursor in {method}")),
        }
    }
    Err(format!("MCP catalog exceeds {PAGE_LIMIT} pages"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireTool {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    input_schema: Value,
}

fn server_tools(scope: &Scope, name: &str, spec: &McpServerSpec, limit: Option<Instant>) -> Result<Vec<McpToolInfo>> {
    scope.with(name, spec, limit, |session, deadline| {
        if !session.has_tools() {
            return Ok(Vec::new());
        }
        let items = pages(session, "tools/list", "tools", deadline)?;
        let mut out = Vec::new();
        let mut names = BTreeSet::new();
        for item in items {
            if item.get("inputSchema").is_some_and(Value::is_null) {
                return Err("invalid MCP inputSchema: null".into());
            }
            let t: WireTool = serde_json::from_value(item)
                .map_err(|_| "invalid MCP tool: expected name, optional description and inputSchema object")?;
            if t.name.trim().is_empty()
                || (!t.input_schema.is_null() && t.input_schema.get("type").and_then(Value::as_str) != Some("object"))
            {
                return Err("invalid MCP tool name or inputSchema type".into());
            }
            if !spec.settings().allows_tool(&t.name) {
                continue;
            }
            if !names.insert(t.name.clone()) {
                return Err(format!("duplicate tool name in MCP server {name:?}"));
            }
            out.push(McpToolInfo {
                server: name.into(),
                name: t.name,
                description: t.description,
                input_schema: t.input_schema,
            });
        }
        Ok(out)
    })
}

fn one<'a>(cfg: &'a McpConfig, server: &str) -> Result<&'a McpServerSpec> {
    cfg.servers.get(server).ok_or_else(|| format!("unknown MCP server {server:?}"))
}

pub(crate) fn list_tools(server_filter: Option<&str>) -> Result<Vec<McpToolInfo>> {
    let cfg = load_config()?;
    if cfg.servers.is_empty() && server_filter.is_none() && config_path().is_err() {
        return Ok(Vec::new());
    }
    let scope = Scope::current()?;
    scope.prune(&cfg);
    if let Some(name) = server_filter {
        return server_tools(&scope, name, one(&cfg, name)?, None);
    }
    let mut out = Vec::new();
    let mut bytes = 0;
    for (name, spec) in &cfg.servers {
        if !spec.settings().enabled {
            continue;
        }
        let tools = match server_tools(&scope, name, spec, None) {
            Ok(tools) => tools,
            Err(e) if spec.settings().required => return Err(format!("required MCP server {name}: {e}")),
            Err(e) => vec![McpToolInfo {
                server: name.clone(),
                name: "(error)".into(),
                description: e,
                input_schema: Value::Null,
            }],
        };
        bytes += serde_json::to_vec(&tools).map_err(|e| e.to_string())?.len();
        if bytes > RESPONSE_LIMIT || out.len() + tools.len() > ITEM_LIMIT {
            return Err("MCP catalog exceeds the combined discovery limit; select a server".into());
        }
        out.extend(tools);
    }
    Ok(out)
}

pub(crate) fn list_tools_text(server_filter: Option<&str>) -> Result<String> {
    let tools = list_tools(server_filter)?;
    if tools.is_empty() {
        return Ok("No MCP tools available (configure servers with `teamagents mcp add`).".into());
    }
    Ok(tools
        .into_iter()
        .map(|t| format!("{}/{}: {}\ninputSchema: {}", t.server, t.name, t.description, t.input_schema))
        .collect::<Vec<_>>()
        .join("\n"))
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Resource {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    uri_template: Option<String>,
    #[serde(flatten)]
    metadata: Map<String, Value>,
}

pub(crate) fn resources_text(server: &str, templates: bool) -> Result<String> {
    let cfg = load_config()?;
    let scope = Scope::current()?;
    scope.prune(&cfg);
    resource_list(&scope, server, one(&cfg, server)?, templates)
}
fn resource_list(scope: &Scope, server: &str, spec: &McpServerSpec, templates: bool) -> Result<String> {
    scope.with(server, spec, None, |session, deadline| {
        let (method, key) =
            if templates { ("resources/templates/list", "resourceTemplates") } else { ("resources/list", "resources") };
        let mut resources = Vec::new();
        for item in pages(session, method, key, deadline)? {
            let r: Resource = serde_json::from_value(item).map_err(|_| "invalid MCP resource descriptor")?;
            let uri = if templates { &r.uri_template } else { &r.uri };
            if uri.as_deref().is_none_or(str::is_empty) || r.name.trim().is_empty() {
                return Err(format!("invalid MCP descriptor in {method}"));
            }
            resources.push(r);
        }
        Ok(json!({key:resources}).to_string())
    })
}

#[derive(Deserialize)]
struct ResourceRead {
    contents: Vec<ResourceContent>,
}
#[derive(Deserialize, Serialize)]
struct ResourceContent {
    uri: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    blob: Option<String>,
    #[serde(flatten)]
    metadata: Map<String, Value>,
}

pub(crate) fn read_resource_text(server: &str, uri: &str) -> Result<String> {
    let cfg = load_config()?;
    let scope = Scope::current()?;
    scope.prune(&cfg);
    resource_read(&scope, server, one(&cfg, server)?, uri)
}
fn resource_read(scope: &Scope, server: &str, spec: &McpServerSpec, uri: &str) -> Result<String> {
    if uri.trim().is_empty() {
        return Err("MCP resource URI cannot be empty".into());
    }
    scope.with(server, spec, None, |session, deadline| {
        let res = session.request("resources/read", json!({"uri":uri}), deadline)?;
        let read: ResourceRead = serde_json::from_value(res).map_err(|_| "invalid MCP resource contents")?;
        if read.contents.iter().any(|c| c.uri.is_empty() || c.text.is_some() == c.blob.is_some()) {
            return Err("invalid MCP resource contents: expected URI and text or blob".into());
        }
        Ok(json!({"contents":read.contents}).to_string())
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolResult {
    content: Vec<Value>,
    structured_content: Option<Map<String, Value>>,
    #[serde(default)]
    is_error: bool,
}

fn render_call(server: &str, tool: &str, value: Value) -> Result<String> {
    let res: ToolResult =
        serde_json::from_value(value).map_err(|_| transport::unknown("malformed tools/call result"))?;
    let mut parts = Vec::new();
    for item in res.content {
        let kind = item["type"].as_str().ok_or_else(|| transport::unknown("invalid MCP tool content type"))?;
        if kind == "text" {
            parts.push(item["text"].as_str().ok_or_else(|| transport::unknown("invalid MCP text content"))?.into());
        } else {
            parts.push(item.to_string());
        }
    }
    if let Some(structured) = res.structured_content {
        parts.push(json!({"structuredContent":structured}).to_string());
    }
    let rendered = parts.join("\n");
    if res.is_error {
        Err(format!("MCP tool `{server}/{tool}` failed: {rendered}"))
    } else {
        Ok(rendered)
    }
}

#[cfg(test)]
pub(crate) fn call_tool_text(server: &str, tool: &str, arguments: Option<&Value>) -> Result<String> {
    call_tool(server, tool, arguments, None)
}
pub(crate) fn call_tool_text_bound(
    server: &str,
    tool: &str,
    arguments: Option<&Value>,
    expected: &str,
) -> Result<String> {
    call_tool(server, tool, arguments, Some(expected))
}
fn call_tool(server: &str, tool: &str, arguments: Option<&Value>, expected: Option<&str>) -> Result<String> {
    let cfg = load_config()?;
    let scope = Scope::current()?;
    scope.prune(&cfg);
    call_resolved(&scope, server, one(&cfg, server)?, tool, arguments, expected)
}
fn call_resolved(
    scope: &Scope,
    server: &str,
    spec: &McpServerSpec,
    tool: &str,
    arguments: Option<&Value>,
    expected: Option<&str>,
) -> Result<String> {
    if tool.trim().is_empty() {
        return Err("mcp_call requires nonempty tool name".into());
    }
    if arguments.is_some_and(|a| !a.is_object()) {
        return Err("MCP tool arguments must be an object".into());
    }
    if !spec.settings().allows_tool(tool) {
        return Err(format!("MCP tool `{server}/{tool}` is disabled by configuration"));
    }
    if let Some(expected) = expected {
        if crate::mcp_binding::digest(server, spec)? != expected {
            return Err("MCP server configuration changed; review and authorize a new call".into());
        }
    }
    scope.with(server, spec, None, |session, deadline| {
        let res = session.request(
            "tools/call",
            json!({"name":tool,"arguments":arguments.cloned().unwrap_or_else(||json!({}))}),
            deadline,
        )?;
        render_call(server, tool, res)
    })
}
