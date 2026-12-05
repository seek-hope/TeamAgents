//! Exercise the provider wire format, durable approvals and the stdio peer through the real daemon.
use super::*;

const NATIVE: &str = "mcp__counter__advance";
const SCHEMA: &str = r#"{
    "type":"object", "required":["amount"], "additionalProperties":false,
    "properties":{"amount":{"type":"integer","minimum":1},"loseReply":{"type":"boolean"}}
}"#;

// Each subprocess owns its counter. Its append-only call log survives subprocess and daemon exit.
const PEER: &str = r#"
import json, sys

log, schema = sys.argv[1:]
total = 0
initialized = False
for line in sys.stdin:
    req = json.loads(line)
    method = req['method']
    if method == 'initialize':
        result = {'protocolVersion': req['params']['protocolVersion'], 'capabilities': {'tools': {}},
                  'serverInfo': {'name': 'counter', 'version': '1'}}
    elif method == 'notifications/initialized':
        initialized = True
        continue
    elif method == 'tools/list':
        assert initialized
        result = {'tools': [{'name': 'advance', 'description': 'Advance the process-local counter.',
                             'inputSchema': json.loads(schema)}]}
    elif method == 'tools/call':
        with open(log, 'a') as out:
            print(json.dumps(req['params']), file=out)
        assert initialized and req['params']['name'] == 'advance'
        args = req['params']['arguments']
        total += args['amount']
        if args.get('loseReply'):
            sys.exit(0)
        result = {'content': [{'type': 'text', 'text': f'total={total}'}]}
    else:
        raise ValueError(method)
    print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': result}), flush=True)
"#;

fn configure(lab: &Lab, target: &str) -> PathBuf {
    let script = lab.tmp.0.join("counter.py");
    fs::write(&script, PEER).unwrap();
    let log = lab.tmp.0.join(target);
    fs::File::create_new(&log).unwrap();
    lab.json(&[
        "mcp",
        "add",
        "counter",
        "--command",
        "/usr/bin/python3",
        "--arg",
        "-I",
        "--arg",
        script.to_str().unwrap(),
        "--arg",
        log.to_str().unwrap(),
        "--arg",
        SCHEMA,
    ]);
    log
}

fn calls(log: &std::path::Path) -> Vec<Value> {
    fs::read_to_string(log).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

fn request(lab: &Lab) -> (Value, TcpStream) {
    let (_, body, socket) = Call::read_http(accept_raw(&lab.socket), "/v1/chat/completions");
    (body, socket)
}

fn reply(mut socket: TcpStream, id: &str, name: &str, args: &Value) {
    let response = json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","tool_calls":[{
        "id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}
    }]}}]})
    .to_string();
    write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
}

fn result_for(body: &Value, id: &str, args: &Value) -> Value {
    let pair = body["messages"]
        .as_array()
        .unwrap()
        .windows(2)
        .find(|pair| {
            pair[0]["role"] == "assistant"
                && pair[0]["tool_calls"][0]["id"] == id
                && pair[1]["role"] == "tool"
                && pair[1]["tool_call_id"] == id
        })
        .unwrap_or_else(|| panic!("missing native call/result for {id}: {}", body["messages"]));
    let function = &pair[0]["tool_calls"][0]["function"];
    assert_eq!(function["name"], NATIVE);
    assert_eq!(serde_json::from_str::<Value>(field(function, "arguments")).unwrap(), *args);
    serde_json::from_str(field(&pair[1], "content")).unwrap()
}

fn expect_total(body: &Value, id: &str, args: &Value, total: i32) {
    let result = result_for(body, id, args);
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["result"], format!("total={total}"));
}

