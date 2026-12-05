use crate::{mcp, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ring::digest::{digest as hash, SHA256};

/// Bind the operation to the registered endpoint and policy, without persisting credentials.
pub(crate) fn digest(server: &str, spec: &mcp::McpServerSpec) -> Result<String> {
    let bytes = serde_json::to_vec(&(server, spec)).map_err(|e| e.to_string())?;
    Ok(URL_SAFE_NO_PAD.encode(hash(&SHA256, &bytes)))
}

pub(crate) fn for_call(server: &str, tool: &str) -> Result<String> {
    let config = mcp::load_config()?;
    let spec = config.servers.get(server).ok_or_else(|| format!("unknown MCP server: {server}"))?;
    if !spec.settings().enabled || !spec.settings().allows_tool(tool) {
        return Err(format!("MCP tool {server}/{tool} is disabled"));
    }
    digest(server, spec)
}
