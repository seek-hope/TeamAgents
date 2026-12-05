//! A model job advertises and decodes against the same immutable MCP snapshot.
use super::{ModelError, ToolSpec, TurnKind};
use crate::mcp::{self, McpToolInfo};
use ring::digest::{Context, SHA256};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt::Write;

const MAX_TOOLS: usize = 64;
const MAX_SCHEMA_BYTES: usize = 16 * 1024;
const MAX_CATALOG_BYTES: usize = 128 * 1024;
const MAX_DESCRIPTION_BYTES: usize = 1024;

fn wire_name(server: &str, tool: &str) -> String {
    let plain = format!("mcp__{server}__{tool}");
    let simple = |s: &str| {
        !s.starts_with('_')
            && !s.ends_with('_')
            && !s.contains("__")
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    };
    if plain.len() <= 64 && simple(server) && simple(tool) {
        return plain;
    }
    // Keep a readable stem, with a separate namespace for names that need escaping/truncation.
    let mut hash = Context::new(&SHA256);
    hash.update(server.as_bytes());
    hash.update(&[0]);
    hash.update(tool.as_bytes());
    let mut name: String =
        plain.chars().take(37).map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    name.push_str("___");
    for byte in &hash.finish().as_ref()[..12] {
        write!(name, "{byte:02x}").unwrap();
    }
    name
}

#[derive(Default)]
pub(crate) struct NativeCatalog {
    tools: BTreeMap<String, McpToolInfo>,
    bytes: usize,
}

