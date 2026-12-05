//! RFC 9728 protected resource and RFC 8414 / OpenID authorization server discovery.
use super::{json_body, Result};
use serde::{de::DeserializeOwned, Deserialize};
use url::{Host, Url};

const BAD_URL: &str = "Unsafe MCP OAuth URL";
const BAD_META: &str = "Invalid or mismatched MCP OAuth metadata";
const CHALLENGE: &str = "Invalid MCP bearer challenge";

fn loopback(u: &Url) -> bool {
    match u.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => std::net::IpAddr::V6(ip).to_canonical().is_loopback(),
        Some(Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        _ => false,
    }
}

pub(super) fn url(raw: &str) -> Result<Url> {
    if raw.len() > 8192 || raw.chars().any(|c| c.is_whitespace() || c.is_control() || c == '\\') {
        return Err(BAD_URL.into());
    }
    let u = Url::parse(raw).map_err(|_| BAD_URL)?;
    if u.host().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
        || u.fragment().is_some()
        || !(u.scheme() == "https" || u.scheme() == "http" && loopback(&u))
    {
        return Err(BAD_URL.into());
    }
    Ok(u)
}

pub(super) fn delegated(from: &Url, raw: &str) -> Result<Url> {
    let to = url(raw)?;
    // A network resource cannot designate a service on the client's loopback interface.
    if !loopback(from) && loopback(&to) {
        return Err(BAD_URL.into());
    }
    Ok(to)
}

fn metadata<T: DeserializeOwned>(agent: &ureq::Agent, candidates: Vec<Url>) -> Result<T> {
    for endpoint in candidates {
        match agent.get(endpoint.as_str()).set("Accept", "application/json").call() {
            Ok(r) if r.status() == 200 => return json_body(r),
            Err(ureq::Error::Status(404 | 405, _)) => continue,
            _ => return Err("MCP OAuth metadata request failed".into()),
        }
    }
    Err("MCP OAuth metadata unavailable".into())
}

#[derive(Default)]
struct Challenge {
    location: Option<String>,
    scope: Option<String>,
}

