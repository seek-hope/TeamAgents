use super::*;
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader},
    net::{TcpListener, TcpStream},
    os::unix::fs::{symlink, DirBuilderExt, PermissionsExt},
    time::Instant,
};
use url::form_urlencoded;

struct Home(PathBuf);
impl Home {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("mcp-oauth-{}", uuid::Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
    fn open(&self) -> storage::Locked {
        storage::Locked::open(&self.0, "fixture", true).unwrap().unwrap()
    }
}
impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Fake {
    listener: TcpListener,
    origin: String,
}
impl Fake {
    fn new() -> Self {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        Self { listener, origin }
    }
    fn respond(&self, path: &str, status: u16, headers: &str, body: serde_json::Value) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut stream = loop {
            match self.listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                _ => panic!("missing fixture request for {path}"),
            }
        };
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut reader = BufReader::new(&stream);
        let mut request = String::new();
        reader.read_line(&mut request).unwrap();
        assert_eq!(request.trim_end(), format!("{path} HTTP/1.1"));
        let mut len = 0;
        for line in reader.by_ref().lines() {
            let line = line.unwrap();
            if line.is_empty() {
                break;
            }
            let (k, v) = line.split_once(':').unwrap();
            assert!(!k.eq_ignore_ascii_case("Authorization"));
            if k.eq_ignore_ascii_case("Content-Length") {
                len = v.trim().parse().unwrap();
            }
        }
        let mut data = vec![0; len];
        reader.read_exact(&mut data).unwrap();
        let body = body.to_string();
        write!(stream, "HTTP/1.1 {status} Fixture\r\nConnection: close\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        data
    }
}

fn params(body: &[u8]) -> BTreeMap<String, String> {
    form_urlencoded::parse(body).into_owned().collect()
}

#[test]
fn public_client_login_and_locked_rotating_refresh() {
    for configured_id in [None, Some("fixture-public")] {
        let rs = Fake::new();
        let asrv = Fake::new();
        let resource = format!("{}/tools/mcp", rs.origin);
        let issuer = format!("{}/tenant", asrv.origin);
        let binding = Binding::new(&resource, configured_id).unwrap();
        let home = Home::new();
        std::thread::scope(|scope| {
            let fixture = scope.spawn(|| {
                rs.respond("GET /tools/mcp", 401, &format!("WWW-Authenticate: Basic realm=\"x,y\", Bearer resource_metadata=\"{}/meta\", scope=\"tools.read\"\r\n",rs.origin),json!({}));
                rs.respond("GET /meta", 200, "", json!({"resource": resource, "authorization_servers":[issuer], "scopes_supported":["tools.read", "tools.write"]}));
                asrv.respond("GET /.well-known/oauth-authorization-server/tenant", 200, "", json!({
                    "issuer": issuer, "authorization_endpoint":format!("{}/authorize",asrv.origin), "token_endpoint":format!("{}/token",asrv.origin),
                    "registration_endpoint":format!("{}/register",asrv.origin), "code_challenge_methods_supported":["S256"], "authorization_response_iss_parameter_supported":true
                }));
                let registration = configured_id.is_none().then(|| {
                    let body = asrv.respond("POST /register", 201, "", json!({"client_id":"fixture-public","token_endpoint_auth_method":"none"}));
                    let r: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(r["token_endpoint_auth_method"], "none");
                    r["redirect_uris"][0].as_str().unwrap().to_string()
                });
                let code_post = params(&asrv.respond("POST /token", 200, "", json!({"access_token":"fake-old","refresh_token":"fake-refresh","token_type":"Bearer","expires_in":8,"resource":resource})));
                if let Some(redirect) = registration { assert_eq!(code_post["redirect_uri"], redirect); }
                assert_eq!(code_post["grant_type"], "authorization_code");
                assert_eq!(code_post["client_id"], "fixture-public");
                assert_eq!(code_post["resource"], resource);
                assert_eq!(code_post["code"], "fake-code");
                let refresh = params(&asrv.respond("POST /token", 200, "", json!({"access_token":"fake-new","refresh_token":"fake-rotated","token_type":"bearer","expires_in":3600,"aud":[resource],"iss":issuer})));
                assert_eq!(refresh["grant_type"], "refresh_token");
                assert_eq!(refresh["client_id"], "fixture-public");
                assert_eq!(refresh["resource"], resource);
                assert_eq!(refresh["refresh_token"], "fake-refresh");
                code_post
            });
            let mut proof = String::new();
            let g = authorize(&binding, |url| {
                let f: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
                assert_eq!(url.path(), "/authorize");
                assert_eq!(f["scope"], "tools.read");
                assert_eq!(f["resource"], resource);
                assert_eq!(f["response_type"], "code");
                assert_eq!(f["code_challenge_method"], "S256");
                proof = f["code_challenge"].clone();
                let redirect = Url::parse(&f["redirect_uri"]).unwrap();
                let host = format!("127.0.0.1:{}", redirect.port().unwrap());
                // Queue unrelated state and issuer callbacks before the valid one.
                for (state, iss) in [("wrong", issuer.as_str()), (&f["state"], "wrong"), (&f["state"], issuer.as_str())]
                {
                    let mut s = TcpStream::connect(&host).unwrap();
                    write!(
                        s,
                        "GET {}?state={state}&code=fake-code&iss={iss} HTTP/1.1\r\nHost: {host}\r\n\r\n",
                        redirect.path()
                    )
                    .unwrap();
                }
                Ok(())
            })
            .unwrap();
            let store = home.open();
            store.save(&g).unwrap();
            drop(store);
            let wrong = Binding::new(&format!("{}/sibling", rs.origin), configured_id).unwrap();
            assert_eq!(token(&home.open(), &wrong, now().unwrap()).unwrap_err(), SIGN_IN);
            for job in (0..3).map(|_| scope.spawn(|| token(&home.open(), &binding, now().unwrap()))).collect::<Vec<_>>()
            {
                assert_eq!(job.join().unwrap().unwrap(), "fake-new");
            }
            let store = home.open();
            assert_eq!(store.load().unwrap().unwrap().refresh_token.as_deref(), Some("fake-rotated"));
            store.clear().unwrap();
            assert!(store.load().unwrap().is_none());
            assert_eq!(callback::challenge(&fixture.join().unwrap()["code_verifier"]), proof);
        });
    }
}

