use super::{remaining, WireError, WireResult, RESPONSE_LIMIT};
use crate::{mcp::oauth, Result};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env,
    io::{BufRead, BufReader, Read},
    time::{Duration, Instant},
};

pub(super) struct HttpPeer {
    agent: ureq::Agent,
    name: String,
    url: String,
    bearer: Option<String>,
    headers: BTreeMap<String, String>,
    client_id: Option<String>,
    oauth: bool,
    pub(super) protocol: Option<String>,
    session: Option<String>,
}

impl HttpPeer {
    pub(super) fn open(
        name: &str,
        url: &str,
        bearer: Option<String>,
        headers: BTreeMap<String, String>,
        client_id: Option<String>,
    ) -> Result<Self> {
        let oauth = bearer.is_none()
            && !headers.keys().any(|k| k.eq_ignore_ascii_case("Authorization"))
            && (client_id.is_some() || oauth::configured(name, url, client_id.as_deref())?);
        Ok(Self {
            agent: ureq::AgentBuilder::new().redirects(0).max_idle_connections(0).build(),
            name: name.into(),
            url: url.into(),
            bearer,
            headers,
            client_id,
            oauth,
            protocol: None,
            session: None,
        })
    }

    fn request(&self, method: &str, deadline: Instant) -> Result<ureq::Request> {
        let from_env = |var: &str| {
            env::var(var)
                .ok()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| format!("MCP HTTP environment variable {var} is not set"))
        };
        let mut req = self.agent.request(method, &self.url).set("Accept", "application/json, text/event-stream");
        if method == "POST" {
            req = req.set("Content-Type", "application/json");
        }
        for (header, var) in &self.headers {
            let v = from_env(var)?;
            if !valid_header(&v) {
                return Err(format!("invalid MCP HTTP header value in {var}"));
            }
            req = req.set(header, &v);
        }
        let token = if let Some(var) = &self.bearer {
            Some(from_env(var)?)
        } else if self.oauth {
            Some(oauth::access_token(&self.name, &self.url, self.client_id.as_deref())?)
        } else {
            None
        };
        if let Some(token) = token {
            if !valid_header(&token) {
                return Err("invalid MCP bearer credential".into());
            }
            req = req.set("Authorization", &format!("Bearer {token}"));
        }
        if let Some(sid) = &self.session {
            req = req.set("Mcp-Session-Id", sid);
        }
        if let Some(version) = &self.protocol {
            req = req.set("MCP-Protocol-Version", version);
        }
        Ok(req.timeout(remaining(deadline)?))
    }

    pub(super) fn post(&mut self, frame: &[u8], init: bool, deadline: Instant) -> WireResult<ureq::Response> {
        let req = self.request("POST", deadline).map_err(WireError::Local)?;
        let oauth_bearer = if self.oauth {
            req.header("Authorization").and_then(|v| v.strip_prefix("Bearer ")).map(str::to_owned)
        } else {
            None
        };
        let res = req.send_bytes(frame).map_err(|e| match e {
            ureq::Error::Status(code @ (401 | 403), _) => {
                // Do not attempt DELETE with a refreshed credential after authorization failed.
                self.session = None;
                if code == 401 {
                    if let Some(bearer) = oauth_bearer.as_deref() {
                        let _ = oauth::rejected(&self.name, &self.url, self.client_id.as_deref(), bearer);
                    }
                }
                let name = &self.name;
                WireError::Local(format!(
                    "MCP HTTP authorization rejected ({code}). Check credentials or run `teamagents mcp login {name}`"
                ))
            }
            ureq::Error::Status(404, _) if self.session.take().is_some() => {
                WireError::Local("MCP HTTP session expired (404)".into())
            }
            ureq::Error::Status(code, _) => WireError::Lost(format!("MCP HTTP server returned {code}")),
            // Do not include the URL, peer diagnostics, or header values in durable errors.
            ureq::Error::Transport(e) => WireError::Lost(format!("MCP HTTP transport failed ({:?})", e.kind())),
        })?;
        if !(200..300).contains(&res.status()) {
            return Err(WireError::Lost(format!("unexpected MCP HTTP status {}", res.status())));
        }
        if let Some(sid) = res.header("Mcp-Session-Id") {
            if sid.len() > 1024 || !valid_header(sid) || sid.contains(' ') {
                return Err(WireError::Lost("invalid MCP session ID".into()));
            }
            if init {
                self.session = Some(sid.to_owned());
            } else if self.session.as_deref() != Some(sid) {
                return Err(WireError::Lost("MCP server changed session ID".into()));
            }
        }
        Ok(res)
    }
}

fn valid_header(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

impl Drop for HttpPeer {
    fn drop(&mut self) {
        if self.session.is_some() {
            // DELETE is best effort; servers may explicitly decline termination with 405.
            if let Ok(req) = self.request("DELETE", Instant::now() + Duration::from_secs(1)) {
                let _ = req.call();
            }
        }
    }
}

pub(super) fn response(
    res: ureq::Response,
    id: u64,
    deadline: Instant,
    mut message: impl FnMut(Value) -> WireResult<Option<Value>>,
) -> WireResult<Value> {
    let content_type =
        res.header("Content-Type").unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let mut body = BufReader::new(res.into_reader().take(RESPONSE_LIMIT as u64 + 1));
    let read_error = |_| WireError::Lost("incomplete or timed out MCP HTTP response".into());
    match content_type.as_str() {
        "application/json" => {
            let mut raw = Vec::new();
            body.read_to_end(&mut raw).map_err(read_error)?;
            if raw.len() > RESPONSE_LIMIT {
                return Err(WireError::Lost("MCP HTTP response exceeds 2 MiB".into()));
            }
            let val =
                serde_json::from_slice(&raw).map_err(|_| WireError::Lost("invalid MCP HTTP JSON response".into()))?;
            message(val)?.ok_or_else(|| WireError::Lost(format!("missing MCP response for ID {id}")))
        }
        "text/event-stream" => {
            // Stop at the matching event: a Streamable HTTP server may keep the stream open.
            let mut data = String::new();
            let mut event = String::new();
            let mut used = 0;
            let mut line = String::new();
            loop {
                remaining(deadline).map_err(WireError::Lost)?;
                line.clear();
                let n = body.read_line(&mut line).map_err(read_error)?;
                used += n;
                if used > RESPONSE_LIMIT {
                    return Err(WireError::Lost("MCP event stream exceeds 2 MiB".into()));
                }
                if n == 0 {
                    return Err(WireError::Lost(format!("MCP event stream ended before response ID {id}")));
                }
                let line = line.trim_end_matches(['\n', '\r']);
                if line.is_empty() {
                    if !data.is_empty() && (event.is_empty() || event == "message") {
                        let val = serde_json::from_str(&data)
                            .map_err(|_| WireError::Lost("invalid MCP event JSON".into()))?;
                        if let Some(result) = message(val)? {
                            return Ok(result);
                        }
                    }
                    data.clear();
                    event.clear();
                } else if let Some((k, v)) = line.split_once(':') {
                    let v = v.strip_prefix(' ').unwrap_or(v);
                    if k == "data" {
                        if !data.is_empty() {
                            data.push('\n');
                        }
                        data.push_str(v);
                    }
                    if k == "event" {
                        event = v.into();
                    }
                }
            }
        }
        _ => Err(WireError::Lost("expected MCP application/json or text/event-stream response".into())),
    }
}
