//! OAuth for MCP uses public clients, a resource indicator at every exchange, and a
//! credential store inside the directory already excluded from workspaces and sessions.
mod callback;
mod discovery;
mod storage;
#[cfg(test)]
mod tests;

use crate::Result;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::json;
use std::{
    io::{self, Read, Write},
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use url::Url;

const SIGN_IN: &str = "MCP authorization required; run `teamagents mcp login NAME`";
const BAD_GRANT: &str = "Invalid or mismatched MCP OAuth grant";
const JSON_LIMIT: u64 = 128 * 1024;

// These types deliberately do not implement Debug.
#[derive(Deserialize, Serialize)]
struct Grant {
    resource: String,
    issuer: String,
    token_endpoint: String,
    configured_id: Option<String>,
    client_id: String,
    access_token: String,
    refresh_token: Option<String>,
    expires_at: Option<u64>,
}

fn now() -> Result<u64> {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).map_err(|_| "Invalid system clock".into())
}

/// ureq 2 applies its deadline after synchronous name resolution. Bound that step too,
/// including the number of stranded resolver threads if system DNS is unresponsive.
fn resolve(authority: &str) -> io::Result<Vec<std::net::SocketAddr>> {
    use std::{
        net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs},
        sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
    };
    if let Ok(addr) = authority.parse::<SocketAddr>() {
        return Ok(vec![addr]);
    }
    if let Some(port) = authority.strip_prefix("localhost:").and_then(|p| p.parse::<u16>().ok()) {
        return Ok(vec![
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
        ]);
    }
    static ACTIVE: AtomicUsize = AtomicUsize::new(0);
    ACTIVE
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| (n < 8).then_some(n + 1))
        .map_err(|_| io::ErrorKind::WouldBlock)?;
    struct Slot;
    impl Drop for Slot {
        fn drop(&mut self) {
            ACTIVE.fetch_sub(1, Ordering::Relaxed);
        }
    }
    let slot = Slot;
    let name = authority.to_owned();
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::Builder::new().name("mcp-oauth-dns".into()).spawn(move || {
        let _slot = slot;
        let result =
            name.to_socket_addrs().map(|addrs| addrs.filter(|a| !a.ip().to_canonical().is_loopback()).collect());
        let _ = tx.send(result);
    })?;
    rx.recv_timeout(Duration::from_secs(5)).map_err(|_| io::ErrorKind::TimedOut)?
}

fn http() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .resolver(resolve)
        .try_proxy_from_env(false)
        .redirects(0)
        .max_idle_connections(0)
        .timeout_connect(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .build()
}

fn json_body<T: DeserializeOwned>(response: ureq::Response) -> Result<T> {
    let mut buf = Vec::new();
    response
        .into_reader()
        .take(JSON_LIMIT + 1)
        .read_to_end(&mut buf)
        .map_err(|_| "Could not read MCP OAuth response")?;
    if buf.len() as u64 > JSON_LIMIT {
        return Err("MCP OAuth response is too large".into());
    }
    serde_json::from_slice(&buf).map_err(|_| "Invalid MCP OAuth response".into())
}

fn visible(s: &str) -> bool {
    !s.is_empty() && s.len() <= 16 * 1024 && s.bytes().all(|b| b.is_ascii_graphic())
}

// RFC 6750 b64token syntax. Never put unchecked provider input in a header.
fn bearer(s: &str) -> bool {
    let body = s.trim_end_matches('=');
    !body.is_empty()
        && s.len() <= 16 * 1024
        && body.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
}

struct Binding<'a> {
    resource: Url,
    client_id: Option<&'a str>,
}

impl<'a> Binding<'a> {
    fn new(resource: &str, client_id: Option<&'a str>) -> Result<Self> {
        if client_id.is_some_and(|s| !visible(s)) {
            return Err("Invalid MCP OAuth public client ID".into());
        }
        Ok(Self { resource: discovery::url(resource)?, client_id })
    }

    fn matches(&self, g: &Grant) -> bool {
        g.resource == self.resource.as_str()
            && g.configured_id.as_deref() == self.client_id
            && self.client_id.is_none_or(|id| id == g.client_id)
    }
}