#[test]
fn validates_https_and_origin_before_using_metadata_or_tokens() {
    for s in [
        "http://example.org/mcp",
        "http://127.0.0.1.evil.test",
        "https://user:pw@example.org",
        "https://example.org/#frag",
        "file:///tmp/x",
        "https://example.org/\nfoo",
    ] {
        assert!(discovery::url(s).is_err());
    }
    for s in ["http://[::1]/mcp", "http://127.0.0.1:8123/mcp", "https://example.org/mcp"] {
        assert!(discovery::url(s).is_ok());
    }
    let base = discovery::url("https://example.org/mcp").unwrap();
    assert!(discovery::delegated(&base, "http://127.0.0.1/").is_err());
    let a = Fake::new();
    let b = Fake::new();
    std::thread::scope(|scope| {
        let server = scope.spawn(|| {
            a.respond(
                "GET /mcp",
                401,
                &format!("WWW-Authenticate: Bearer resource_metadata=\"{}/metadata\"\r\n", b.origin),
                json!({}),
            );
            a.respond(
                "POST /token",
                307,
                &format!("Location: {}/elsewhere\r\n", b.origin),
                json!({"error_description":"private-fixture"}),
            );
        });
        let origin = discovery::url(&format!("{}/mcp", a.origin)).unwrap();
        assert!(discovery::discover(&http(), &origin).is_err());
        let e = exchange(&http(), &origin.join("/token").unwrap(), &[("code", "private-fixture")]).err().unwrap();
        assert!(!e.contains("private-fixture"));
        server.join().unwrap();
        assert_eq!(b.listener.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    });
}

#[test]
fn well_known_fallback_binds_resource_and_issuer_and_requires_s256() {
    for (wrong_resource, wrong_issuer, plain) in
        [(false, false, false), (true, false, false), (false, true, false), (false, false, true)]
    {
        let a = Fake::new();
        let resource = format!("{}/mcp", a.origin);
        let issuer = format!("{}/tenant", a.origin);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                a.respond("GET /mcp",405,"",json!({}));
                a.respond("GET /.well-known/oauth-protected-resource/mcp",404,"",json!({}));
                a.respond("GET /.well-known/oauth-protected-resource",200,"",json!({"resource": if wrong_resource {"https://wrong.example"} else {&resource}, "authorization_servers":[issuer]}));
                if wrong_resource { return; }
                a.respond("GET /.well-known/oauth-authorization-server/tenant",404,"",json!({}));
                a.respond("GET /.well-known/openid-configuration/tenant",404,"",json!({}));
                a.respond("GET /tenant/.well-known/openid-configuration",200,"",json!({"issuer":if wrong_issuer {"https://wrong.example"} else {&issuer},
                    "authorization_endpoint":format!("{}/authorize",a.origin),"token_endpoint":format!("{}/token",a.origin),"code_challenge_methods_supported":[if plain {"plain"} else {"S256"}]}));
            });
            let result = discovery::discover(&http(), &discovery::url(&resource).unwrap());
            assert_eq!(result.is_ok(), !(wrong_resource || wrong_issuer || plain));
        });
    }
}