// Split the HTTP challenge list only at unquoted commas (RFC 9110). Parameters
// continue the preceding challenge; never interpret a Basic/Digest parameter as Bearer.
fn challenge(header: &str, out: &mut Challenge) -> Result<()> {
    let mut fields = Vec::new();
    let (mut quoted, mut escaped, mut start) = (false, false, 0);
    for (i, c) in header.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => {
                fields.push(&header[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if quoted {
        return Err(CHALLENGE.into());
    }
    fields.push(&header[start..]);
    let mut bearer = false;
    for field in fields {
        let field = field.trim();
        let end = field.find([' ', '\t', '=']).unwrap_or(field.len());
        let mut name = &field[..end];
        let mut rest = field[end..].trim_start();
        if !rest.starts_with('=') {
            bearer = name.eq_ignore_ascii_case("Bearer");
            let Some(param) = rest.split_once('=') else { continue };
            name = param.0.trim_end();
            rest = &rest[name.len()..];
        }
        if !bearer {
            continue;
        }
        let dest = if name.eq_ignore_ascii_case("resource_metadata") {
            &mut out.location
        } else if name.eq_ignore_ascii_case("scope") {
            &mut out.scope
        } else {
            continue;
        };
        let value = rest.trim_start().strip_prefix('=').ok_or(CHALLENGE)?.trim();
        let value = if value.starts_with('"') {
            value.strip_prefix('"').and_then(|s| s.strip_suffix('"')).ok_or(CHALLENGE)?
        } else {
            value
        };
        if value.is_empty() || value.contains(['\\', '"']) || dest.replace(value.to_owned()).is_some() {
            return Err(CHALLENGE.into());
        }
    }
    Ok(())
}

fn well_known(base: &Url, kind: &str, with_path: bool) -> Url {
    let mut u = base.clone();
    u.set_query(None);
    let suffix = if with_path && base.path() != "/" { base.path() } else { "" };
    u.set_path(&format!("/.well-known/{kind}{suffix}"));
    u
}

#[derive(Deserialize)]
struct ResourceMetadata {
    resource: String,
    authorization_servers: Vec<String>,
    scopes_supported: Option<Vec<String>>,
    bearer_methods_supported: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct ServerMetadata {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    code_challenge_methods_supported: Vec<String>,
    response_types_supported: Option<Vec<String>>,
    grant_types_supported: Option<Vec<String>>,
    token_endpoint_auth_methods_supported: Option<Vec<String>>,
    #[serde(default)]
    authorization_response_iss_parameter_supported: bool,
}

pub(super) struct Server {
    pub issuer: String,
    pub authorize: Url,
    pub token: Url,
    pub registration: Option<Url>,
    pub requires_iss: bool,
    pub scope: Option<String>,
}

fn contains(list: &[String], s: &str) -> bool {
    list.iter().any(|v| v == s)
}

fn scope_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b == 0x21 || (0x23..=0x5b).contains(&b) || (0x5d..=0x7e).contains(&b))
}

pub(super) fn discover(agent: &ureq::Agent, resource: &Url) -> Result<Server> {
    // A GET has no MCP side effects. Drop any response body (it may be an open SSE stream).
    let mut ch = Challenge::default();
    match agent.get(resource.as_str()).set("Accept", "text/event-stream").call() {
        Err(ureq::Error::Status(401 | 403, r)) => {
            for value in r.all("WWW-Authenticate") {
                challenge(value, &mut ch)?;
            }
        }
        Ok(r) if r.status() / 100 == 2 => {}
        Err(ureq::Error::Status(404 | 405 | 406 | 400, _)) => {}
        _ => return Err("Could not discover MCP OAuth resource".into()),
    }
    let candidates = match ch.location {
        Some(loc) => {
            let u = url(&loc)?;
            if u.origin() != resource.origin() {
                return Err("Cross-origin MCP resource metadata challenge".into());
            }
            vec![u]
        }
        None => {
            let mut urls = vec![
                well_known(resource, "oauth-protected-resource", true),
                well_known(resource, "oauth-protected-resource", false),
            ];
            urls.dedup();
            urls
        }
    };
    let rm: ResourceMetadata = metadata(agent, candidates)?;
    if url(&rm.resource)? != *resource || rm.bearer_methods_supported.as_ref().is_some_and(|v| !contains(v, "header")) {
        return Err(BAD_META.into());
    }
    let scope = match ch.scope {
        Some(s) if s.split(' ').all(scope_token) => Some(s),
        Some(_) => return Err(BAD_META.into()),
        None => match rm.scopes_supported {
            Some(v) if !v.iter().all(|s| scope_token(s)) => return Err(BAD_META.into()),
            Some(v) if !v.is_empty() => Some(v.join(" ")),
            _ => None,
        },
    };
    let issuer_id = rm.authorization_servers.first().ok_or(BAD_META)?;
    let issuer = delegated(resource, issuer_id)?;
    if issuer.query().is_some() {
        return Err(BAD_META.into());
    }
    let mut appended = issuer.clone();
    appended.set_path(&format!("{}/.well-known/openid-configuration", issuer.path().trim_end_matches('/')));
    let mut candidates = vec![
        well_known(&issuer, "oauth-authorization-server", true),
        well_known(&issuer, "openid-configuration", true),
        appended,
    ];
    candidates.dedup();
    let as_meta: ServerMetadata = metadata(agent, candidates)?;
    if &as_meta.issuer != issuer_id
        || !contains(&as_meta.code_challenge_methods_supported, "S256")
        || as_meta.response_types_supported.as_ref().is_some_and(|v| !contains(v, "code"))
        || as_meta.grant_types_supported.as_ref().is_some_and(|v| !contains(v, "authorization_code"))
        || as_meta.token_endpoint_auth_methods_supported.as_ref().is_some_and(|v| !contains(v, "none"))
    {
        return Err("MCP issuer metadata does not match or does not support public S256 authorization".into());
    }
    let endpoint = |raw: &str| delegated(&issuer, raw);
    Ok(Server {
        issuer: as_meta.issuer,
        authorize: endpoint(&as_meta.authorization_endpoint)?,
        token: endpoint(&as_meta.token_endpoint)?,
        registration: as_meta.registration_endpoint.as_deref().map(endpoint).transpose()?,
        requires_iss: as_meta.authorization_response_iss_parameter_supported,
        scope,
    })
}