impl NativeCatalog {
    /// Called only on the daemon's model worker. Encoding, retries and history replay perform no discovery.
    pub(super) fn discover(kind: TurnKind) -> Result<Self, ModelError> {
        let mut catalog = Self::default();
        if !matches!(kind, TurnKind::Root | TurnKind::Node) {
            return Ok(catalog);
        }
        catalog.add(mcp::list_model_tools().map_err(ModelError::Fatal)?);
        Ok(catalog)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    fn add(&mut self, tools: Vec<McpToolInfo>) {
        for mut info in tools {
            if self.tools.len() >= MAX_TOOLS {
                break;
            }
            if info.name.trim().is_empty()
                || info.name.len() > 512
                || info.name.chars().any(char::is_control)
                || info.input_schema.get("type").and_then(Value::as_str) != Some("object")
            {
                continue;
            }
            let schema_bytes = info.input_schema.to_string().len();
            if schema_bytes > MAX_SCHEMA_BYTES {
                continue;
            }
            info.description.truncate(info.description.floor_char_boundary(MAX_DESCRIPTION_BYTES));
            let name = wire_name(&info.server, &info.name);
            // Count the serialized description, which may grow due to JSON escaping, plus provider envelope overhead.
            let bytes = schema_bytes + name.len() + json!(&info.description).to_string().len() + 128;
            if self.bytes + bytes > MAX_CATALOG_BYTES || self.tools.contains_key(&name) {
                continue;
            }
            self.bytes += bytes;
            self.tools.insert(name, info);
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct TurnTools<'a> {
    pub(super) kind: TurnKind,
    pub(super) compaction: bool,
    pub(super) include_mcp: bool,
    pub(super) include_skills: bool,
    catalog: Option<&'a NativeCatalog>,
}

impl From<TurnKind> for TurnTools<'_> {
    fn from(kind: TurnKind) -> Self {
        Self { kind, compaction: false, include_mcp: true, include_skills: true, catalog: None }
    }
}

impl<'a> TurnTools<'a> {
    #[cfg(test)]
    pub(super) fn new(kind: TurnKind, catalog: &'a NativeCatalog) -> Self {
        Self::new_filtered(kind, catalog, true, true)
    }

    pub(super) fn new_filtered(
        kind: TurnKind,
        catalog: &'a NativeCatalog,
        include_mcp: bool,
        include_skills: bool,
    ) -> Self {
        let active = matches!(kind, TurnKind::Root | TurnKind::Node);
        Self {
            kind,
            compaction: false,
            include_mcp: active && include_mcp,
            include_skills: active && include_skills,
            catalog: active.then_some(catalog),
        }
    }

    pub(super) fn compaction() -> Self {
        Self { kind: TurnKind::Reporter, compaction: true, include_mcp: false, include_skills: false, catalog: None }
    }

    pub(super) fn specs(self) -> impl Iterator<Item = ToolSpec<'a>> {
        self.catalog.into_iter().flat_map(|c| &c.tools).map(|(name, t)| ToolSpec {
            name,
            description: &t.description,
            parameters: t.input_schema.clone(),
        })
    }

    pub(super) fn native(self, name: &str) -> Option<&'a McpToolInfo> {
        self.catalog?.tools.get(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        anthropic, body_with_cache, decode_action, decode_output, decode_tool_call_str, responses, tool_specs,
        WireOptions, WireProtocol,
    };

    fn tool(server: &str, name: &str) -> McpToolInfo {
        McpToolInfo {
            server: server.into(),
            name: name.into(),
            description: "Look up a record".into(),
            input_schema: json!({"type":"object","properties":{"id":{"type":"integer"},"op":{"type":"string"}},"required":["id"]}),
        }
    }

    fn request(wire: WireProtocol, turn: TurnTools<'_>, history: &[Value]) -> Value {
        let bytes =
            body_with_cache("model", None, "worker", "task", None, history, turn, WireOptions::for_wire(wire)).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn names_are_stable_wire_safe_and_distinguish_ambiguous_components() {
        let pairs = [
            ("a", "b__c"),
            ("a__b", "c"),
            ("a", "b.c"),
            ("a", "b/c"),
            ("a", "b_c"),
            ("x", "é"),
            ("x_", "y"),
            ("x", "_y"),
        ];
        let mut catalog = NativeCatalog::default();
        catalog.add(pairs.iter().map(|(s, t)| tool(s, t)).collect());
        assert_eq!(catalog.tools.len(), pairs.len());
        let mut reversed = NativeCatalog::default();
        reversed.add(pairs.iter().rev().map(|(s, t)| tool(s, t)).collect());
        assert_eq!(reversed.tools, catalog.tools);
        for (s, t) in pairs {
            let key = wire_name(s, t);
            assert_eq!(catalog.tools[&key].name, t);
            assert!(key.len() <= 64 && key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')));
        }
        assert_eq!(wire_name("plain", "read_file"), "mcp__plain__read_file");
        let long = "x".repeat(200);
        assert_ne!(wire_name("x", &long), wire_name("x", &(long + "y")));
    }

    #[test]
    fn native_catalog_is_bounded_and_scoped_and_wrappers_survive() {
        let mut catalog = NativeCatalog::default();
        let mut invalid = tool("a", "invalid");
        invalid.input_schema = Value::Null;
        let mut big = tool("a", "big");
        big.input_schema["description"] = json!("x".repeat(MAX_SCHEMA_BYTES));
        let mut small = tool("a", "ok");
        small.description = "界".repeat(MAX_DESCRIPTION_BYTES);
        catalog.add(vec![invalid, big, small]);
        assert_eq!(catalog.tools.len(), 1);
        assert!(catalog.tools["mcp__a__ok"].description.len() <= MAX_DESCRIPTION_BYTES);
        let turn = TurnTools::new(TurnKind::Node, &catalog);
        assert!(decode_tool_call_str("mcp__a__missing", "{}", turn).is_err());
        assert!(decode_tool_call_str("mcp__a__ok", "[]", turn).is_err());
        for kind in [TurnKind::Reporter, TurnKind::Legacy] {
            let turn = TurnTools::new(kind, &catalog);
            assert!(turn.specs().next().is_none());
            assert!(decode_tool_call_str("mcp__a__ok", "{}", turn).is_err());
        }
        let empty: TurnTools = TurnKind::Node.into();
        assert!(decode_tool_call_str("mcp__a__ok", "{}", empty).is_err());
        let args = r#"{"server":"a","tool":"legacy"}"#;
        let wrapper = decode_tool_call_str("mcp_call", args, empty).unwrap();
        assert_eq!(wrapper, json!({"op":"mcp_call","server":"a","tool":"legacy"}));
        catalog.add((0..100).map(|i| tool("a", &format!("tool{i}"))).collect());
        assert_eq!(catalog.tools.len(), MAX_TOOLS);
        let mut catalog = NativeCatalog::default();
        catalog.add(
            (0..100)
                .map(|i| {
                    let mut t = tool("a", &format!("big{i}"));
                    t.input_schema["description"] = json!("x".repeat(MAX_SCHEMA_BYTES / 2));
                    t
                })
                .collect(),
        );
        assert!(catalog.bytes <= MAX_CATALOG_BYTES && catalog.tools.len() < MAX_TOOLS);
    }

    #[test]
    fn native_schema_call_and_replay_on_every_wire() {
        let schema = tool("docs", "find");
        let mut catalog = NativeCatalog::default();
        catalog.add(vec![schema.clone()]);
        let turn = TurnTools::new(TurnKind::Root, &catalog);
        let name = "mcp__docs__find";
        let raw_args = r#"{ "op": "shell", "id": 17, "server_revision": "data" }"#;
        let args: Value = serde_json::from_str(raw_args).unwrap();
        let expected = json!({"op":"mcp_call","server":"docs","tool":"find","arguments":args});
        let chat = json!({"choices":[{"finish_reason":"tool_calls","message":{"tool_calls":[{"type":"function","id":"c1","function":{"name":name,"arguments":raw_args}}]}}]});
        let resp = json!({"id":"r1","status":"completed","output":[{"type":"function_call","id":"fc_1","call_id":"c1","name":name,"arguments":raw_args}]});
        let anthropic = json!({"type":"message","role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","id":"c1","name":name,"input":args}]});
        for wire in
            [WireProtocol::ChatCompletions, WireProtocol::Responses, WireProtocol::ChatGpt, WireProtocol::Anthropic]
        {
            let req = request(wire, turn, &[]);
            let entries = req["tools"].as_array().unwrap();
            let decl = entries.iter().map(|t| t.get("function").unwrap_or(t)).find(|t| t["name"] == name).unwrap();
            assert_eq!(decl["description"], schema.description);
            if wire == WireProtocol::Anthropic {
                assert_eq!(decl["input_schema"], schema.input_schema);
            } else {
                assert_eq!(decl["parameters"], schema.input_schema);
            }
            if matches!(wire, WireProtocol::Responses | WireProtocol::ChatGpt) {
                assert_eq!(decl["strict"], false);
            }
            let out = match wire {
                WireProtocol::ChatCompletions => decode_output(chat.to_string().as_bytes(), turn).unwrap(),
                WireProtocol::Responses => responses::decode_json_response(resp.to_string().as_bytes(), turn).unwrap(),
                WireProtocol::ChatGpt => {
                    let event = json!({"type":"response.completed","response":resp});
                    responses::decode_sse(&format!("data: {event}\n\n"), turn, "text", "invalid").ok().unwrap()
                }
                WireProtocol::Anthropic => {
                    anthropic::decode_json_response_for(anthropic.to_string().as_bytes(), turn, "KEY").unwrap()
                }
            };
            assert_eq!(out.primary_action(), &expected);
            assert_eq!(out.meta.as_ref().unwrap()["native_name"], name);
            let history = [
                json!({"role":"user","content":"look it up"}),
                json!({"role":"assistant","content":expected.to_string(),"meta":out.meta}),
                json!({"role":"user","content":r#"{"ok":true,"result":17}"#}),
            ];
            let replay = request(wire, TurnKind::Node.into(), &history);
            match wire {
                WireProtocol::ChatCompletions => {
                    let call = &replay["messages"][2]["tool_calls"][0];
                    assert_eq!(call["function"]["name"], name);
                    assert_eq!(call["function"]["arguments"], raw_args);
                    assert_eq!(replay["messages"][3]["tool_call_id"], "c1");
                }
                WireProtocol::Responses | WireProtocol::ChatGpt => {
                    let call = &replay["input"][1];
                    assert_eq!(call["name"], name);
                    assert_eq!(call["arguments"], raw_args);
                    assert_eq!(replay["input"][2]["call_id"], "c1");
                }
                WireProtocol::Anthropic => {
                    let call = &replay["messages"][1]["content"][0];
                    assert_eq!(call["name"], name);
                    assert_eq!(call["input"], args);
                    assert_eq!(replay["messages"][2]["content"][0]["tool_use_id"], "c1");
                }
            }
        }
    }

    #[test]
    fn mixed_native_and_wrapper_batch_keeps_each_calls_wire_identity() {
        let mut catalog = NativeCatalog::default();
        catalog.add(vec![tool("docs", "find")]);
        let native = "mcp__docs__find";
        let wrapper_args = r#"{"server":"docs","tool":"find","arguments":{"id":9}}"#;
        let chat = json!({"choices":[{"message":{"tool_calls":[
            {"type":"function","id":"native","function":{"name":native,"arguments":"{\"id\":1}"}},
            {"type":"function","id":"wrapper","function":{"name":"mcp_call","arguments":wrapper_args}}
        ]}}]});
        let out = decode_output(chat.to_string().as_bytes(), TurnTools::new(TurnKind::Node, &catalog)).unwrap();
        assert_eq!(out.actions.len(), 2);
        let calls: Vec<_> = out.actions.iter().map(|a| &a.action).collect();
        assert!(calls.iter().all(|a| a["op"] == "mcp_call"));
        let history = [
            json!({"role":"assistant","content":json!({"batch":calls}).to_string(),"meta":out.meta}),
            json!({"role":"user","content":json!({"batch_results":[{"ok":true},{"ok":false}]}).to_string()}),
        ];
        let replay = request(WireProtocol::Responses, TurnKind::Node.into(), &history);
        assert_eq!(replay["input"][0]["name"], native);
        assert_eq!(replay["input"][0]["arguments"], r#"{"id":1}"#);
        assert_eq!(replay["input"][1]["name"], "mcp_call");
        assert_eq!(replay["input"][1]["arguments"], wrapper_args);
        assert_eq!(replay["input"][2]["call_id"], "native");
        assert_eq!(replay["input"][3]["call_id"], "wrapper");
    }

    #[test]
    fn resource_and_skill_actions_have_specific_schemas_and_exact_fields() {
        let ops = [
            json!({"op":"mcp_resources","server":"s","templates":true}),
            json!({"op":"mcp_read_resource","server":"s","uri":"mock://test"}),
            json!({"op":"read_skill","name":"demo","path":"references/doc"}),
            json!({"op":"run_skill_script","name":"demo","path":"scripts/check","args":["--dry-run"]}),
        ];
        let specs = tool_specs(TurnKind::Node.into());
        for action in ops {
            let name = action["op"].as_str().unwrap();
            let spec = specs.iter().find(|s| s.name == name).unwrap();
            let mut args = action.clone();
            args.as_object_mut().unwrap().remove("op");
            for field in args.as_object().unwrap().keys() {
                assert!(spec.parameters["properties"].get(field).is_some());
            }
            assert_eq!(decode_tool_call_str(name, &args.to_string(), TurnKind::Node.into()).unwrap(), action);
            assert!(decode_action(&action.to_string(), TurnKind::Reporter).is_err());
            assert!(decode_action(&action.to_string(), TurnKind::Legacy).is_err());
            args["server_revision"] = json!("untrusted");
            assert!(decode_tool_call_str(name, &args.to_string(), TurnKind::Root.into()).is_err());
        }
        for text in [
            r#"{"op":"mcp_resources","server":"s"}"#,
            r#"{"op":"read_skill","name":"d"}"#,
            r#"{"op":"run_skill_script","name":"d","path":"scripts/check"}"#,
        ] {
            assert!(decode_action(text, TurnKind::Node).is_ok());
        }
        for text in [
            r#"{"op":"mcp_resources","server":"s","templates":null}"#,
            r#"{"op":"mcp_read_resource","server":"s","uri":""}"#,
            r#"{"op":"run_skill_script","name":"s","path":"p","args":"cmd"}"#,
        ] {
            assert!(decode_action(text, TurnKind::Node).is_err());
        }
    }
}