#[derive(Deserialize)]
struct Tokens {
    token_type: String,
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    // Some ASes explicitly return the granted audience or issuer. Treat contradictory
    // information as a failed grant. The access token itself is opaque to the client.
    resource: Option<String>,
    aud: Option<serde_json::Value>,
    iss: Option<String>,
}

impl Tokens {
    fn apply(self, grant: &mut Grant, at: u64) -> Result<()> {
        let audience_ok = match &self.aud {
            None => true,
            Some(serde_json::Value::String(s)) => s == &grant.resource,
            Some(serde_json::Value::Array(a)) => a.len() == 1 && a[0].as_str() == Some(&grant.resource),
            _ => false,
        };
        if !self.token_type.eq_ignore_ascii_case("bearer")
            || !bearer(&self.access_token)
            || self.refresh_token.as_deref().is_some_and(|s| !visible(s))
            || self.expires_in == Some(0)
            || self.resource.as_ref().is_some_and(|r| r != &grant.resource)
            || self.iss.as_ref().is_some_and(|i| i != &grant.issuer)
            || !audience_ok
        {
            return Err(BAD_GRANT.into());
        }
        grant.expires_at = self.expires_in.map(|n| at.checked_add(n).ok_or(BAD_GRANT)).transpose()?;
        grant.access_token = self.access_token;
        if self.refresh_token.is_some() {
            grant.refresh_token = self.refresh_token;
        }
        Ok(())
    }
}

fn exchange(agent: &ureq::Agent, endpoint: &Url, form: &[(&str, &str)]) -> Result<Tokens> {
    match agent.post(endpoint.as_str()).set("Accept", "application/json").send_form(form) {
        Ok(r) if r.status() == 200 => json_body(r),
        Err(ureq::Error::Status(400, r)) => {
            #[derive(Deserialize)]
            struct ErrorCode {
                error: String,
            }
            if json_body::<ErrorCode>(r).is_ok_and(|e| e.error == "invalid_grant") {
                Err(SIGN_IN.into())
            } else {
                Err("MCP OAuth token request was rejected".into())
            }
        }
        _ => Err("MCP OAuth token request failed".into()),
    }
}

fn register(agent: &ureq::Agent, endpoint: Option<&Url>, redirect: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct Registration {
        client_id: String,
        token_endpoint_auth_method: Option<String>,
        client_secret: Option<String>,
        redirect_uris: Option<Vec<String>>,
    }
    let endpoint = endpoint.ok_or("MCP authorization server requires a configured public client ID")?;
    let r = agent
        .post(endpoint.as_str())
        .set("Accept", "application/json")
        .send_json(json!({
            "client_name":"TeamAgents", "application_type":"native", "redirect_uris":[redirect],
            "grant_types":["authorization_code", "refresh_token"], "response_types":["code"],
            "token_endpoint_auth_method":"none"
        }))
        .map_err(|_| "MCP OAuth public client registration failed")?;
    if r.status() != 201 {
        return Err("MCP OAuth public client registration failed".into());
    }
    let reg: Registration = json_body(r)?;
    if !visible(&reg.client_id)
        || reg.client_secret.is_some()
        || reg.token_endpoint_auth_method.as_deref().is_some_and(|v| v != "none")
        || reg.redirect_uris.is_some_and(|uris| !uris.iter().any(|v| v == redirect))
    {
        return Err("Invalid MCP OAuth public client registration".into());
    }
    Ok(reg.client_id)
}

fn authorize(binding: &Binding<'_>, show: impl FnOnce(&Url) -> Result<()>) -> Result<Grant> {
    let agent = http();
    let as_meta = discovery::discover(&agent, &binding.resource)?;
    let attempt = callback::Attempt::new(&as_meta.issuer, as_meta.requires_iss)?;
    let client_id = match binding.client_id {
        Some(id) => id.to_owned(),
        None => register(&agent, as_meta.registration.as_ref(), &attempt.redirect)?,
    };
    let url = attempt.authorization_url(as_meta.authorize, &client_id, &binding.resource, as_meta.scope.as_deref())?;
    show(&url)?;
    let code = attempt.wait()?;
    let tokens = exchange(
        &agent,
        &as_meta.token,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", &client_id),
            ("resource", binding.resource.as_str()),
            ("code", &code),
            ("code_verifier", &attempt.verifier),
            ("redirect_uri", &attempt.redirect),
        ],
    )?;
    let mut g = Grant {
        resource: binding.resource.to_string(),
        issuer: as_meta.issuer,
        token_endpoint: as_meta.token.to_string(),
        configured_id: binding.client_id.map(str::to_owned),
        client_id,
        access_token: String::new(),
        refresh_token: None,
        expires_at: None,
    };
    tokens.apply(&mut g, now()?)?;
    Ok(g)
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "Set HOME to a trusted user directory for MCP OAuth".into())
}

