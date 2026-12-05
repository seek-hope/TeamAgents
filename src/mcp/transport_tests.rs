use super::*;
use std::{
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::Command,
    thread,
    time::Duration,
};

// Each test owns the whole daemon-style cache, environment, workspace and credential home.
fn isolated(name: &str, f: impl FnOnce(&Path)) {
    if let Some(dir) = env::var_os("TEAMAGENTS_MCP_TEST_ROOT") {
        f(Path::new(&dir));
        return;
    }
    let root = env::temp_dir().join(format!("teamagents-mcp-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&root).unwrap();
    let output = Command::new(env::current_exe().unwrap())
        .args(["--exact", &format!("mcp::transport_tests::{name}"), "--nocapture"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &root)
        .env("TEAMAGENTS_MCP_TEST_ROOT", &root)
        .env("TEAMAGENTS_MCP_FILE", root.join("mcp.json"))
        .current_dir(&root)
        .output()
        .unwrap();
    fs::remove_dir_all(root).unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

const STDIO: &str = r#"
import json,sys,time,os
mode = sys.argv[1]
count = 0
last = 0
initialized = False
def send(msg): print(json.dumps({'jsonrpc':'2.0',**msg}),flush=True)
for line in sys.stdin:
    req=json.loads(line); m=req.get('method'); p=req.get('params',{}); i=req.get('id')
    if not m: continue
    with open('trace','a') as t: t.write(m+'\n')
    if m=='notifications/initialized': initialized=True; continue
    assert i>last
    last=i
    if m=='initialize':
        if mode=='init-timeout': time.sleep(10)
        result={'protocolVersion':'2024-11-05','capabilities':{} if mode=='no-tools' else {'tools':{},'resources':{}}}
    else:
        assert initialized
        if m=='tools/list':
            def tool(name): return {'name':name,'inputSchema':{'type':'object','properties':{'msg':{'type':'string'}}}}
            if mode=='huge': print('x'*(2100000),flush=True); continue
            if mode=='cycle': result={'tools':[], 'nextCursor':'same'}
            elif mode=='oversized': result={'tools':[tool('a')]*4100}
            elif mode=='wide': result={'tools':[tool(str(k)) for k in range(130)]}
            elif mode=='page-limit': result={'tools':[], 'nextCursor':str(i)}
            elif mode=='bad-schema': result={'tools':[{'name':'a','inputSchema':3}]}
            elif 'cursor' in p: assert p['cursor']=='T';result={'tools':[tool('blocked'),{'name':'legacy'}]}
            else: result={'tools':[tool('allowed')],'nextCursor':'T'}
        elif m=='tools/call':
            count+=1
            if mode=='disconnect': sys.exit()
            if mode=='timeout': time.sleep(10)
            if mode=='rpc-error': send({'id':i,'error':{'code':-32602,'message':'wrong argument'}});continue
            if mode=='is-error': result={'isError':True, 'content':[{'type':'text','text':'tool failed'}]}
            else: result={'content':[{'type':'text','text':os.path.basename(os.getcwd())}], 'structuredContent':{'count':count}}
        elif m=='resources/list':
            result={'resources':[{'name':str(i),'uri':'memo:'+str(i)}]}
            if not p: result['nextCursor']='R'
            else: assert p['cursor']=='R'
        elif m=='resources/templates/list':
            result={'resourceTemplates':[{'name':str(i),'uriTemplate':'memo:{key}'}]}
            if not p: result['nextCursor']='K'
            else: assert p['cursor']=='K'
        elif m=='resources/read':
            result={'contents':[{'uri':p['uri'],'text':'memo contents','mimeType':'text/plain'}]}
        else: assert False,m
    send({'method':'notifications/tools/list_changed'})
    send({'id':i+1000,'result':{}})
    send({'id':i,'result':result})
"#;
fn stdio(mode: &str) -> McpServerSpec {
    serde_json::from_value(json!({"transport":"stdio","command":"python3","args":["-I","-u","-c",STDIO,mode],"disabled_tools":["blocked"],"startup_timeout_sec":2,"tool_timeout_sec":1})).unwrap()
}
fn config(spec: &McpServerSpec) {
    let mut cfg = McpConfig::default();
    cfg.servers.insert("mock".into(), spec.clone());
    fs::write(config_path().unwrap(), serde_json::to_vec(&cfg).unwrap()).unwrap();
}
fn calls(root: &Path, method: &str) -> usize {
    fs::read_to_string(root.join("trace")).unwrap_or_default().lines().filter(|s| *s == method).count()
}

#[test]
fn stdio_discovery_call_and_resources_share_session() {
    isolated("stdio_discovery_call_and_resources_share_session", |root| {
        let workspace = root.join("workspace");
        fs::create_dir(&workspace).unwrap();
        set_workspace(&workspace).unwrap();
        let spec = stdio("stateful");
        config(&spec);
        let tools = list_tools(Some("mock")).unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].input_schema["properties"]["msg"]["type"], "string");
        assert_eq!(list_model_tools().unwrap().len(), 1);
        let before = calls(&workspace, "tools/call");
        assert!(call_tool_text("mock", "blocked", None).unwrap_err().contains("disabled"));
        assert!(call_tool_text_bound("mock", "allowed", None, "different").unwrap_err().contains("changed"));
        assert_eq!(before, calls(&workspace, "tools/call"));
        let digest = crate::mcp_binding::digest("mock", &spec).unwrap();
        assert_eq!(
            call_tool_text_bound("mock", "allowed", None, &digest).unwrap(),
            "workspace\n{\"structuredContent\":{\"count\":1}}"
        );
        assert!(call_tool_text("mock", "legacy", None).unwrap().contains("\"count\":2"));
        for (templates, key) in [(false, "resources"), (true, "resourceTemplates")] {
            let res: Value = serde_json::from_str(&resources_text("mock", templates).unwrap()).unwrap();
            assert_eq!(res[key].as_array().unwrap().len(), 2);
        }
        let read = read_resource_text("mock", "memo:hi").unwrap();
        assert!(read.contains("memo contents"));
        assert!(read.contains("text/plain"));
        assert_eq!(calls(&workspace, "initialize"), 1);
        close_sessions();
    });
}

#[test]
fn stdio_failures_do_not_replay_dispatched_calls() {
    isolated("stdio_failures_do_not_replay_dispatched_calls", |root| {
        for (mode, unknown) in [("disconnect", true), ("timeout", true), ("rpc-error", false), ("is-error", false)] {
            config(&stdio(mode));
            let before = calls(root, "tools/call");
            let e = call_tool_text("mock", "x", None).unwrap_err();
            assert_eq!(call_outcome_unknown(&e), unknown, "{mode}: {e}");
            assert_eq!(calls(root, "tools/call"), before + 1);
        }
        let before = calls(root, "tools/call");
        for mode in ["init-timeout", "no-tools"] {
            config(&stdio(mode));
            let e = call_tool_text("mock", "x", None).unwrap_err();
            assert!(!call_outcome_unknown(&e), "{e}");
        }
        assert_eq!(calls(root, "tools/call"), before);
        close_sessions();
    });
}

#[test]
fn stdio_pagination_and_frame_limits_fail_closed() {
    isolated("stdio_pagination_and_frame_limits_fail_closed", |_| {
        for (mode, error) in [
            ("cycle", "cursor"),
            ("page-limit", "32 pages"),
            ("huge", "2 MiB"),
            ("oversized", "4096"),
            ("bad-schema", "inputSchema"),
        ] {
            config(&stdio(mode));
            let e = list_tools(Some("mock")).unwrap_err();
            assert!(e.contains(error), "{mode}: {e}");
        }
        let mut wide = stdio("wide");
        config(&wide);
        assert_eq!(list_model_tools().unwrap().len(), 128);
        if let McpServerSpec::Stdio { settings, .. } = &mut wide {
            settings.required = true;
        }
        config(&wide);
        assert!(list_model_tools().unwrap_err().contains("model catalog limit"));
        close_sessions();
    });
}

fn http_request(listener: &TcpListener) -> (TcpStream, String, String, Value) {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5))
            }
            Err(e) => panic!("MCP mock did not receive request: {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut reader = BufReader::new(&stream);
    let mut request = String::new();
    reader.read_line(&mut request).unwrap();
    let mut headers = String::new();
    let mut len = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("Content-Length") {
                len = v.trim().parse().unwrap();
            }
        }
        headers.push_str(&line);
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body).unwrap();
    let body = if body.is_empty() { Value::Null } else { serde_json::from_slice(&body).unwrap() };
    (stream, request, headers.to_lowercase(), body)
}
fn http_result(mut stream: TcpStream, status: &str, kind: &str, body: &str) {
    write!(stream,"HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nMcp-Session-Id: ABC\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
}
#[test]
fn streamable_http_sse_reuses_and_closes_session() {
    isolated("streamable_http_sse_reuses_and_closes_session", |_| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/rpc", listener.local_addr().unwrap());
        let spec = serde_json::from_value(json!({"transport":"http","url":url,"tool_timeout_sec":2})).unwrap();
        config(&spec);
        let h = thread::spawn(move || {
            for (index, method) in
                ["initialize", "notifications/initialized", "tools/list", "tools/call", "tools/call", "DELETE"]
                    .iter()
                    .enumerate()
            {
                let (stream, request, headers, msg) = http_request(&listener);
                if index > 0 {
                    assert!(headers.contains("mcp-session-id: abc\r\n"));
                    assert!(headers.contains("mcp-protocol-version: 2025-06-18\r\n"));
                }
                if *method == "DELETE" {
                    assert!(request.starts_with("DELETE /rpc "));
                    http_result(stream, "204 No Content", "text/plain", "");
                    continue;
                }
                assert_eq!(msg["method"], *method);
                let id = &msg["id"];
                match index {
                0=>http_result(stream,"200 OK","application/json",&json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}}}}).to_string()),
                1=>http_result(stream,"202 Accepted","text/plain",""),
                2=>{
                    let v=json!({"jsonrpc":"2.0","id":id,"result":{"tools":[{"name":"x","inputSchema":{"type":"object"}}]}});
                    let body=format!(": comment\r\n\r\ndata: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}}\n\ndata: {{\"jsonrpc\":\"2.0\",\"id\":999,\"result\":{{}}}}\n\nevent: message\ndata: {}\n\n",v.to_string().replace(",\"result\"",",\ndata: \"result\""));
                    http_result(stream,"200 OK","text/event-stream; charset=utf-8",&body);
                }
                3=>http_result(stream,"200 OK","application/json",&json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":"correct id"}]}}).to_string()),
                _=>http_result(stream,"200 OK","application/json","{\"jsonrpc\":\"2.0\",\"id\":999,\"result\":{}}"),
            }
            }
        });
        assert_eq!(list_tools(Some("mock")).unwrap()[0].name, "x");
        assert_eq!(call_tool_text("mock", "x", None).unwrap(), "correct id");
        assert!(call_outcome_unknown(&call_tool_text("mock", "x", None).unwrap_err()));
        close_sessions();
        h.join().unwrap();
    });
}

