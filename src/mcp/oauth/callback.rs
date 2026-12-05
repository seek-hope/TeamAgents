//! RFC 8252 loopback redirect and RFC 7636 S256 proof of possession.
use super::{visible, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    time::{Duration, Instant},
};
use url::{form_urlencoded, Url};

fn random() -> Result<String> {
    let mut bytes = [0; 32];
    SystemRandom::new().fill(&mut bytes).map_err(|_| "MCP OAuth randomness unavailable")?;
    Ok(B64.encode(bytes))
}

pub(super) fn challenge(value: &str) -> String {
    B64.encode(digest::digest(&digest::SHA256, value.as_bytes()))
}

pub(super) struct Attempt {
    listener: TcpListener,
    state: String,
    pub(super) verifier: String,
    pub(super) redirect: String,
    issuer: String,
    requires_iss: bool,
    host: String,
    path: String,
}

impl Attempt {
    pub(super) fn new(issuer: &str, requires_iss: bool) -> Result<Self> {
        let listener =
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| "Cannot bind MCP OAuth loopback listener")?;
        listener.set_nonblocking(true).map_err(|_| "Cannot configure MCP OAuth loopback listener")?;
        let host = listener.local_addr().map_err(|_| "Cannot inspect MCP OAuth loopback listener")?.to_string();
        // RFC 9700 mix-up defense for multiple ASes. Without RFC 9207, register a
        // distinct redirect URI per issuer. Only the ephemeral port varies per login.
        let path = if requires_iss {
            "/mcp/oauth/callback".into()
        } else {
            format!("/mcp/oauth/callback/{}", challenge(issuer))
        };
        Ok(Self {
            listener,
            redirect: format!("http://{host}{path}"),
            host,
            path,
            state: random()?,
            verifier: random()?,
            issuer: issuer.to_owned(),
            requires_iss,
        })
    }

    pub(super) fn authorization_url(
        &self,
        mut endpoint: Url,
        client_id: &str,
        resource: &Url,
        scope: Option<&str>,
    ) -> Result<Url> {
        let proof = challenge(&self.verifier);
        let fields = [
            ("response_type", "code"),
            ("client_id", client_id),
            ("state", &self.state),
            ("code_challenge", &proof),
            ("code_challenge_method", "S256"),
            ("redirect_uri", &self.redirect),
            ("resource", resource.as_str()),
        ];
        if endpoint.query_pairs().any(|(k, _)| k == "scope" || fields.iter().any(|(name, _)| k == *name)) {
            return Err("Conflicting parameters in MCP authorization endpoint".into());
        }
        endpoint.query_pairs_mut().extend_pairs(fields);
        if let Some(scope) = scope {
            endpoint.query_pairs_mut().append_pair("scope", scope);
        }
        Ok(endpoint)
    }

    fn parse(&self, headers: &str) -> Option<Result<String>> {
        let mut lines = headers.split("\r\n");
        let mut request = lines.next()?.split(' ');
        if request.next()? != "GET" {
            return None;
        }
        let (path, query) = request.next()?.split_once('?')?;
        if path != self.path || query.contains('#') || request.next()? != "HTTP/1.1" || request.next().is_some() {
            return None;
        }
        let mut host = None;
        for line in lines.take_while(|s| !s.is_empty()) {
            let (name, val) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("Host") && host.replace(val.trim()).is_some() {
                return None;
            }
        }
        if host != Some(&self.host) {
            return None;
        }
        let mut fields = std::collections::BTreeMap::new();
        for (k, v) in form_urlencoded::parse(query.as_bytes()) {
            if fields.insert(k, v).is_some() {
                return None;
            }
        }
        if fields.get("state")? != &self.state {
            return None;
        }
        let iss = fields.get("iss");
        if (self.requires_iss && iss.is_none()) || iss.is_some_and(|s| s != &self.issuer) {
            return None;
        }
        if fields.contains_key("error") {
            return Some(Err("MCP authorization declined or failed".into()));
        }
        Some(
            fields
                .get("code")
                .filter(|v| visible(v))
                .map(ToString::to_string)
                .ok_or_else(|| "Invalid MCP authorization code".into()),
        )
    }

    fn read(&self, stream: &mut TcpStream, deadline: Instant) -> Option<Result<String>> {
        const LIMIT: usize = 16 * 1024;
        let mut buf = [0; 1024];
        let mut bytes = Vec::new();
        while bytes.len() < LIMIT {
            stream.set_read_timeout(Some(deadline.checked_duration_since(Instant::now())?)).ok()?;
            let n = stream.read(&mut buf).ok()?;
            if n == 0 {
                return None;
            }
            let start = bytes.len().saturating_sub(3);
            bytes.extend_from_slice(&buf[..n]);
            if let Some(i) = bytes[start..].windows(4).position(|w| w == b"\r\n\r\n") {
                let end = start + i + 4;
                return (end <= LIMIT).then(|| self.parse(std::str::from_utf8(&bytes[..end]).ok()?)).flatten();
            }
        }
        None
    }

    pub(super) fn wait(&self) -> Result<String> {
        let deadline = Instant::now() + Duration::from_secs(300);
        while Instant::now() < deadline {
            let (mut stream, peer) = match self.listener.accept() {
                Ok(pair) => pair,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(15));
                    continue;
                }
                Err(_) => return Err("MCP OAuth loopback listener failed".into()),
            };
            if !peer.ip().is_loopback() {
                continue;
            }
            let result = self.read(&mut stream, deadline.min(Instant::now() + Duration::from_secs(2)));
            let (status, body) = if matches!(result, Some(Ok(_))) {
                ("200 OK", "Return to TeamAgents to finish authorization.")
            } else {
                ("400 Bad Request", "Unrecognized or unsuccessful authorization callback.")
            };
            stream.set_write_timeout(Some(Duration::from_secs(1))).map_err(|_| "MCP OAuth callback failed")?;
            let _ = write!(stream,"HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
            if let Some(result) = result {
                return result;
            }
        }
        Err("MCP OAuth login timed out".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binds_pkce_state_host_path_and_issuer() {
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let a = Attempt::new("https://issuer.example", true).unwrap();
        assert_ne!(a.state, a.verifier);
        assert_eq!(B64.decode(&a.verifier).unwrap().len(), 32);
        let cb = format!(
            "GET {}?state={}&iss=https://issuer.example&code=fake HTTP/1.1\r\nHost: {}\r\n\r\n",
            a.path, a.state, a.host
        );
        assert_eq!(a.parse(&cb).unwrap().unwrap(), "fake");
        for bad in [
            cb.replace(&a.host, "other"),
            cb.replace(&a.path, "/other"),
            cb.replace(&a.state, "wrong"),
            cb.replace("&iss=", "&state=x&iss="),
            cb.replace("issuer.example", "other.example"),
            cb.replace("iss=", "absent="),
            cb.replace("GET ", "POST "),
            cb.replace("Host:", "Host: invalid\r\nHost:"),
        ] {
            assert!(a.parse(&bad).is_none());
        }
        let b = Attempt::new("https://one.example", false).unwrap();
        let c = Attempt::new("https://two.example", false).unwrap();
        assert_ne!(b.path, c.path);
    }
}