pub(crate) fn login(name: &str, resource: &str, client_id: Option<&str>) -> Result<()> {
    let binding = Binding::new(resource, client_id)?;
    let store = storage::Locked::open(&home()?, name, true)?.ok_or("Cannot open MCP OAuth store")?;
    let grant = authorize(&binding, |url| {
        writeln!(io::stderr().lock(), "Open this URL in your browser to authorize MCP access:\n{url}")
            .map_err(|_| "Cannot display MCP authorization URL".into())
    })?;
    store.save(&grant)
}

pub(crate) fn logout(name: &str, resource: &str, client_id: Option<&str>) -> Result<()> {
    Binding::new(resource, client_id)?;
    if let Some(store) = storage::Locked::open(&home()?, name, false)? {
        store.clear()?;
    }
    Ok(())
}

pub(crate) fn configured(name: &str, resource: &str, client_id: Option<&str>) -> Result<bool> {
    let binding = Binding::new(resource, client_id)?;
    // Unauthenticated MCP servers are usable in minimal environments without HOME.
    let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) else { return Ok(false) };
    let Some(store) = storage::Locked::open(std::path::Path::new(&home), name, false)? else { return Ok(false) };
    Ok(store.load()?.is_some_and(|g| binding.matches(&g)))
}

/// Mark a 401 for the credential actually sent. A delayed response must leave a
/// concurrently refreshed grant alone. Never repeat the failed MCP request here.
pub(crate) fn rejected(name: &str, resource: &str, client_id: Option<&str>, rejected_bearer: &str) -> Result<()> {
    if !bearer(rejected_bearer) {
        return Ok(());
    }
    let binding = Binding::new(resource, client_id)?;
    if let Some(store) = storage::Locked::open(&home()?, name, false)? {
        expire_if_current(&store, &binding, rejected_bearer)?;
    }
    Ok(())
}

fn expire_if_current(store: &storage::Locked, binding: &Binding<'_>, rejected_bearer: &str) -> Result<()> {
    if let Some(mut g) = store.load()?.filter(|g| binding.matches(g) && g.access_token == rejected_bearer) {
        g.expires_at = Some(0);
        store.save(&g)?;
    }
    Ok(())
}

pub(crate) fn access_token(name: &str, resource: &str, client_id: Option<&str>) -> Result<String> {
    let binding = Binding::new(resource, client_id)?;
    let store = storage::Locked::open(&home()?, name, false)?.ok_or(SIGN_IN)?;
    token(&store, &binding, now()?)
}

fn token(store: &storage::Locked, binding: &Binding<'_>, at: u64) -> Result<String> {
    let mut g = store.load()?.filter(|g| binding.matches(g)).ok_or(SIGN_IN)?;
    let issuer = discovery::delegated(&binding.resource, &g.issuer)?;
    let endpoint = discovery::delegated(&issuer, &g.token_endpoint)?;
    if !visible(&g.client_id) || !bearer(&g.access_token) || g.refresh_token.as_deref().is_some_and(|s| !visible(s)) {
        return Err(BAD_GRANT.into());
    }
    if g.expires_at.is_none_or(|n| n > at.saturating_add(if g.refresh_token.is_some() { 60 } else { 0 })) {
        return Ok(g.access_token);
    }
    let refresh = g.refresh_token.as_deref().ok_or(SIGN_IN)?;
    // Use only the token endpoint that issued this grant. Rediscovery during refresh
    // could send an existing refresh token to a different issuer or endpoint.
    match exchange(
        &http(),
        &endpoint,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh),
            ("client_id", &g.client_id),
            ("resource", &g.resource),
        ],
    ) {
        Ok(tokens) => tokens.apply(&mut g, now()?)?,
        Err(e) if e == SIGN_IN => {
            store.clear()?;
            return Err(e);
        }
        Err(e) => return Err(e),
    }
    store.save(&g)?;
    Ok(g.access_token)
}