#[test]
fn expired_http_session_opens_only_on_next_operation() {
    isolated("expired_http_session_opens_only_on_next_operation", |_| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/rpc", listener.local_addr().unwrap());
        config(&serde_json::from_value(json!({"transport":"http", "url":url})).unwrap());
        let h = thread::spawn(move || {
            for version in ["2025-03-26", "2025-11-25"] {
                for method in ["initialize", "notifications/initialized", "tools/call"] {
                    let (stream, _, _, msg) = http_request(&listener);
                    assert_eq!(msg["method"], method);
                    let id = &msg["id"];
                    match method {
                        "initialize" => http_result(stream, "200 OK", "application/json", &json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":version,"capabilities":{"tools":{}}}}).to_string()),
                        "notifications/initialized" => http_result(stream,"202 Accepted","text/plain",""),
                        _ if version=="2025-03-26" => http_result(stream,"404 Not Found","text/plain",""),
                        _ => http_result(stream,"200 OK","application/json", &json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":"new session"}]}}).to_string()),
                    }
                }
            }
            let (stream, req, _, _) = http_request(&listener);
            assert!(req.starts_with("DELETE "));
            http_result(stream, "204 No Content", "text/plain", "");
        });
        let first = call_tool_text("mock", "x", None).unwrap_err();
        assert!(first.contains("session expired"));
        assert!(!call_outcome_unknown(&first));
        assert_eq!(call_tool_text("mock", "x", None).unwrap(), "new session");
        close_sessions();
        h.join().unwrap();
    });
}