fn grant() -> Grant {
    Grant {
        issuer: "https://issuer.example".into(),
        resource: "https://resource.example/mcp".into(),
        token_endpoint: "https://issuer.example/token".into(),
        client_id: "client".into(),
        configured_id: None,
        access_token: "fake-access".into(),
        refresh_token: Some("fake-refresh".into()),
        expires_at: Some(1000),
    }
}

#[test]
fn token_checks_and_private_atomic_store() {
    let mut g = grant();
    for (k, v) in [
        ("resource", json!("https://other.example/mcp")),
        ("aud", json!([g.resource, "other"])),
        ("iss", json!("other")),
        ("token_type", json!("Other")),
        ("access_token", json!("bad\r\nheader")),
        ("expires_in", json!(0)),
    ] {
        let mut body = json!({"access_token":"fake-new","token_type":"Bearer"});
        body[k] = v;
        let t: Tokens = serde_json::from_value(body).unwrap();
        assert_eq!(t.apply(&mut g, 100).unwrap_err(), BAD_GRANT);
        assert_eq!(g.access_token, "fake-access");
    }
    let h = Home::new();
    let store = h.open();
    store.save(&g).unwrap();
    let dir = h.0.join(".teamagents-auth/mcp/fixture");
    let file = dir.join("grant.json");
    assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    let alias = h.0.join("alias");
    fs::hard_link(&file, &alias).unwrap();
    assert!(store.load().is_err());
    fs::remove_file(&alias).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(store.load().is_err());
    fs::rename(&file, &alias).unwrap();
    symlink(&alias, &file).unwrap();
    assert!(store.load().is_err());
    assert!(storage::Locked::open(&h.0, "../invalid", true).is_err());
    symlink(&dir, dir.with_file_name("alias")).unwrap();
    assert!(storage::Locked::open(&h.0, "alias", false).is_err());
}

#[test]
fn rejection_does_not_invalidate_rotated_grant() {
    let h = Home::new();
    let store = h.open();
    let mut old = grant();
    old.expires_at = Some(1000);
    store.save(&old).unwrap();
    let binding = Binding::new(&old.resource, None).unwrap();
    let mut rotated = grant();
    rotated.access_token = "fake-rotated".into();
    rotated.refresh_token = Some("refresh-rotated".into());
    rotated.expires_at = Some(3600);
    store.save(&rotated).unwrap();
    expire_if_current(&store, &binding, "fake-access").unwrap();
    let saved = store.load().unwrap().unwrap();
    assert_eq!(saved.access_token, "fake-rotated");
    assert_eq!(saved.refresh_token.as_deref(), Some("refresh-rotated"));
    assert_eq!(saved.expires_at, Some(3600));
    expire_if_current(&store, &binding, "fake-rotated").unwrap();
    assert_eq!(store.load().unwrap().unwrap().expires_at, Some(0));
}

#[test]
fn invalid_grant_clears_and_transient_errors_preserve_rotating_credentials() {
    let a = Fake::new();
    let h = Home::new();
    let store = h.open();
    let mut g = grant();
    g.resource = format!("{}/mcp", a.origin);
    g.issuer = a.origin.clone();
    g.token_endpoint = format!("{}/token", a.origin);
    store.save(&g).unwrap();
    let binding = Binding::new(&g.resource, None).unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            a.respond("POST /token", 503, "", json!({"error_description":"private fixture"}));
            a.respond("POST /token", 400, "", json!({"error":"invalid_grant","error_description":"private fixture"}));
        });
        assert!(!token(&store, &binding, 2000).unwrap_err().contains("private fixture"));
        assert!(store.load().unwrap().is_some());
        assert_eq!(token(&store, &binding, 2000).unwrap_err(), SIGN_IN);
        assert!(store.load().unwrap().is_none());
    });
}