#[test]
fn native_schema_and_stdio_state_across_turns_and_restart() {
    let mut lab = Lab::new();
    let log = configure(&lab, "calls.jsonl");
    let exec = lab.client(&["exec", "Advance the counter twice"]);
    let (first, socket) = request(&lab);
    let tool = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["function"]["name"] == NATIVE)
        .unwrap_or_else(|| panic!("missing {NATIVE} in {}", first["tools"]));
    assert_eq!(tool["type"], "function");
    assert_eq!(tool["function"]["description"], "Advance the process-local counter.");
    assert_eq!(tool["function"]["parameters"], serde_json::from_str::<Value>(SCHEMA).unwrap());

    let two = json!({"amount":2});
    let five = json!({"amount":5});
    reply(socket, "first", NATIVE, &two);
    let (second, socket) = request(&lab);
    expect_total(&second, "first", &two, 2);
    reply(socket, "second", NATIVE, &five);
    let (third, socket) = request(&lab);
    expect_total(&third, "second", &five, 7);
    reply(socket, "finish-first-round", "finish", &json!({"text":"advanced"}));
    let done = exec.json();
    assert_eq!(done["status"], "done");

    lab.restart();
    let next = lab.client(&["continue", field(&done, "id"), "Advance the fresh counter"]);
    let (_, socket) = request(&lab);
    reply(socket, "after-restart", NATIVE, &two);
    let (resumed, socket) = request(&lab);
    expect_total(&resumed, "after-restart", &two, 2);
    reply(socket, "finish-next-round", "finish", &json!({"text":"advanced again"}));
    assert_eq!(next.json()["status"], "done");
    assert_eq!(
        calls(&log),
        [
            json!({"name":"advance","arguments":two}),
            json!({"name":"advance","arguments":five}),
            json!({"name":"advance","arguments":two}),
        ]
    );
}

#[test]
fn stale_approval_after_restart_never_reaches_the_replacement_server() {
    let mut lab = Lab::new();
    let original = configure(&lab, "original.jsonl");
    let submitted = lab.json(&["exec", "--detach", "--review", "Advance the reviewed counter"]);
    let id = field(&submitted, "id");
    let args = json!({"amount":3});
    let (_, socket) = request(&lab);
    reply(socket, "before-replacement", NATIVE, &args);
    let pending = lab.wait(id, "approval");
    let approval = field(&pending, "approval_id");
    assert_eq!(pending["action"]["op"], "mcp_call");
    assert_eq!(pending["action"]["server"], "counter");
    assert_eq!(pending["action"]["tool"], "advance");
    assert_eq!(pending["action"]["arguments"], args);
    assert!(calls(&original).is_empty());

    let replacement = configure(&lab, "replacement.jsonl");
    lab.restart();
    let reopened = lab.wait(id, "approval");
    assert_eq!(reopened["approval_id"], approval);
    assert_eq!(reopened["action"], pending["action"]);
    lab.json(&["approve", approval]);
    let (refused, socket) = request(&lab);
    let result = result_for(&refused, "before-replacement", &args);
    assert_eq!(result["ok"], false, "{result}");
    assert!(field(&result, "result").contains("configuration changed"), "{result}");
    assert!(calls(&original).is_empty());
    assert!(calls(&replacement).is_empty());

    // The same call can reach the replacement only after a new proposal and a fresh decision.
    reply(socket, "after-replacement", NATIVE, &args);
    let fresh = lab.wait(id, "approval");
    assert_ne!(fresh["approval_id"], approval);
    assert!(calls(&replacement).is_empty());
    lab.json(&["approve", field(&fresh, "approval_id")]);
    let (accepted, socket) = request(&lab);
    expect_total(&accepted, "after-replacement", &args, 3);
    reply(socket, "finished", "finish", &json!({"text":"reviewed"}));
    lab.wait(id, "done");
    assert!(calls(&original).is_empty());
    assert_eq!(calls(&replacement), [json!({"name":"advance","arguments":args})]);
}

#[test]
fn lost_reply_settles_unknown_and_does_not_replay_on_reopen() {
    let mut lab = Lab::new();
    let log = configure(&lab, "lost.jsonl");
    let submitted = lab.json(&["exec", "--detach", "Advance once"]);
    let id = field(&submitted, "id");
    let args = json!({"amount":1,"loseReply":true});
    let (_, socket) = request(&lab);
    reply(socket, "lost-call", NATIVE, &args);
    let expected = [json!({"name":"advance","arguments":args})];
    let unknown = lab.wait(id, "unknown");
    assert_eq!(unknown["tool_state"], "unknown");
    assert!(unknown["continuation_node"].is_null());
    assert_eq!(calls(&log), expected);

    lab.restart();
    let reopened = lab.status(id);
    assert_eq!(reopened["status"], "unknown");
    assert_eq!(reopened["tool_state"], "unknown");
    assert!(reopened["continuation_node"].is_null());
    assert!(!lab.client(&["continue", "--detach", id, "Try again"]).output().status.success());
    assert_eq!(calls(&log), expected);
}
