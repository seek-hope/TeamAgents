use crate::{
    model::{ModelOutput, ModelSettings, UsageStats},
    protocol::TurnKind,
    Result,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use rusqlite::{params, Connection, OptionalExtension, Row, Transaction, TransactionBehavior};
use serde_json::{json, Value};
use std::{collections::HashSet, path::Path, time::Duration};
use uuid::Uuid;

mod board_mentions;
mod board_review;
mod extensions;
mod tree;

fn collapse_ascii_ws(s: &str) -> String {
    s.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalized_action_key(action: &Value) -> Option<(String, Value)> {
    let op = action.get("op")?.as_str()?.to_owned();
    let key = match op.as_str() {
        "shell" => {
            let cmd = action.get("command").and_then(Value::as_str).unwrap_or("");
            json!({"op": "shell", "command": collapse_ascii_ws(cmd)})
        }
        "read_file" => json!({
            "op": "read_file",
            "path": &action["path"],
            "offset": &action["offset"],
            "limit": &action["limit"],
        }),
        _ => action.clone(),
    };
    Some((op, key))
}

fn is_readonly_shell_probe(cmd: &str) -> bool {
    let first = cmd.trim_start().split(|c: char| c.is_ascii_whitespace() || c == ';').next().unwrap_or("");
    matches!(
        first,
        "pwd"
            | "ls"
            | "sha256sum"
            | "md5sum"
            | "grep"
            | "rg"
            | "cat"
            | "wc"
            | "head"
            | "tail"
            | "sed"
            | "stat"
            | "find"
            | "file"
            | "which"
            | "command"
    )
}

const MASK_OBSERVATION_BYTES: usize = 2048;

fn single_line_preview(text: &str, max_bytes: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.len() <= max_bytes {
        flat
    } else {
        format!("{}...", &flat[..flat.floor_char_boundary(max_bytes)])
    }
}

fn tail_preview(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.trim().to_owned();
    }
    let start = text.ceil_char_boundary(text.len().saturating_sub(max_bytes));
    format!("...{}", text[start..].trim())
}

fn action_target_hint(action: Option<&Value>) -> String {
    let Some(a) = action else {
        return String::new();
    };
    let raw = a
        .get("path")
        .and_then(Value::as_str)
        .or_else(|| a.get("command").and_then(Value::as_str))
        .or_else(|| a.get("pattern").and_then(Value::as_str))
        .or_else(|| a.get("key").and_then(Value::as_str))
        .or_else(|| a.get("tool").and_then(Value::as_str));
    match raw {
        Some(s) if !s.trim().is_empty() => format!(" ({})", single_line_preview(s, 80)),
        _ => String::new(),
    }
}

fn mask_single_tool_result(obj: &mut serde_json::Map<String, Value>, assistant_action: Option<&Value>) -> bool {
    let Some(res) = obj.get("result").and_then(Value::as_str) else {
        return false;
    };
    if res.len() <= MASK_OBSERVATION_BYTES || res.starts_with("[masked ") {
        return false;
    }
    let tool = obj.get("tool").and_then(Value::as_str).unwrap_or("tool");
    let ok = obj.get("ok").and_then(Value::as_bool).unwrap_or(true);
    let target = action_target_hint(assistant_action);
    let stub = if ok {
        format!(
            "[masked {tool}{target} output ({} bytes): {} ; re-read if details needed]",
            res.len(),
            single_line_preview(res, 140)
        )
    } else {
        format!(
            "[masked failed {tool}{target} output ({} bytes): head={} | tail={}]",
            res.len(),
            single_line_preview(res, 160),
            tail_preview(res, 320).replace('\n', " ")
        )
    };
    obj.insert("result".into(), Value::String(stub));
    true
}

fn mask_tool_result_message(content: &str, assistant_content: Option<&str>) -> Option<String> {
    let mut val: Value = serde_json::from_str(content).ok()?;
    let obj = val.as_object_mut()?;
    let asst_val = assistant_content.and_then(|s| serde_json::from_str::<Value>(s).ok());
    if let Some(arr) = obj.get_mut("batch_results").and_then(Value::as_array_mut) {
        let batch_ops = asst_val.as_ref().and_then(|v| v.get("batch")).and_then(Value::as_array);
        let mut changed = false;
        for (idx, item) in arr.iter_mut().enumerate() {
            if let Some(item_obj) = item.as_object_mut() {
                let op_hint = batch_ops.and_then(|ops| ops.get(idx));
                changed |= mask_single_tool_result(item_obj, op_hint);
            }
        }
        return changed.then(|| val.to_string());
    }
    if obj.contains_key("tool") && mask_single_tool_result(obj, asst_val.as_ref()) {
        return Some(val.to_string());
    }
    None
}

pub(crate) fn has_maskable_observations(messages: &[Value]) -> bool {
    // Keep head 2 and recent tail protected (using tail=9 here accounts for any transient claim suffix).
    if messages.len() <= 11 {
        return false;
    }
    let end = messages.len() - 9;
    for idx in 2..end {
        if messages[idx]["role"] != "user" {
            continue;
        }
        let Some(content) = messages[idx]["content"].as_str() else {
            continue;
        };
        let asst = (messages[idx - 1]["role"] == "assistant").then(|| messages[idx - 1]["content"].as_str()).flatten();
        if mask_tool_result_message(content, asst).is_some() {
            return true;
        }
    }
    false
}

fn execution_nudge(messages: &[Value]) -> Option<String> {
    let start = messages
        .iter()
        .rposition(|m| {
            m["role"] == "user"
                && m["content"]
                    .as_str()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .is_some_and(|v| v.get("compacted_history").and_then(Value::as_bool) == Some(true))
        })
        .map_or(0, |idx| idx + 1);
    let slice = &messages[start..];

    let mut pairs: Vec<(Value, Option<Value>)> = Vec::new();
    let mut turns: Vec<Vec<(Value, Option<Value>)>> = Vec::new();
    let mut i = 0usize;
    while i < slice.len() {
        if slice[i]["role"] == "assistant" {
            if let Some(asst) = slice[i]["content"].as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()) {
                let next_user = slice
                    .get(i + 1)
                    .filter(|m| m["role"] == "user")
                    .and_then(|m| m["content"].as_str())
                    .and_then(|s| serde_json::from_str::<Value>(s).ok());
                let mut turn_items = Vec::new();
                if let Some(batch) = asst.get("batch").and_then(Value::as_array) {
                    let res_arr = next_user.as_ref().and_then(|u| u.get("batch_results")).and_then(Value::as_array);
                    for (idx, act) in batch.iter().enumerate() {
                        let res = res_arr.and_then(|r| r.get(idx)).cloned();
                        pairs.push((act.clone(), res.clone()));
                        turn_items.push((act.clone(), res));
                    }
                } else if asst.get("op").is_some() {
                    let res = next_user.as_ref().filter(|u| u.get("tool").is_some()).cloned();
                    pairs.push((asst.clone(), res.clone()));
                    turn_items.push((asst, res));
                }
                if !turn_items.is_empty() {
                    turns.push(turn_items);
                }
            }
        }
        i += 1;
    }
    if pairs.is_empty() {
        return None;
    }

    // 1. Consecutive edit / patch failures.
    let mut edit_fail_streak = 0usize;
    for (act, res) in pairs.iter().rev() {
        let op = act["op"].as_str().unwrap_or("");
        if matches!(op, "edit_file" | "edit_lines" | "apply_patch") {
            match res.as_ref().and_then(|r| r.get("ok")).and_then(Value::as_bool) {
                Some(false) => edit_fail_streak += 1,
                Some(true) => break,
                None => {}
            }
        }
    }
    if edit_fail_streak >= 2 {
        return Some(
            "Recent edit/patch operations failed repeatedly. Re-read the target region with read_file to inspect current LINE:HASH anchors and apply edits with edit_lines rather than retrying stale hunks.".into(),
        );
    }

    // 2. Consecutive shell failures.
    let mut shell_fail_streak = 0usize;
    for (act, res) in pairs.iter().rev() {
        if act["op"].as_str() == Some("shell") {
            match res.as_ref().and_then(|r| r.get("ok")).and_then(Value::as_bool) {
                Some(false) => shell_fail_streak += 1,
                Some(true) => break,
                None => {}
            }
        }
    }
    if shell_fail_streak >= 3 {
        return Some(
            "The last several shell commands all failed. Stop retrying variations, inspect the underlying files and error diagnostics directly, and address the root cause.".into(),
        );
    }

    // 3. File churn / failing-test oscillation within recent 14 turns.
    let churn_start = turns.len().saturating_sub(14);
    let mut path_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut recent_shell_fails = 0usize;
    for turn_items in &turns[churn_start..] {
        for (act, res) in turn_items {
            let op = act["op"].as_str().unwrap_or("");
            if matches!(op, "edit_file" | "edit_lines") {
                if let Some(p) = act.get("path").and_then(Value::as_str) {
                    *path_counts.entry(p.to_owned()).or_default() += 1;
                }
            } else if op == "apply_patch" {
                *path_counts.entry("patch".into()).or_default() += 1;
            } else if op == "shell" && res.as_ref().and_then(|r| r.get("ok")).and_then(Value::as_bool) == Some(false) {
                recent_shell_fails += 1;
            }
        }
    }
    if recent_shell_fails >= 2 && path_counts.values().any(|&c| c >= 5) {
        return Some(
            "You have repeatedly modified the same file while shell checks continue to fail. Re-examine your design assumptions and full diagnostics before editing again.".into(),
        );
    }

    // 4. Repeated read-only probes (batch-aware; resets on edits/plans/handoffs).
    let mut probe_actions: Vec<(String, Value, Option<String>)> = Vec::new();
    'turns: for turn_items in turns.iter().rev() {
        for (act, _) in turn_items.iter().rev() {
            let Some((op, key)) = normalized_action_key(act) else { continue };
            if matches!(
                op.as_str(),
                "edit_file" | "edit_lines" | "apply_patch" | "wb_write" | "handoff" | "finish" | "update_plan"
            ) {
                break 'turns;
            }
            let cmd = (op == "shell").then(|| act["command"].as_str().unwrap_or("").to_owned());
            probe_actions.push((op, key, cmd));
            if probe_actions.len() >= 10 {
                break 'turns;
            }
        }
    }
    if !probe_actions.is_empty() {
        let window = &probe_actions[..probe_actions.len().min(6)];
        let duplicate = window[1..].iter().any(|(_, key, _)| *key == window[0].1);
        let shell_count = window.iter().filter(|(op, _, _)| op == "shell").count();
        let probe_count = window
            .iter()
            .filter(|(op, _, cmd)| op == "shell" && cmd.as_deref().is_some_and(is_readonly_shell_probe))
            .count();
        if duplicate || (shell_count >= 4 && probe_count >= 3) {
            return Some(
                "You have repeated similar read-only inspection commands across several turns. Do not re-verify unchanged workspace state; proceed directly to making the next edit (prefer edit_lines or edit_file), handing off subtasks, or calling finish with your verified results.".into(),
            );
        }
    }

    // 5. Option A tail verification reminder (only if no loop pattern above fired).
    let mut latest_check: Option<bool> = None;
    let mut edit_since_check = false;
    for (act, res) in pairs.iter().rev() {
        let op = act["op"].as_str().unwrap_or("");
        let ok = res.as_ref().and_then(|r| r.get("ok")).and_then(Value::as_bool);
        if matches!(op, "shell" | "run_skill_script") {
            if let Some(passed) = ok {
                latest_check = Some(passed);
                break;
            }
        } else if matches!(op, "edit_file" | "edit_lines" | "apply_patch") && ok == Some(true) {
            edit_since_check = true;
        }
    }
    let already_bounced = messages.last().and_then(|m| m["content"].as_str()).is_some_and(|s| {
        serde_json::from_str::<Value>(s).ok().and_then(|v| v.get("pre_completion_check").and_then(Value::as_bool))
            == Some(true)
    });
    if already_bounced {
        return None;
    }
    if latest_check == Some(false) {
        return Some(
            "Reminder: your last shell/script command failed. Fix the root cause and re-run verification before calling finish (or document exact blockers if unresolvable).".into(),
        );
    }
    if edit_since_check {
        return Some(
            "Reminder: you have workspace edits without a subsequent passing check. Run the relevant build or test command before calling finish.".into(),
        );
    }
    None
}

pub struct Store {
    db: Connection,
    workspace: Option<std::path::PathBuf>,
}

#[derive(Debug)]
pub struct Turn {
    pub kind: TurnKind,
    pub root: String,
    pub task: String,
    pub agent: String,
    pub messages: Vec<Value>,
    /// Pre-snapshot roots retain the provider's legacy environment-based selection.
    pub settings: Option<ModelSettings>,
    pub last_input_tokens: u64,
    pub last_history_bytes: usize,
}

#[derive(Debug)]
pub struct ToolJob {
    pub op_id: String,
    pub task: String,
    pub action: Value,
    pub activated_skills: Vec<String>,
}

#[derive(Debug)]
pub struct CompactionJob {
    pub task: String,
    pub agent: String,
    pub middle: Vec<Value>,
    /// Message identities captured with the history snapshot that produced `middle`.
    pub snapshot: CompactionSnapshot,
    pub settings: Option<ModelSettings>,
}

#[derive(Debug, Clone)]
pub struct CompactionSnapshot {
    token: String,
    start_rowid: i64,
    end_rowid: i64,
    dropped: usize,
    automatic: bool,
}

// Completions exist only in this daemon. Releasing a durable reservation (including
// recovery) invalidates its token before a new job can reuse the model_reserved bit.
const COMPACTION_RESERVATIONS: &str = "
CREATE TEMP TABLE compactions (
    task TEXT PRIMARY KEY, token TEXT NOT NULL, owner TEXT NOT NULL, is_tree INTEGER NOT NULL,
    round INTEGER, stopped TEXT, tree_stopped TEXT, valid INTEGER NOT NULL DEFAULT 1
);
CREATE TEMP TRIGGER release_compaction AFTER UPDATE OF model_reserved ON main.tasks
WHEN OLD.model_reserved=1 AND NEW.model_reserved=0 BEGIN
    DELETE FROM compactions WHERE task=NEW.id;
END;";

// These pragmas and the schema are committed together, before any work is admitted.
const APP_ID: i64 = 0x5357524d; // SWRM
const MAX_CHECK_ATTEMPTS: u32 = 10;
// Status must stay well below the 8 MiB IPC frame even when a tool produced unbounded output.
const STATUS_EVIDENCE_LIMIT: i64 = 200;
const STATUS_PREVIEW_BYTES: usize = 4096;
// At most six encoded bytes per source byte (e.g. a NUL) plus bounded UUID metadata.
const EVIDENCE_PAGE_BYTES: usize = 1024 * 1024;
const EVIDENCE_PAYLOAD_BYTES: usize = EVIDENCE_PAGE_BYTES / 7;
const EVIDENCE_PAGE_ROWS: usize = 64;
const SCHEMA_V1: &str = "
CREATE TABLE settings (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    max_agents INTEGER NOT NULL CHECK(max_agents>0),
    turn_budget INTEGER NOT NULL CHECK(turn_budget>0),
    workspace BLOB
);
CREATE TABLE agents (name TEXT PRIMARY KEY NOT NULL);
CREATE TABLE tasks (
    id TEXT PRIMARY KEY NOT NULL,
    root TEXT NOT NULL REFERENCES tasks(id), parent TEXT REFERENCES tasks(id),
    agent TEXT NOT NULL REFERENCES agents(name), prompt TEXT NOT NULL,
    status TEXT NOT NULL CHECK(status IN ('queued','running','waiting','approval','done','failed','cancelled','unknown')),
    turns_used INTEGER NOT NULL DEFAULT 0,
    introduced INTEGER NOT NULL DEFAULT 0,
    model_reserved INTEGER NOT NULL DEFAULT 0,
    check_command TEXT, proposal TEXT, result TEXT
);
CREATE INDEX runnable ON tasks(status);
CREATE UNIQUE INDEX one_model_per_agent ON tasks(agent) WHERE model_reserved=1;
CREATE TABLE messages (
    agent TEXT NOT NULL REFERENCES agents(name),
    role TEXT NOT NULL CHECK(role IN ('assistant','user')), content TEXT NOT NULL
);
CREATE INDEX private_chat ON messages(agent);
CREATE TABLE operations (
    id TEXT PRIMARY KEY NOT NULL, task TEXT NOT NULL REFERENCES tasks(id), action TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('approval','ready','started','done','denied','cancelled','unknown')),
    reserved INTEGER NOT NULL DEFAULT 0, ok INTEGER, result TEXT
);
CREATE INDEX operation_history ON operations(task);
CREATE UNIQUE INDEX one_pending ON operations(task) WHERE state IN ('approval','ready','started');
CREATE INDEX live_tools ON operations(task) WHERE reserved=1;
CREATE VIEW occupied_agents AS
    SELECT agent FROM tasks WHERE model_reserved=1
    UNION ALL SELECT t.agent FROM tasks t JOIN operations o ON t.id=o.task WHERE o.reserved=1;
";

// Only roots own a policy. All descendants consult that same row at admission.
const MIGRATE_V2: &str = "
CREATE TABLE root_policies (
    root TEXT PRIMARY KEY NOT NULL REFERENCES tasks(id),
    policy TEXT NOT NULL CHECK(policy IN ('auto','review'))
);
INSERT INTO root_policies(root,policy) SELECT id,'review' FROM tasks WHERE root=id;
";

const MIGRATE_V4: &str = "
CREATE TABLE model_overrides (
    provider TEXT PRIMARY KEY NOT NULL,
    model TEXT,
    effort TEXT
);
CREATE TABLE root_model_settings (
    root TEXT PRIMARY KEY NOT NULL REFERENCES tree_runs(root),
    model TEXT,
    effort TEXT
);
";

const MIGRATE_V6: &str = "
DROP INDEX IF EXISTS one_model_per_agent;
";

const MIGRATE_V8: &str = "
ALTER TABLE node_messages ADD COLUMN meta TEXT;
ALTER TABLE messages ADD COLUMN meta TEXT;
ALTER TABLE tasks ADD COLUMN last_input_tokens INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tasks ADD COLUMN last_history_bytes INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tasks ADD COLUMN total_input_tokens INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tasks ADD COLUMN total_cached_tokens INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tasks ADD COLUMN total_output_tokens INTEGER NOT NULL DEFAULT 0;
";

const MIGRATE_V9: &str = "
ALTER TABLE settings ADD COLUMN active_provider TEXT;
ALTER TABLE root_model_settings ADD COLUMN provider TEXT;
";

const MIGRATE_V10: &str = "
CREATE TABLE root_policies_v10 (
    root TEXT PRIMARY KEY NOT NULL REFERENCES tasks(id),
    policy TEXT NOT NULL CHECK(policy IN ('auto','review')),
    sandbox TEXT NOT NULL DEFAULT 'direct' CHECK(sandbox IN ('direct','staged','read_only'))
);
INSERT INTO root_policies_v10(root,policy,sandbox) SELECT root,policy,sandbox FROM root_policies;
DROP TABLE root_policies;
ALTER TABLE root_policies_v10 RENAME TO root_policies;
DROP INDEX IF EXISTS one_pending;
ALTER TABLE operations ADD COLUMN batch_id TEXT;
ALTER TABLE operations ADD COLUMN seq_idx INTEGER NOT NULL DEFAULT 0;
ALTER TABLE operations ADD COLUMN call_id TEXT;
CREATE INDEX operation_batch ON operations(task, batch_id, seq_idx);
ALTER TABLE tree_runs ADD COLUMN plan_json TEXT;
CREATE TABLE steerings (
    id TEXT PRIMARY KEY NOT NULL,
    root TEXT NOT NULL REFERENCES tree_runs(root),
    task TEXT,
    text TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX steering_queue ON steerings(root);
";

// Claim, approval and restart cleanup must agree on which pending rows still belong to
// live work. A tree check belongs to the round, even after its owning stage finishes.
const ELIGIBLE_OPERATIONS: &str = "
CREATE TEMP VIEW eligible_operations AS
SELECT o.rowid AS sequence,o.* FROM operations o JOIN tasks t ON t.id=o.task LEFT JOIN tree_runs g ON g.root=t.root
WHERE o.state IN ('ready','approval') AND o.round=t.round
  AND NOT EXISTS (SELECT 1 FROM operations u WHERE u.task=t.id AND u.state='unknown')
  AND CASE WHEN json_extract(o.action,'$.op')='verify' THEN
      o.state='ready' AND json_extract(o.action,'$.command')=t.check_command
      AND CASE WHEN g.root IS NULL THEN t.status='waiting' AND t.proposal IS NOT NULL
               ELSE g.phase='check' AND g.round=o.round AND t.id=coalesce(g.active_root,g.root)
                    AND t.status NOT IN ('failed','cancelled','unknown') END
  ELSE t.status IN ('waiting','approval') AND (g.root IS NULL OR (g.phase='work' AND g.round=o.round)) END;
";

fn unix_secs_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn model_settings_row(row: &Row<'_>) -> rusqlite::Result<ModelSettings> {
    Ok(ModelSettings { provider: None, model: row.get(0)?, effort: row.get(1)? })
}

fn root_model_settings_row(row: &Row<'_>) -> rusqlite::Result<ModelSettings> {
    Ok(ModelSettings { provider: row.get(0)?, model: row.get(1)?, effort: row.get(2)? })
}

fn root_model_settings(db: &Connection, root: &str) -> Result<Option<ModelSettings>> {
    db.query_row("SELECT provider,model,effort FROM root_model_settings WHERE root=?1", [root], root_model_settings_row)
        .optional()
        .db()
}

fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}

// Translate database errors at the boundary; application rejections remain ordinary strings.
trait Db<T> {
    fn db(self) -> Result<T>;
}
impl<T> Db<T> for rusqlite::Result<T> {
    fn db(self) -> Result<T> {
        self.map_err(error)
    }
}

fn id() -> String {
    Uuid::new_v4().to_string()
}

// SQLite text substr/length stop at NUL. Slice BLOBs and remove only a partial
// trailing UTF-8 code point. All stored fields originate as Rust strings.
fn utf8_prefix(bytes: &[u8]) -> &str {
    match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(e) => std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap(),
    }
}

fn preview(bytes: &[u8], limit: usize) -> String {
    if bytes.len() <= limit {
        utf8_prefix(bytes).to_owned()
    } else {
        format!("{}…", utf8_prefix(&bytes[..limit]))
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct EvidenceCursor {
    version: u8,
    task: String,
    verify_task: String,
    round: i64,
    last_row: i64,
    row: i64,
    op: String,
    action_offset: usize,
    result_offset: usize,
    // Earlier batch calls can still finish after a later call. Freeze membership
    // of the page sequence, including these outstanding calls at first read.
    pending: Vec<String>,
}

fn parse_cursor(raw: &str) -> Result<EvidenceCursor> {
    let invalid = || "invalid evidence cursor".to_owned();
    if raw.len() > 8192 {
        return Err(invalid());
    }
    let c: EvidenceCursor = serde_json::from_slice(&B64.decode(raw).map_err(|_| invalid())?).map_err(|_| invalid())?;
    if c.version != 1 || c.row <= 0 || c.last_row < c.row || c.round < 1 {
        return Err(invalid());
    }
    Ok(c)
}

const EVIDENCE_SCOPE: &str = "(task=?1 OR (task=?2 AND round=?3 AND json_extract(action,'$.op')='verify'))";

fn field<'a>(action: &'a Value, key: &str) -> Result<&'a str> {
    action[key].as_str().ok_or_else(|| format!("expected string field {key}"))
}

fn nonempty<'a>(text: &'a str, key: &str) -> Result<&'a str> {
    if text.trim().is_empty() {
        Err(format!("empty {key}"))
    } else {
        Ok(text)
    }
}

fn check_member(db: &Connection, agent: &str) -> Result<()> {
    let found: bool =
        db.query_row("SELECT EXISTS(SELECT 1 FROM agents WHERE name=?1 AND internal=0)", [agent], |r| r.get(0)).db()?;
    if found {
        Ok(())
    } else {
        Err(format!("unknown agent: {agent}"))
    }
}

fn members(db: &Connection) -> Result<Value> {
    let mut q = db.prepare("SELECT name FROM agents WHERE internal=0 ORDER BY rowid").db()?;
    let names = q.query_map([], |r| Ok(json!({"name":r.get::<_, String>(0)?}))).db()?;
    Ok(Value::Array(names.collect::<rusqlite::Result<_>>().db()?))
}

fn message_with_meta(db: &Connection, agent: &str, role: &str, content: &str, meta: Option<&Value>) -> Result<()> {
    let meta_json = meta.map(Value::to_string);
    db.execute(
        "INSERT INTO messages(agent,role,content,meta) VALUES (?1,?2,?3,?4)",
        params![agent, role, content, meta_json],
    )
    .db()?;
    Ok(())
}

fn message(db: &Connection, agent: &str, role: &str, content: &str) -> Result<()> {
    message_with_meta(db, agent, role, content, None)
}

fn node_message_with_meta(db: &Connection, task: &str, role: &str, content: &str, meta: Option<&Value>) -> Result<()> {
    let meta_json = meta.map(Value::to_string);
    db.execute(
        "INSERT INTO node_messages(task,role,content,meta) VALUES (?1,?2,?3,?4)",
        params![task, role, content, meta_json],
    )
    .db()?;
    Ok(())
}

fn node_message(db: &Connection, task: &str, role: &str, content: &str) -> Result<()> {
    node_message_with_meta(db, task, role, content, None)
}

fn history_msg(r: &Row<'_>) -> rusqlite::Result<Value> {
    let role: String = r.get(0)?;
    let content: String = r.get(1)?;
    let meta: Option<String> = r.get(2)?;
    let mut msg = json!({"role": role, "content": content});
    if let Some(raw) = meta {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            msg["meta"] = v;
        }
    }
    Ok(msg)
}

fn report(db: &Connection, task: &str, body: Value) -> Result<()> {
    if tree::work_root(db, task)?.is_some() {
        node_message(db, task, "user", &body.to_string())
    } else {
        db.execute(
            "INSERT INTO messages(agent,role,content) SELECT agent,'user',?2 FROM tasks WHERE id=?1",
            params![task, body.to_string()],
        )
        .db()?;
        Ok(())
    }
}

fn take_model(db: &Connection, task: &str) -> Result<String> {
    db.query_row(
        "UPDATE tasks SET model_reserved=0 WHERE id=?1 AND status='running' AND model_reserved=1 RETURNING agent",
        [task],
        |r| r.get(0),
    )
    .optional()
    .db()?
    .ok_or_else(|| "task does not have a running model turn".into())
}

fn queue(db: &Connection, task: &str, feedback: Value) -> Result<()> {
    report(db, task, feedback)?;
    db.execute("UPDATE tasks SET status='queued' WHERE id=?1", [task]).db()?;
    Ok(())
}

fn done(db: &Connection, task: &str, text: &str) -> Result<()> {
    let parent: Option<String> = db
        .query_row("UPDATE tasks SET status='done',result=?2 WHERE id=?1 RETURNING parent", params![task, text], |r| {
            r.get(0)
        })
        .db()?;
    if let Some(parent) = parent {
        queue(db, &parent, json!({"child":task,"status":"done","result":text}))?;
    }
    Ok(())
}

fn finish_check(db: &Connection, task: &str, ok: bool, text: &str) -> Result<()> {
    let attempt: u32 = db
        .query_row(
            "SELECT count(*) FROM operations WHERE task=?1 AND state='done' AND json_extract(action,'$.op')='verify'",
            [task],
            |r| r.get(0),
        )
        .db()?;
    let mut feedback =
        json!({"task":task,"tool":"verify","ok":ok,"result":text,"attempt":attempt,"max_attempts":MAX_CHECK_ATTEMPTS});
    if ok {
        report(db, task, feedback)?;
        let proposal: String = db.query_row("SELECT proposal FROM tasks WHERE id=?1", [task], |r| r.get(0)).db()?;
        return done(db, task, &proposal);
    }

    db.execute("UPDATE tasks SET proposal=NULL WHERE id=?1", [task]).db()?;
    if attempt < MAX_CHECK_ATTEMPTS {
        feedback["next"] = json!("Repair the failure and propose completion again to rerun the submitted check.");
        return queue(db, task, feedback);
    }
    report(db, task, feedback)?;
    stop_chain(db, task, "failed", &format!("verification failed (check attempt limit reached): {text}"))
}

// A failed, cancelled or uncertain prerequisite can never produce a successful ancestor.
fn stop_chain(db: &Connection, task: &str, mut status: &str, reason: &str) -> Result<()> {
    let mut current = Some(task.to_owned());
    let mut result = reason.to_owned();
    // Only the originating task receives private diagnostics. Parents get dependency state,
    // never raw child tool output, provider errors or other private conversation content.
    let summary = format!("Descendant task {task} ended with status {status}");
    while let Some(id) = current {
        current = db
            .query_row(
                "UPDATE tasks SET status=?2,result=?3 WHERE id=?1 RETURNING parent",
                params![id, status, result],
                |r| r.get(0),
            )
            .db()?;
        report(db, &id, json!({"task":id,"status":status,"result":result}))?;
        if current.is_some() {
            result.clone_from(&summary);
            if status != "unknown" {
                status = "failed";
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn operation_with_meta(
    db: &Connection,
    task: &str,
    action: &Value,
    state: &str,
    round: i64,
    batch_id: Option<&str>,
    seq_idx: usize,
    call_id: Option<&str>,
) -> Result<()> {
    db.execute(
        "INSERT INTO operations(id,task,action,state,round,batch_id,seq_idx,call_id) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![id(), task, action.to_string(), state, round, batch_id, seq_idx as i64, call_id],
    )
    .db()?;
    if batch_id.is_none() {
        let status = if state == "approval" { "approval" } else { "waiting" };
        db.execute("UPDATE tasks SET status=?2 WHERE id=?1", params![task, status]).db()?;
    }
    Ok(())
}

fn operation(db: &Connection, task: &str, action: &Value, state: &str, round: i64) -> Result<()> {
    operation_with_meta(db, task, action, state, round, None, 0, None)
}

fn schema_version(db: &Connection) -> Result<i64> {
    let app: i64 = db.pragma_query_value(None, "application_id", |r| r.get(0)).db()?;
    let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0)).db()?;
    if app == APP_ID && matches!(version, 1..=12) {
        return Ok(version);
    }
    let tables: i64 = db.query_row("SELECT count(*) FROM sqlite_schema", [], |r| r.get(0)).db()?;
    if app == 0 && version == 0 && tables == 0 {
        Ok(0)
    } else {
        Err("not a supported swarm database (foreign application or schema version)".into())
    }
}

impl Store {
    #[cfg(test)]
    pub(crate) fn conn(&self) -> &Connection {
        &self.db
    }
    pub fn open(path: &Path) -> Result<Self> {
        let mut db = Connection::open(path).db()?;
        db.busy_timeout(Duration::from_secs(5)).db()?;
        schema_version(&db)?; // Do not switch a foreign database into WAL mode.
        let mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0)).db()?;
        if mode != "wal" {
            return Err(format!("WAL journal mode unavailable: {mode}"));
        }
        db.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;").db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).db()?;
        let version = schema_version(&tx)?;
        if version == 0 {
            tx.execute_batch(SCHEMA_V1).db()?;
            tx.execute("INSERT INTO settings(singleton,max_agents,turn_budget) VALUES (1,1,1)", []).db()?;
            tx.execute("INSERT INTO agents(name) VALUES ('default')", []).db()?;
            tx.pragma_update(None, "application_id", APP_ID).db()?;
        }
        if version < 2 {
            tx.execute_batch(MIGRATE_V2).db()?;
            tx.pragma_update(None, "user_version", 2).db()?;
        }
        if version < 3 {
            tx.execute_batch(tree::MIGRATE_V3).db()?;
            tx.pragma_update(None, "user_version", 3).db()?;
        }
        if version < 4 {
            tx.execute_batch(MIGRATE_V4).db()?;
            tx.pragma_update(None, "user_version", 4).db()?;
        }
        if version < 5 {
            tx.execute_batch(tree::MIGRATE_V5).db()?;
            tx.pragma_update(None, "user_version", 5).db()?;
        }
        if version < 6 {
            tx.execute_batch(MIGRATE_V6).db()?;
            tx.pragma_update(None, "user_version", 6).db()?;
        }
        if version < 7 {
            tx.execute_batch(tree::MIGRATE_V7).db()?;
            tx.pragma_update(None, "user_version", 7).db()?;
        }
        if version < 8 {
            tx.execute_batch(MIGRATE_V8).db()?;
            tx.pragma_update(None, "user_version", 8).db()?;
        }
        if version < 9 {
            tx.execute_batch(MIGRATE_V9).db()?;
            tx.pragma_update(None, "user_version", 9).db()?;
        }
        if version < 10 {
            tx.execute_batch(MIGRATE_V10).db()?;
            tx.pragma_update(None, "user_version", 10).db()?;
        }
        if version < 11 {
            tx.execute_batch(board_mentions::MIGRATE).db()?;
            tx.execute_batch(board_review::MIGRATE).db()?;
            tx.pragma_update(None, "user_version", 11).db()?;
        }
        if version < 12 {
            tx.execute_batch(extensions::MIGRATE).db()?;
            tx.pragma_update(None, "user_version", 12).db()?;
        }
        tx.prepare("SELECT task, skill_id FROM skill_grants LIMIT 0").db()?;
        tx.query_row("SELECT 1 FROM settings,agents WHERE singleton=1 AND name='default'", [], |_| Ok(())).db()?;
        // Reject missing schema in the same transaction as the migration.
        tx.prepare(&format!("{TASK_VIEW} LIMIT 0")).db()?;
        tx.prepare("SELECT active_provider FROM settings LIMIT 0").db()?;
        tx.prepare("SELECT role,content,meta FROM messages LIMIT 0").db()?;
        tx.prepare("SELECT role,content,meta FROM node_messages LIMIT 0").db()?;
        tx.prepare(
            "SELECT last_input_tokens,last_history_bytes,total_input_tokens,total_cached_tokens,total_output_tokens FROM tasks LIMIT 0",
        )
        .db()?;
        tx.prepare("SELECT provider,model,effort FROM model_overrides LIMIT 0").db()?;
        tx.prepare("SELECT root,provider,model,effort FROM root_model_settings LIMIT 0").db()?;
        tx.prepare("SELECT root,round,subtree_root FROM tree_rounds LIMIT 0").db()?;
        tx.prepare(
            "SELECT root,key,kind,content,author_agent,publisher_task,round,version,seq,status,freshness,outdated_streak,updated_at FROM whiteboard_entries LIMIT 0",
        )
        .db()?;
        tx.prepare("SELECT root,round,task,seq,history_rowid FROM whiteboard_mentions LIMIT 0").db()?;
        tx.prepare("SELECT root,round,id,agent,status FROM whiteboard_mention_targets LIMIT 0").db()?;
        tx.prepare("SELECT root,task,round,token FROM wb_review_visits LIMIT 0").db()?;
        tx.prepare("SELECT visit,key,version,entry_seq,judgment,result FROM wb_review_items LIMIT 0").db()?;
        tx.prepare("SELECT batch_id,seq_idx,call_id FROM operations LIMIT 0").db()?;
        tx.prepare("SELECT plan_json FROM tree_runs LIMIT 0").db()?;
        tx.prepare("SELECT root,task,text FROM steerings LIMIT 0").db()?;
        tx.execute_batch(ELIGIBLE_OPERATIONS).db()?;
        tx.execute_batch(COMPACTION_RESERVATIONS).db()?;
        tx.commit().db()?;
        Ok(Self { db, workspace: None })
    }

    fn transaction<T>(&mut self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).db()?;
        let result = f(&tx)?;
        tx.commit().db()?;
        Ok(result)
    }

    pub fn bind_workspace(&mut self, workspace: &Path) -> Result<()> {
        let workspace = workspace.canonicalize().map_err(error)?;
        if !workspace.is_dir() {
            return Err("workspace is not a directory".into());
        }
        let bytes = workspace.as_os_str().as_encoded_bytes();
        self.transaction(|db| {
            let updated =
                db.execute("UPDATE settings SET workspace=?1 WHERE workspace IS NULL OR workspace=?1", [bytes]).db()?;
            if updated == 1 {
                Ok(())
            } else {
                Err("session belongs to another workspace".into())
            }
        })?;
        self.workspace = Some(workspace);
        Ok(())
    }

    pub fn active_provider(&self) -> Result<Option<String>> {
        self.db.query_row("SELECT active_provider FROM settings WHERE singleton=1", [], |r| r.get(0)).db()
    }

    pub fn set_active_provider(&mut self, provider: Option<&str>) -> Result<()> {
        self.transaction(|db| {
            db.execute("UPDATE settings SET active_provider=?1 WHERE singleton=1", [provider]).db()?;
            Ok(())
        })
    }

    /// With no daemon default this returns the provider's raw session overrides.
    pub fn model_settings(&self, provider: &str, default_model: Option<&str>) -> Result<ModelSettings> {
        let mut settings = self
            .db
            .query_row("SELECT model,effort FROM model_overrides WHERE provider=?1", [provider], model_settings_row)
            .optional()
            .db()?
            .unwrap_or_default();
        settings.provider = Some(provider.to_owned());
        if settings.model.is_none() {
            settings.model = default_model.map(str::to_owned);
        }
        Ok(settings)
    }

    pub fn set_model_settings(&mut self, provider: &str, settings: &ModelSettings) -> Result<()> {
        self.db
            .execute(
                "INSERT INTO model_overrides(provider,model,effort) VALUES (?1,?2,?3)
             ON CONFLICT(provider) DO UPDATE SET model=excluded.model,effort=excluded.effort",
                params![provider, settings.model, settings.effort],
            )
            .db()?;
        Ok(())
    }

    // Convenience API retained for callers that use the default admission policy.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn submit(&mut self, agent: &str, prompt: &str) -> Result<String> {
        self.submit_checked(agent, prompt, None)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn submit_checked(&mut self, agent: &str, prompt: &str, check: Option<&str>) -> Result<String> {
        self.submit_with_policy(agent, prompt, check, false)
    }

    pub fn submit_with_policy(
        &mut self,
        agent: &str,
        prompt: &str,
        check: Option<&str>,
        review: bool,
    ) -> Result<String> {
        self.submit_with_model(agent, prompt, check, review, &ModelSettings::default())
    }

    pub fn submit_with_model(
        &mut self,
        agent: &str,
        prompt: &str,
        check: Option<&str>,
        review: bool,
        settings: &ModelSettings,
    ) -> Result<String> {
        self.submit_with_full_options(agent, prompt, check, review, settings, None)
    }

    pub fn submit_with_full_options(
        &mut self,
        agent: &str,
        prompt: &str,
        check: Option<&str>,
        review: bool,
        settings: &ModelSettings,
        context_prefix: Option<&str>,
    ) -> Result<String> {
        self.submit_with_skills(agent, prompt, check, review, settings, context_prefix, &[])
    }

    #[allow(clippy::too_many_arguments)]
    pub fn submit_with_skills(
        &mut self,
        agent: &str,
        prompt: &str,
        check: Option<&str>,
        review: bool,
        settings: &ModelSettings,
        context_prefix: Option<&str>,
        activated: &[String],
    ) -> Result<String> {
        self.create_root(agent, prompt, check, review, Some(settings), context_prefix, activated)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn continue_tree(
        &mut self,
        target_id: &str,
        prompt: &str,
        check: Option<&str>,
        review: bool,
        settings: &ModelSettings,
    ) -> Result<(String, String)> {
        self.continue_tree_with_skills(target_id, prompt, check, review, settings, None, &[])
    }

    #[allow(clippy::too_many_arguments)]
    pub fn continue_tree_with_skills(
        &mut self,
        target_id: &str,
        prompt: &str,
        check: Option<&str>,
        review: bool,
        settings: &ModelSettings,
        context_prefix: Option<&str>,
        activated: &[String],
    ) -> Result<(String, String)> {
        nonempty(prompt, "prompt")?;
        if let Some(c) = check {
            nonempty(c, "check command")?;
        }
        self.transaction(|db| {
            let root: String = db
                .query_row("SELECT root FROM tasks WHERE id=?1", [target_id], |r| r.get(0))
                .optional()
                .db()?
                .ok_or_else(|| format!("unknown task: {target_id}"))?;
            let row: Option<(String, i64, Option<String>)> = db
                .query_row("SELECT phase,round,continuation_node FROM tree_runs WHERE root=?1", [&root], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()
                .db()?;
            let Some((phase, round, continuation_node)) = row else {
                return Err("legacy task cannot be continued as a tree".into());
            };
            if phase != "complete" {
                return Err("session has active work; wait for it to settle or start a new session".into());
            }
            let Some(node_id) = continuation_node else {
                return Err("session has no single leaf or summarizer node to continue".into());
            };
            if target_id != root && target_id != node_id {
                return Err("only the sole leaf or summarizer node can be continued".into());
            }
            let blocked: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM tasks WHERE parent=?1)
                        OR EXISTS(SELECT 1 FROM tasks WHERE id=?1 AND model_reserved=1)
                        OR EXISTS(SELECT 1 FROM operations WHERE task=?1 AND reserved=1)",
                    [&node_id],
                    |r| r.get(0),
                )
                .db()?;
            if blocked {
                return Err("selected continuation node cannot be expanded".into());
            }
            let tail_op: Option<(String, String)> = db
                .query_row(
                    "SELECT role,content FROM node_messages WHERE task=?1 ORDER BY rowid DESC LIMIT 1",
                    [&node_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .db()?;
            if let Some((role, content)) = tail_op {
                if role == "assistant"
                    && serde_json::from_str::<Value>(&content)
                        .ok()
                        .and_then(|v| v["op"].as_str().map(str::to_owned))
                        .as_deref()
                        == Some("finish")
                {
                    node_message(db, &node_id, "user", r#"{"finished":true}"#)?;
                }
            }
            // The next worker can cite this observed receipt, even when a different node ran the check.
            let receipt = db.query_row(
                "SELECT o.id,o.task,o.ok,substr(r.check_command,1,1024),length(r.check_command)>1024
                 FROM tree_rounds r JOIN operations o ON o.task=r.subtree_root AND o.round=r.round
                 WHERE r.root=?1 AND r.round=?2 AND o.state='done' AND json_extract(o.action,'$.op')='verify'
                   AND json_extract(o.action,'$.command')=r.check_command ORDER BY o.rowid DESC LIMIT 1",
                params![root, round],
                |r| Ok(json!({"previous_round_check": {"root": root, "round": round,
                    "operation_id": r.get::<_, String>(0)?, "task": r.get::<_, String>(1)?, "ok": r.get::<_, bool>(2)?,
                    "command": r.get::<_, String>(3)?, "command_truncated": r.get::<_, bool>(4)?}})),
            ).optional().db()?;
            if let Some(receipt) = receipt {
                node_message(db, &node_id, "user", &receipt.to_string())?;
            }
            let next_round = round + 1;
            db.execute(
                "UPDATE tree_runs SET round=?2,active_root=?3,continuation_node=NULL,reporter=?4,
                 phase='work',outcome=NULL,directory_used=0,result=NULL,question=NULL,round_turns_used=0
                 WHERE root=?1",
                params![root, next_round, node_id, id()],
            )
            .db()?;
            db.execute("UPDATE root_policies SET policy=?2 WHERE root=?1", params![root, if review { "review" } else { "auto" }])
                .db()?;
            db.execute(
                "INSERT INTO root_model_settings(root,provider,model,effort) VALUES (?1,?2,?3,?4)
                 ON CONFLICT(root) DO UPDATE SET provider=excluded.provider,model=excluded.model,effort=excluded.effort",
                params![root, settings.provider, settings.model, settings.effort],
            )
            .db()?;
            db.execute(
                "UPDATE tasks SET round=?2,prompt=?3,check_command=?4,handoff_context=NULL,
                 status='queued',introduced=0,proposal=NULL,result=NULL,wb_wait_key=NULL,wb_wait_seq=NULL WHERE id=?1",
                params![node_id, next_round, prompt, check],
            )
            .db()?;
            if let Some(cp) = context_prefix {
                let has_msgs: bool = db
                    .query_row("SELECT EXISTS(SELECT 1 FROM node_messages WHERE task=?1)", [&node_id], |r| r.get(0))
                    .db()?;
                if !has_msgs || !activated.is_empty() {
                    node_message(db, &node_id, "user", cp)?;
                }
            }
            db.execute(
                "INSERT INTO tree_rounds(root,round,subtree_root,prompt,check_command) VALUES (?1,?2,?3,?4,?5)",
                params![root, next_round, node_id, prompt, check],
            )
            .db()?;
            db.execute("DELETE FROM skill_grants WHERE task=?1", [&node_id]).db()?;
            extensions::grant(db, &node_id, activated)?;
            Ok((root, node_id))
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn create_root(
        &mut self,
        agent: &str,
        prompt: &str,
        check: Option<&str>,
        review: bool,
        tree_settings: Option<&ModelSettings>,
        context_prefix: Option<&str>,
        activated: &[String],
    ) -> Result<String> {
        nonempty(prompt, "prompt")?;
        if let Some(c) = check {
            nonempty(c, "check command")?;
        }
        self.transaction(|db| {
            check_member(db, agent)?;
            let task = id();
            db.execute(
                "INSERT INTO tasks(id,root,agent,prompt,handoff_context,status,check_command) VALUES (?1,?1,?2,?3,?4,'queued',?5)",
                params![task, agent, prompt, context_prefix, check],
            )
            .db()?;
            db.execute(
                "INSERT INTO root_policies(root,policy) VALUES (?1,?2)",
                params![task, if review { "review" } else { "auto" }],
            )
            .db()?;
            if let Some(settings) = tree_settings {
                db.execute(
                    "INSERT INTO tree_runs(root,reporter,round,active_root,round_turns_used) VALUES (?1,?2,1,?1,0)",
                    params![task, id()],
                )
                .db()?;
                db.execute(
                    "INSERT INTO tree_rounds(root,round,subtree_root,prompt,check_command) VALUES (?1,1,?1,?2,?3)",
                    params![task, prompt, check],
                )
                .db()?;
                db.execute(
                    "INSERT INTO root_model_settings(root,provider,model,effort) VALUES (?1,?2,?3,?4)",
                    params![task, settings.provider, settings.model, settings.effort],
                )
                .db()?;
            }
            extensions::grant(db, &task, activated)?;
            Ok(task)
        })
    }

    pub fn agents(&mut self) -> Result<Value> {
        members(&self.db)
    }

    pub fn tasks(&mut self) -> Result<Value> {
        let mut q = self.db.prepare(&format!("{TASK_VIEW} ORDER BY t.rowid")).db()?;
        let rows = q.query_map([false], task_view).db()?;
        Ok(Value::Array(rows.collect::<rusqlite::Result<_>>().db()?))
    }

    pub fn task(&mut self, id: &str) -> Result<Value> {
        self.task_page(id, 0)
    }

    pub fn task_page(&mut self, id: &str, approval_cursor: i64) -> Result<Value> {
        let tx = self.db.transaction().db()?;
        let mut task = tx
            .query_row(&format!("{TASK_VIEW} WHERE t.id=?2"), params![true, id], task_view)
            .optional()
            .db()?
            .ok_or_else(|| format!("unknown task: {id}"))?;
        let verify_task = task["active_root"].as_str().unwrap_or(id).to_owned();
        let verify_round = task["round"].as_i64().unwrap_or(1);
        let mut q = tx
            .prepare(&format!(
                "SELECT id,task,round,ok,json_extract(action,'$.op'),
                    substr(CAST(action AS BLOB),1,?4),substr(CAST(result AS BLOB),1,?4)
             FROM operations WHERE state='done' AND {EVIDENCE_SCOPE} ORDER BY rowid DESC LIMIT ?5"
            ))
            .db()?;
        let root = task["root"].clone();
        let evidence_params =
            params![id, verify_task, verify_round, STATUS_PREVIEW_BYTES as i64 + 1, STATUS_EVIDENCE_LIMIT + 1];
        let mut evidence = q.query_map(evidence_params, |r| {
            let raw: Vec<u8> = r.get(5)?;
            let result: Option<Vec<u8>> = r.get(6)?;
            let mut entry = json!({
                "id": r.get::<_,String>(0)?, "task": r.get::<_,String>(1)?, "root": root,
                "round": r.get::<_,i64>(2)?, "ok": r.get::<_,bool>(3)?,
                "result": result.as_deref().map(|b| preview(b, STATUS_PREVIEW_BYTES))
            });
            if raw.len() > STATUS_PREVIEW_BYTES {
                entry["action"] = json!({"op": r.get::<_,String>(4)?, "preview": preview(&raw, STATUS_PREVIEW_BYTES), "truncated": true});
                entry["action_truncated"] = json!(true);
                entry["truncated"] = json!(true);
            } else {
                entry["action"] = serde_json::from_slice(&raw).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Blob, Box::new(e))
                })?;
            }
            if result.is_some_and(|b| b.len() > STATUS_PREVIEW_BYTES) {
                entry["result_truncated"] = json!(true);
                entry["truncated"] = json!(true);
            }
            Ok(entry)
        }).db()?.collect::<rusqlite::Result<Vec<_>>>().db()?;
        drop(q);
        if evidence.len() as i64 > STATUS_EVIDENCE_LIMIT {
            evidence.pop();
            let total: i64 = tx
                .query_row(
                    &format!("SELECT count(*) FROM operations WHERE state='done' AND {EVIDENCE_SCOPE}"),
                    params![id, verify_task, verify_round],
                    |r| r.get(0),
                )
                .db()?;
            task["evidence_omitted"] = json!(total - STATUS_EVIDENCE_LIMIT);
            task["evidence_total"] = json!(total);
            task["evidence_truncated"] = json!(true);
        }
        if task["evidence_truncated"] == true || evidence.iter().any(|e| e["truncated"] == true) {
            task["evidence_truncated"] = json!(true);
            task["status_truncated"] = json!(true);
        }
        evidence.reverse();
        let (count, passed): (i64, bool) = tx.query_row(
            "SELECT count(*),coalesce(max(ok),0) FROM operations WHERE task=?1 AND round=?2 AND state='done' AND json_extract(action,'$.op')='verify'",
            params![verify_task,verify_round], |r| Ok((r.get(0)?,r.get(1)?))).db()?;
        let interrupted = task["tool_state"] == "unknown" && task["action"]["op"] == "verify";
        let attempted = interrupted || count > 0;
        let terminal = matches!(task["status"].as_str(), Some("failed" | "cancelled" | "unknown"));
        let verification = if passed {
            "passed"
        } else if task["check"].is_null() {
            "not_requested"
        } else if attempted && terminal {
            "failed"
        } else {
            "pending"
        };
        task["verification"] = json!(verification);
        if !passed {
            task["verification_note"] = json!(if interrupted {
                "No independent verification of completion: the submitted check started, but its outcome is unknown."
            } else if terminal && !attempted && !task["check"].is_null() {
                "No independent verification of completion: the task ended before the submitted check ran."
            } else {
                "No independent verification of completion."
            });
        }
        task["evidence"] = Value::Array(evidence);
        let (approvals, next) = pending_approvals(&tx, id, task["root"] == id, approval_cursor)?;
        task["pending_approvals"] = Value::Array(approvals);
        task["pending_approval_cursor"] = json!(next);
        if task["root"] == id {
            if task["kind"] == "root" {
                let outputs = tree::status_outputs(&tx, id)?;
                if outputs.truncated {
                    task["status_truncated"] = json!(true);
                }
                task["tree_nodes"] = outputs.nodes;
                task["leaf_results"] = outputs.leaves;
                let mut cq = tx
                    .prepare(
                        "SELECT substr(CAST(c.question AS BLOB),1,4097),substr(CAST(c.answer AS BLOB),1,4097) FROM clarifications c JOIN tree_runs g ON g.root=c.root
                         WHERE c.root=?1 AND c.round=g.round ORDER BY c.rowid DESC LIMIT ?2",
                    )
                    .db()?;
                let clarifications = cq
                    .query_map(params![id, STATUS_EVIDENCE_LIMIT + 1], |r| {
                        let mut row = json!({});
                        project_text(&mut row, r, 0, "question", 4096)?;
                        project_text(&mut row, r, 1, "answer", 4096)?;
                        Ok(row)
                    })
                    .db()?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .db()?;
                status_list(&mut task, "clarifications", clarifications);
                let mut rq = tx
                    .prepare(
                        "SELECT round,subtree_root,substr(CAST(prompt AS BLOB),1,4097),substr(CAST(check_command AS BLOB),1,4097),outcome,verification,substr(CAST(result AS BLOB),1,4097),continuation_node
                         FROM tree_rounds WHERE root=?1 ORDER BY round DESC LIMIT ?2",
                    )
                    .db()?;
                let rounds = rq
                    .query_map(params![id, STATUS_EVIDENCE_LIMIT + 1], |r| {
                        let mut row = json!({
                            "round": r.get::<_, u32>(0)?,
                            "subtree_root": r.get::<_, String>(1)?,
                            "outcome": r.get::<_, Option<String>>(4)?,
                            "verification": r.get::<_, Option<String>>(5)?,
                            "continuation_node": r.get::<_, Option<String>>(7)?
                        });
                        for (i, key) in [(2, "prompt"), (3, "check"), (6, "result")] {
                            project_text(&mut row, r, i, key, 4096)?;
                        }
                        Ok(row)
                    })
                    .db()?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .db()?;
                status_list(&mut task, "rounds", rounds);
                tree::status_whiteboard(&tx, id, &mut task)?;
            }
            if task["kind"] != "legacy" {
                if let Some(root_id) = task["root"].as_str().map(str::to_owned) {
                    let plan_raw: Option<Vec<u8>> = tx
                        .query_row(
                            "SELECT substr(CAST(plan_json AS BLOB),1,65537) FROM tree_runs WHERE root=?1",
                            [&root_id],
                            |r| r.get(0),
                        )
                        .optional()
                        .db()?
                        .flatten();
                    if let Some(raw) = plan_raw {
                        if raw.len() > 65536 {
                            task["status_truncated"] = json!(true);
                            task["plan_truncated"] = json!(true);
                        } else if let Ok(v) = serde_json::from_slice::<Value>(&raw) {
                            task["plan"] = v;
                        }
                    }
                    let steer_cnt: i64 =
                        tx.query_row("SELECT count(*) FROM steerings WHERE root=?1", [&root_id], |r| r.get(0)).db()?;
                    if steer_cnt > 0 {
                        task["pending_steerings"] = json!(steer_cnt);
                    }
                }
            }
            // User status only. Omit tool results and edit bodies, and bound even a single-line command.
            let receipts_total: i64 = tx
                .query_row(
                    "SELECT count(*) FROM tasks t JOIN operations o ON o.task=t.id WHERE t.root=?1 AND o.state='done'",
                    [id],
                    |r| r.get(0),
                )
                .db()?;
            let mut q = tx
                .prepare(
                    "SELECT t.id,t.agent,json_extract(o.action,'$.op'),
                COALESCE(substr(CASE json_extract(o.action,'$.op')
                    WHEN 'shell' THEN json_extract(o.action,'$.command')
                    WHEN 'verify' THEN json_extract(o.action,'$.command')
                    WHEN 'apply_patch' THEN 'patch'
                    WHEN 'grep_files' THEN json_extract(o.action,'$.pattern')
                    WHEN 'list_dir' THEN COALESCE(json_extract(o.action,'$.path'), '.')
                    WHEN 'read_skill' THEN json_extract(o.action,'$.name')
                    WHEN 'run_skill_script' THEN json_extract(o.action,'$.name') || ':' || json_extract(o.action,'$.path')
                    WHEN 'mcp_resources' THEN json_extract(o.action,'$.server')
                    WHEN 'mcp_read_resource' THEN json_extract(o.action,'$.server') || ':' || json_extract(o.action,'$.uri')
                    WHEN 'mcp_list' THEN COALESCE(json_extract(o.action,'$.server'), 'all')
                    WHEN 'mcp_call' THEN COALESCE(json_extract(o.action,'$.server'),'') || ':' || COALESCE(json_extract(o.action,'$.tool'),'')
                    WHEN 'update_plan' THEN 'plan'
                    ELSE json_extract(o.action,'$.path') END, 1, 120), ''),o.ok,o.id,o.round
                FROM tasks t JOIN operations o ON o.task=t.id WHERE t.root=?1 AND o.state='done'
                ORDER BY o.rowid DESC LIMIT ?2",
                )
                .db()?;
            let rows = q
                .query_map(params![id, STATUS_EVIDENCE_LIMIT], |r| {
                    Ok(json!({"task":r.get::<_,String>(0)?,"agent":r.get::<_,String>(1)?,
                "op":r.get::<_,String>(2)?,"label":r.get::<_,String>(3)?,"ok":r.get::<_,bool>(4)?,
                "id":r.get::<_,String>(5)?,"root":id,"round":r.get::<_,i64>(6)?}))
                })
                .db()?;
            let mut receipts = rows.collect::<rusqlite::Result<Vec<_>>>().db()?;
            drop(q);
            receipts.reverse();
            task["subtree_receipts"] = Value::Array(receipts);
            if receipts_total > STATUS_EVIDENCE_LIMIT {
                task["subtree_receipts_truncated"] = json!(true);
                task["subtree_receipts_omitted"] = json!(receipts_total - STATUS_EVIDENCE_LIMIT);
                task["subtree_receipts_total"] = json!(receipts_total);
            }
        }
        let is_tree = task["kind"] != "legacy";
        let is_root = task["root"].as_str() == Some(id);
        let (inp, cached, out, last_in): (u64, u64, u64, u64) = if is_tree && is_root {
            let (inp, cached, out) = tx
                .query_row(
                    "SELECT COALESCE(SUM(total_input_tokens),0), COALESCE(SUM(total_cached_tokens),0), COALESCE(SUM(total_output_tokens),0)
                     FROM tasks WHERE root=?1",
                    [id],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
                )
                .db()?;
            let last_in: i64 =
                tx.query_row("SELECT last_input_tokens FROM tasks WHERE id=?1", [id], |r| r.get(0)).db()?;
            (inp.max(0) as u64, cached.max(0) as u64, out.max(0) as u64, last_in.max(0) as u64)
        } else {
            let (inp, cached, out, last_in) = tx
                .query_row(
                    "SELECT total_input_tokens, total_cached_tokens, total_output_tokens, last_input_tokens
                     FROM tasks WHERE id=?1",
                    [id],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?)),
                )
                .db()?;
            (inp.max(0) as u64, cached.max(0) as u64, out.max(0) as u64, last_in.max(0) as u64)
        };
        let hit_rate = if inp > 0 { cached as f64 / inp as f64 } else { 0.0 };
        task["usage"] = json!({
            "input_tokens": inp,
            "cached_tokens": cached,
            "output_tokens": out,
            "cache_hit_rate": hit_rate,
            "last_input_tokens": last_in
        });
        if task["subtree_receipts_truncated"] == true {
            task["status_truncated"] = json!(true);
        }
        tx.commit().db()?;
        Ok(task)
    }

    /// Resume within an immutable completed operation using byte offsets. Restrict each
    /// SQL query to the original task scope, even when the caller supplies the cursor.
    pub fn evidence_page(&mut self, id: &str, cursor: Option<&str>) -> Result<Value> {
        let tx = self.db.transaction().db()?;
        let (root, active, round): (String, String, i64) = tx
            .query_row(
                "SELECT t.root, CASE WHEN t.id=g.root THEN coalesce(g.active_root,t.id) ELSE t.id END,
             coalesce(g.round,t.round,1) FROM tasks t LEFT JOIN tree_runs g ON g.root=t.root WHERE t.id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .db()?
            .ok_or_else(|| format!("unknown task: {id}"))?;
        let mut c = if let Some(raw) = cursor {
            let c = parse_cursor(raw)?;
            if c.task != id {
                return Err("evidence cursor belongs to a different task".into());
            }
            // A continuation can promote a different stage while pages are being read.
            let valid_scope = c.verify_task == id
                || (id == root
                    && tx
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM tree_rounds WHERE root=?1 AND round=?2 AND subtree_root=?3)",
                            params![root, c.round, c.verify_task],
                            |r| r.get::<_, bool>(0),
                        )
                        .db()?);
            if !valid_scope {
                return Err("invalid evidence cursor scope".into());
            }
            c
        } else {
            let last_row = tx
                .query_row(
                    &format!("SELECT coalesce(max(rowid),0) FROM operations WHERE state='done' AND {EVIDENCE_SCOPE}"),
                    params![id, active, round],
                    |r| r.get(0),
                )
                .db()?;
            let mut q = tx.prepare(&format!("SELECT id FROM operations WHERE state IN ('ready','started','approval') AND rowid<=?4 AND {EVIDENCE_SCOPE} ORDER BY rowid")).db()?;
            let pending = q
                .query_map(params![id, active, round, last_row], |r| r.get(0))
                .db()?
                .collect::<rusqlite::Result<_>>()
                .db()?;
            EvidenceCursor {
                version: 1,
                task: id.to_owned(),
                verify_task: active,
                round,
                last_row,
                row: 0,
                op: String::new(),
                action_offset: 0,
                result_offset: 0,
                pending,
            }
        };
        let mut q = tx
            .prepare(&format!(
                "SELECT rowid,id,task,round,ok,octet_length(action),octet_length(result)
            FROM operations WHERE state='done' AND {EVIDENCE_SCOPE} AND rowid BETWEEN ?4 AND ?5
            AND id NOT IN (SELECT value FROM json_each(?6)) ORDER BY rowid LIMIT ?7"
            ))
            .db()?;
        let mut rows = q
            .query(params![
                id,
                c.verify_task,
                c.round,
                c.row,
                c.last_row,
                serde_json::to_string(&c.pending).map_err(error)?,
                EVIDENCE_PAGE_ROWS as i64 + 1
            ])
            .db()?;
        let mut read = tx.prepare("SELECT substr(CAST(action AS BLOB),?2,?3),substr(CAST(result AS BLOB),?4,?5) FROM operations WHERE rowid=?1").db()?;
        let mut entries = Vec::new();
        let mut budget = EVIDENCE_PAYLOAD_BYTES;
        let mut more = false;
        while let Some(r) = rows.next().db()? {
            let row: i64 = r.get(0).db()?;
            let op: String = r.get(1).db()?;
            if entries.is_empty() && cursor.is_some() && (row != c.row || op != c.op) {
                return Err("stale evidence cursor".into());
            }
            c.row = row;
            c.op = op;
            if budget < 4 || entries.len() == EVIDENCE_PAGE_ROWS {
                more = true;
                break;
            }
            let action_len = r.get::<_, u32>(5).db()? as usize;
            let result_len = r.get::<_, Option<u32>>(6).db()?.map(|n| n as usize);
            let (Some(action_left), Some(result_left)) =
                (action_len.checked_sub(c.action_offset), result_len.unwrap_or(0).checked_sub(c.result_offset))
            else {
                return Err("invalid evidence cursor offset".into());
            };
            let take_action = action_left.min(budget);
            let take_result = result_left.min(budget - take_action);
            let (action_bytes, result_bytes): (Vec<u8>, Option<Vec<u8>>) = read
                .query_row(
                    params![
                        row,
                        c.action_offset as i64 + 1,
                        take_action as i64,
                        c.result_offset as i64 + 1,
                        take_result as i64
                    ],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .db()?;
            let action = utf8_prefix(&action_bytes);
            let result = result_bytes.as_deref().map(utf8_prefix);
            if (!action_bytes.is_empty() && action.is_empty()) || (take_result >= 4 && result == Some("")) {
                return Err("invalid evidence cursor boundary".into());
            }
            let mut entry = json!({
                "op": c.op, "task": r.get::<_,String>(2).db()?, "root": root,
                "round": r.get::<_,i64>(3).db()?, "ok": r.get::<_,bool>(4).db()?, "result_null": result_len.is_none()
            });
            c.action_offset += action.len();
            c.result_offset += result.map_or(0, str::len);
            if !action.is_empty() {
                entry["action"] =
                    json!({"text":action,"next":(c.action_offset < action_len).then_some(c.action_offset)});
            }
            if let Some(result) = result.filter(|r| !r.is_empty() || result_len == Some(0)) {
                entry["result"] =
                    json!({"text":result,"next":(Some(c.result_offset) != result_len).then_some(c.result_offset)});
            }
            budget -= action.len() + result.map_or(0, str::len);
            entries.push(entry);
            if c.action_offset != action_len || c.result_offset != result_len.unwrap_or(0) {
                more = true;
                break;
            }
            c.action_offset = 0;
            c.result_offset = 0;
        }
        if cursor.is_some() && entries.is_empty() {
            return Err("stale evidence cursor".into());
        }
        let next = if more { Some(B64.encode(serde_json::to_vec(&c).map_err(error)?)) } else { None };
        Ok(json!({"id":id,"root":root,"round":c.round,"entries":entries,"next":next,"complete":!more}))
    }

    pub fn claim(&mut self) -> Result<Option<Turn>> {
        self.transaction(|db| {
            if let Some(reporter) = tree::claim_report(db)? {
                return Ok(Some(reporter));
            }
            let next = db
                .query_row(
                    "SELECT id,root,agent,prompt,introduced,round,last_input_tokens,last_history_bytes,
                     EXISTS(SELECT 1 FROM tree_runs WHERE tree_runs.root=tasks.root)
                     FROM tasks WHERE status='queued' AND model_reserved=0 ORDER BY rowid LIMIT 1",
                    [],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, bool>(4)?,
                            r.get::<_, i64>(5)?,
                            r.get::<_, i64>(6)?,
                            r.get::<_, i64>(7)?,
                            r.get::<_, bool>(8)?,
                        ))
                    },
                )
                .optional()
                .db()?;
            let Some((task, root, agent, prompt, introduced, round, last_in, last_bytes, is_tree)) = next else {
                return Ok(None);
            };
            let active_root = if is_tree {
                let active_root: String = db
                    .query_row("SELECT COALESCE(active_root,root) FROM tree_runs WHERE root=?1", [&root], |r| r.get(0))
                    .db()?;
                db.execute("UPDATE tree_runs SET round_turns_used=round_turns_used+1 WHERE root=?1", [&root]).db()?;
                db.execute(
                    "UPDATE tasks SET turns_used=(SELECT round_turns_used FROM tree_runs WHERE root=?1) WHERE id=?1",
                    [&root],
                )
                .db()?;
                active_root
            } else {
                db.execute("UPDATE tasks SET turns_used=turns_used+1 WHERE id=?1", [&root]).db()?;
                root.clone()
            };
            db.execute("UPDATE tasks SET status='running',introduced=1,model_reserved=1 WHERE id=?1", [&task]).db()?;
            if !introduced {
                let context: Option<String> =
                    db.query_row("SELECT handoff_context FROM tasks WHERE id=?1", [&task], |r| r.get(0)).db()?;
                if is_tree {
                    let has_prefix: bool = db
                        .query_row("SELECT EXISTS(SELECT 1 FROM node_messages WHERE task=?1)", [&task], |r| r.get(0))
                        .db()?;
                    if has_prefix {
                        let is_forked_child: bool = db
                            .query_row(
                                "SELECT EXISTS(SELECT 1 FROM tasks t JOIN tasks p ON p.id=t.parent WHERE t.id=?1 AND t.round=p.round)",
                                [&task],
                                |r| r.get(0),
                            )
                            .db()?;
                        let intro = if is_forked_child {
                            format!(
                                "Agent: {agent}\nTask: {task}\n\nYou are child stage @{agent} spawned by the handoff above. Do not repeat completed parent work; focus strictly on your assigned scope (ask is unavailable on child stages).\n\n{prompt}"
                            )
                        } else {
                            format!("Agent: {agent}\nTask: {task}\n\n{prompt}")
                        };
                        node_message(db, &task, "user", &intro)?;
                    } else {
                        if let Some(text) = context {
                            node_message(db, &task, "user", &text)?;
                        }
                        node_message(db, &task, "user", &format!("Agent: {agent}\nTask: {task}\n\n{prompt}"))?;
                    }
                } else {
                    if let Some(text) = context {
                        message(db, &agent, "user", &text)?;
                    }
                    message(db, &agent, "user", &prompt)?;
                }
            }
            if is_tree {
                board_mentions::deliver(db, &root, &task, round)?;
                let queued_steers: Vec<String> = {
                    let mut sq = db
                        .prepare(
                            "SELECT text FROM steerings WHERE root=?1 AND (task IS NULL OR task=?2) ORDER BY rowid",
                        )
                        .db()?;
                    let rows = sq.query_map(params![root, task], |r| r.get::<_, String>(0)).db()?;
                    rows.collect::<rusqlite::Result<_>>().db()?
                };
                if !queued_steers.is_empty() {
                    db.execute("DELETE FROM steerings WHERE root=?1 AND (task IS NULL OR task=?2)", params![root, task])
                        .db()?;
                    node_message(db, &task, "user", &json!({"steering":true,"messages":queued_steers}).to_string())?;
                }
            }
            let mut messages: Vec<Value> = if is_tree {
                let mut q = db.prepare("SELECT role,content,meta FROM node_messages WHERE task=?1 ORDER BY rowid").db()?;
                let rows = q.query_map([&task], history_msg).db()?;
                rows.collect::<rusqlite::Result<_>>().db()?
            } else {
                let mut q = db.prepare("SELECT role,content,meta FROM messages WHERE agent=?1 ORDER BY rowid").db()?;
                let rows = q.query_map([&agent], history_msg).db()?;
                rows.collect::<rusqlite::Result<_>>().db()?
            };
            if introduced || is_tree {
                let mut parts = Vec::new();
                if introduced {
                    let is_protocol_retry = messages.last().and_then(|m| m["content"].as_str()).is_some_and(|s| {
                        serde_json::from_str::<Value>(s).ok().is_some_and(|v| {
                            v["task"].as_str() == Some(task.as_str()) && v["protocol_error"].is_string()
                        })
                    });
                    if !is_tree {
                        let focus = if is_protocol_retry {
                            format!(
                                "Continue task {task}. Original request: {prompt}\nYour previous turn was rejected (see protocol_error above). Invoke one allowed tool with valid arguments (or, if tool calling is unavailable, respond with exactly one valid raw JSON action object and stop at '}}')."
                            )
                        } else {
                            format!("Continue task {task}. Original request: {prompt}")
                        };
                        parts.push(focus);
                    } else if is_protocol_retry {
                        parts.push(format!(
                            "Continue task {task}. Your previous turn was rejected (see protocol_error above). Invoke one allowed tool with valid arguments (or, if tool calling is unavailable, respond with exactly one valid raw JSON action object and stop at '}}')."
                        ));
                    } else if let Some(nudge) = execution_nudge(&messages) {
                        parts.push(nudge);
                    }
                }
                if is_tree {
                    let seen_seq: i64 = db
                        .query_row("SELECT wb_seen_seq FROM tasks WHERE id=?1", [&task], |r| r.get(0))
                        .db()?;
                    if let Some((wb_seq, digest)) = tree::whiteboard_digest(db, &root, seen_seq)? {
                        parts.push(digest);
                        db.execute("UPDATE tasks SET wb_seen_seq=?2 WHERE id=?1", params![task, wb_seq]).db()?;
                    }
                }
                if !parts.is_empty() {
                    // Inject transient protocol retry hint, repetition nudge, or delta whiteboard digest without mutating persisted history.
                    messages.push(json!({"role":"user","content":parts.join("\n\n")}));
                }
            }
            let kind = if !is_tree {
                TurnKind::Legacy
            } else if task == active_root {
                TurnKind::Root
            } else {
                TurnKind::Node
            };
            let settings = root_model_settings(db, &root)?;
            Ok(Some(Turn {
                kind,
                root,
                task,
                agent,
                messages,
                settings,
                last_input_tokens: last_in.max(0) as u64,
                last_history_bytes: last_bytes.max(0) as usize,
            }))
        })
    }

    pub fn record_usage(&mut self, task: &str, usage: &UsageStats, history_bytes: usize) -> Result<()> {
        self.transaction(|db| {
            if let Some(root) = tree::report_root(db, task)? {
                db.execute(
                    "UPDATE tasks SET total_input_tokens=total_input_tokens+?2,
                     total_cached_tokens=total_cached_tokens+?3,
                     total_output_tokens=total_output_tokens+?4 WHERE id=?1",
                    params![root, usage.input_tokens as i64, usage.cached_tokens as i64, usage.output_tokens as i64],
                )
                .db()?;
            } else {
                db.execute(
                    "UPDATE tasks SET last_input_tokens=?2, last_history_bytes=?3,
                     total_input_tokens=total_input_tokens+?2,
                     total_cached_tokens=total_cached_tokens+?4,
                     total_output_tokens=total_output_tokens+?5 WHERE id=?1",
                    params![
                        task,
                        usage.input_tokens as i64,
                        history_bytes as i64,
                        usage.cached_tokens as i64,
                        usage.output_tokens as i64
                    ],
                )
                .db()?;
            }
            Ok(())
        })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn apply(&mut self, task: &str, action: &Value) -> Result<()> {
        self.apply_with_meta(task, action, None)
    }

    pub fn apply_with_meta(&mut self, task: &str, action: &Value, meta: Option<&Value>) -> Result<()> {
        self.transaction(|db| {
            if let Some(root) = tree::report_root(db, task)? {
                return tree::finish_report(db, &root, action, meta);
            }
            let agent = take_model(db, task)?;
            if let Some(root) = tree::work_root(db, task)? {
                return tree::apply(db, &root, task, action, meta);
            }
            message_with_meta(db, &agent, "assistant", &action.to_string(), meta)?;
            match field(action, "op")? {
                "finish" => {
                    let text = nonempty(field(action, "text")?, "finish text")?;
                    let check: Option<String> =
                        db.query_row("SELECT check_command FROM tasks WHERE id=?1", [task], |r| r.get(0)).db()?;
                    if let Some(command) = check {
                        db.execute("UPDATE tasks SET proposal=?2 WHERE id=?1", params![task, text]).db()?;
                        operation(db, task, &json!({"op":"verify","command":command}), "ready", 1)
                    } else {
                        done(db, task, text)
                    }
                }
                "members" => queue(db,task,json!({"members":members(db)?})),
                "spawn" => {
                    let name = nonempty(field(action,"agent")?,"agent name")?;
                    db.execute("INSERT OR IGNORE INTO agents(name) VALUES (?1)", [name]).db()?;
                    check_member(db, name)?;
                    queue(db,task,json!({"spawned":name}))
                }
                "delegate" => {
                    let target = field(action,"agent")?;
                    let text = nonempty(field(action,"text")?,"delegation text")?;
                    check_member(db,target)?;
                    let cycle: bool = db.query_row("WITH RECURSIVE ancestors(id,parent,agent) AS (
                        SELECT id,parent,agent FROM tasks WHERE id=?1 UNION ALL
                        SELECT t.id,t.parent,t.agent FROM tasks t JOIN ancestors a ON t.id=a.parent)
                        SELECT EXISTS (SELECT 1 FROM ancestors WHERE agent=?2)",params![task,target],|r|r.get(0)).db()?;
                    if cycle { return Err("delegation would wait on an ancestor agent".into()); }
                    db.execute("INSERT INTO tasks(id,root,parent,agent,prompt,status) SELECT ?2,root,id,?3,?4,'queued' FROM tasks WHERE id=?1",
                        params![task,id(),target,text]).db()?;
                    db.execute("UPDATE tasks SET status='waiting' WHERE id=?1",[task]).db()?;
                    Ok(())
                }
                "send" => {
                    let target = field(action,"agent")?;
                    let text = nonempty(field(action,"text")?,"message text")?;
                    check_member(db,target)?;
                    message(db,target,"user",&json!({"from":agent,"message":text}).to_string())?;
                    queue(db,task,json!({"delivered_to":target}))
                }
                other => Err(format!("unknown model action: {other}")),
            }
        })
    }

    pub fn fail(&mut self, task: &str, error: &str) -> Result<()> {
        self.transaction(|db| {
            if let Some(root) = tree::report_root(db, task)? {
                return tree::fallback(db, &root, "reporter could not complete");
            }
            take_model(db, task)?;
            stop_work(db, task, "failed", error)
        })
    }

    pub fn fail_quota(&mut self, task: &str, error: &str) -> Result<()> {
        self.transaction(|db| {
            if let Some(root) = tree::report_root(db, task)? {
                return tree::fallback(
                    db,
                    &root,
                    "provider quota limit reached; pause requests and resume with continue",
                );
            }
            take_model(db, task)?;
            stop_work(db, task, "failed", error)
        })
    }

    pub fn reject_action(&mut self, task: &str, reason: &str) -> Result<()> {
        const MAX_ACTION_REJECTIONS: u32 = 5;
        self.transaction(|db| {
            if let Some(root) = tree::report_root(db, task)? {
                return tree::fallback(db, &root, "reporter could not complete");
            }
            let agent = take_model(db, task)?;
            let is_tree = tree::work_root(db, task)?.is_some();
            let (cur_round, prior): (i64, u32) = {
                let cur_round = if is_tree {
                    db.query_row(
                        "SELECT g.round FROM tasks t JOIN tree_runs g ON g.root=t.root WHERE t.id=?1",
                        [task],
                        |r| r.get(0),
                    )
                    .db()?
                } else {
                    1
                };
                let (sql, param1): (&str, &str) = if is_tree {
                    ("SELECT role,content FROM node_messages WHERE task=?1 ORDER BY rowid DESC", task)
                } else {
                    ("SELECT role,content FROM messages WHERE agent=?1 ORDER BY rowid DESC", &agent)
                };
                let mut q = db.prepare(sql).db()?;
                let mut rows = q.query([param1]).db()?;
                let mut streak = 0u32;
                while let Some(row) = rows.next().db()? {
                    let role: String = row.get(0).db()?;
                    let content: String = row.get(1).db()?;
                    if role != "user" {
                        break;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(&content) else {
                        break;
                    };
                    let round_ok = !is_tree || v["round"].as_i64().unwrap_or(1) == cur_round;
                    if v["task"].as_str() == Some(task) && v["protocol_error"].is_string() && round_ok {
                        streak += 1;
                    } else {
                        break;
                    }
                }
                (cur_round, streak)
            };
            if prior < MAX_ACTION_REJECTIONS {
                return queue(
                    db,
                    task,
                    json!({
                        "task": task,
                        "round": cur_round,
                        "protocol_error": reason,
                        "attempt": prior + 1,
                        "max_corrections": MAX_ACTION_REJECTIONS,
                        "next": "Invoke exactly one allowed tool with valid arguments (or return one raw JSON object with an allowed op and required fields without extra text)."
                    }),
                );
            }
            stop_work(db, task, "failed", reason)
        })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn request_tool(&mut self, task: &str, action: &Value) -> Result<()> {
        self.request_tool_with_meta(task, action, None)
    }

    pub fn request_tool_with_meta(&mut self, task: &str, action: &Value, meta: Option<&Value>) -> Result<()> {
        let output = ModelOutput::single(action.clone(), meta.cloned(), None);
        self.apply_model_output(task, &output)
    }

    pub fn apply_model_output(&mut self, task: &str, output: &ModelOutput) -> Result<()> {
        if output.actions.is_empty() {
            return Err("expected at least one model action".into());
        }
        if output.actions.len() == 1 {
            let ma = &output.actions[0];
            let op = field(&ma.action, "op")?;
            if op == "update_plan" {
                let plan_val = validate_update_plan(&ma.action)?;
                let plan_str = plan_val.to_string();
                return self.transaction(|db| {
                    let agent = take_model(db, task)?;
                    if let Some(root) = tree::work_root(db, task)? {
                        db.execute("UPDATE tree_runs SET plan_json=?2 WHERE root=?1", params![root, plan_str]).db()?;
                        node_message_with_meta(db, task, "assistant", &ma.action.to_string(), output.meta.as_ref())?;
                    } else {
                        message_with_meta(db, &agent, "assistant", &ma.action.to_string(), output.meta.as_ref())?;
                    }
                    queue(db, task, json!({"task":task,"tool":"update_plan","ok":true,"result":"Plan updated"}))
                });
            }
            if is_local_tool_op(op) {
                validate_local_tool(&ma.action)?;
                let bound = self.bind_tool(task, &ma.action)?;
                let ro = is_read_only_local_tool(op);
                return self.transaction(|db| {
                    let agent = take_model(db, task)?;
                    let (auto, round): (bool, i64) = db
                        .query_row(
                            "SELECT p.policy='auto', t.round FROM tasks t JOIN root_policies p ON p.root=t.root WHERE t.id=?1",
                            [task],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .db()?;
                    if tree::work_root(db, task)?.is_some() {
                        node_message_with_meta(db, task, "assistant", &ma.action.to_string(), output.meta.as_ref())?;
                    } else {
                        message_with_meta(db, &agent, "assistant", &ma.action.to_string(), output.meta.as_ref())?;
                    }
                    let state = if auto || ro { "ready" } else { "approval" };
                    operation_with_meta(db, task, &bound, state, round, None, 0, ma.call_id.as_deref())
                });
            }
            return self.apply_with_meta(task, &ma.action, output.meta.as_ref());
        }

        // Batch of multiple parallel tool calls (`TurnKind::Root | TurnKind::Node`).
        let mut validated_plans: Vec<Option<String>> = Vec::with_capacity(output.actions.len());
        let mut raw_actions = Vec::with_capacity(output.actions.len());
        for ma in &output.actions {
            let op = field(&ma.action, "op")?;
            if op == "update_plan" {
                validated_plans.push(Some(validate_update_plan(&ma.action)?.to_string()));
            } else if is_local_tool_op(op) {
                validate_local_tool(&ma.action)?;
                validated_plans.push(None);
            } else {
                return Err(format!("action {op} cannot be batched with other tools"));
            }
            raw_actions.push(ma.action.clone());
        }
        let bound = raw_actions.iter().map(|action| self.bind_tool(task, action)).collect::<Result<Vec<_>>>()?;
        let assistant_batch = json!({"batch": raw_actions}).to_string();
        self.transaction(|db| {
            let _agent = take_model(db, task)?;
            let Some(root) = tree::work_root(db, task)? else {
                return Err("legacy tasks do not support parallel tool batches".into());
            };
            let (auto, round): (bool, i64) = db
                .query_row(
                    "SELECT p.policy='auto', t.round FROM tasks t JOIN root_policies p ON p.root=t.root WHERE t.id=?1",
                    [task],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .db()?;
            node_message_with_meta(db, task, "assistant", &assistant_batch, output.meta.as_ref())?;
            let batch_id = id();
            for (idx, (ma, plan_opt)) in output.actions.iter().zip(validated_plans.iter()).enumerate() {
                if let Some(plan_str) = plan_opt {
                    db.execute("UPDATE tree_runs SET plan_json=?2 WHERE root=?1", params![root, plan_str]).db()?;
                    db.execute(
                        "INSERT INTO operations(id,task,action,state,reserved,ok,result,round,batch_id,seq_idx,call_id)
                         VALUES (?1,?2,?3,'done',0,1,'Plan updated',?4,?5,?6,?7)",
                        params![id(), task, ma.action.to_string(), round, batch_id, idx as i64, ma.call_id.as_deref()],
                    )
                    .db()?;
                } else {
                    let op = ma.action["op"].as_str().unwrap_or("");
                    let state = if auto || is_read_only_local_tool(op) { "ready" } else { "approval" };
                    operation_with_meta(
                        db,
                        task,
                        &bound[idx],
                        state,
                        round,
                        Some(&batch_id),
                        idx,
                        ma.call_id.as_deref(),
                    )?;
                }
            }
            refresh_batch_or_queue(db, task, &batch_id)
        })
    }

    pub fn approve(&mut self, approval_id: &str, allow: bool) -> Result<()> {
        self.transaction(|db| {
            let state = if allow { "ready" } else { "denied" };
            let (task, batch_id): (String, Option<String>) = db
                .query_row(
                    "UPDATE operations SET state=?2 WHERE id=?1 AND state='approval'
                       AND EXISTS (SELECT 1 FROM eligible_operations e WHERE e.id=operations.id)
                     RETURNING task,batch_id",
                    params![approval_id, state],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .db()?
                .ok_or("no such pending approval")?;
            if allow {
                let more: bool = db
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM operations WHERE task=?1 AND state='approval')",
                        [&task],
                        |r| r.get(0),
                    )
                    .db()?;
                let next_status = if more { "approval" } else { "waiting" };
                db.execute("UPDATE tasks SET status=?2 WHERE id=?1", params![task, next_status]).db()?;
                Ok(())
            } else if let Some(bid) = batch_id {
                db.execute(
                    "UPDATE operations SET state='denied', result=COALESCE(result,'tool denied by user')
                     WHERE task=?1 AND batch_id=?2 AND state IN ('approval','ready')",
                    params![task, bid],
                )
                .db()?;
                refresh_batch_or_queue(db, &task, &bid)
            } else {
                queue(db, &task, json!({"tool_denied":true}))
            }
        })
    }

    #[cfg(test)]
    pub fn claim_tool_job(&mut self) -> Result<Option<ToolJob>> {
        self.claim_tool_job_with(true)
    }

    /// Claim one ready tool operation, optionally excluding shell/verify work.
    ///
    /// With `shell_available=false` every other eligible tool (reads, edits, MCP calls) can still
    /// run while the daemon's shell slot pool is exhausted.
    pub fn claim_tool_job_with(&mut self, shell_available: bool) -> Result<Option<ToolJob>> {
        self.transaction(|db| {
            let claimed = db
                .query_row(
                    "UPDATE operations SET state='started',reserved=1 WHERE id=(
                         SELECT o.id FROM eligible_operations o
                         WHERE o.state='ready' AND o.reserved=0
                           AND (?1 OR COALESCE(json_extract(o.action,'$.op'),'') NOT IN ('shell','verify','run_skill_script'))
                           AND NOT EXISTS (
                               SELECT 1 FROM operations p
                               WHERE p.task=o.task AND o.batch_id IS NOT NULL AND p.batch_id=o.batch_id
                                 AND p.seq_idx < o.seq_idx AND p.state='approval'
                           )
                           AND NOT EXISTS (
                               SELECT 1 FROM operations s
                               WHERE s.task=o.task AND s.state='started'
                                 AND COALESCE(json_extract(s.action,'$.op'),'') NOT IN ('read_file','list_dir','grep_files','read_skill','mcp_list','mcp_resources','mcp_read_resource')
                           )
                           AND (
                               COALESCE(json_extract(o.action,'$.op'),'') IN ('read_file','list_dir','grep_files','read_skill','mcp_list','mcp_resources','mcp_read_resource')
                               OR (
                                   NOT EXISTS (SELECT 1 FROM operations s WHERE s.task=o.task AND s.state='started')
                                   AND NOT EXISTS (
                                       SELECT 1 FROM operations p
                                       WHERE p.task=o.task AND o.batch_id IS NOT NULL AND p.batch_id=o.batch_id
                                         AND p.seq_idx < o.seq_idx AND p.state IN ('approval','ready','started')
                                   )
                               )
                           )
                         ORDER BY o.sequence LIMIT 1
                     ) RETURNING id,task,action",
                    params![shell_available],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, action_at(r, 2)?)),
                )
                .optional()
                .db()?;
            let Some((op_id, task, action)) = claimed else {
                return Ok(None);
            };
            let activated_skills = if matches!(action["op"].as_str(), Some("read_skill" | "run_skill_script")) {
                extensions::grants(db,&task)?
            } else { Vec::new() };
            Ok(Some(ToolJob { op_id, task, action, activated_skills }))
        })
    }

    #[cfg(test)]
    pub fn claim_tool(&mut self) -> Result<Option<(String, Value)>> {
        Ok(self.claim_tool_job()?.map(|j| (j.task, j.action)))
    }

    #[cfg(test)]
    pub fn tool_result(&mut self, task: &str, result: std::result::Result<&str, &str>) -> Result<()> {
        let op_id: String = self
            .db
            .query_row(
                "SELECT id FROM operations WHERE task=?1 AND state='started' ORDER BY rowid LIMIT 1",
                [task],
                |r| r.get(0),
            )
            .optional()
            .db()?
            .ok_or("task has no started tool")?;
        self.tool_result_op(&op_id, result)
    }

    pub fn mark_mcp_unknown(&mut self, op_id: &str) -> Result<()> {
        self.transaction(|db| {
            let task: String = db.query_row(
                "UPDATE operations SET state='unknown',reserved=0,ok=NULL,result='MCP call lost its reply; outcome unknown' WHERE id=?1 AND state='started' AND json_extract(action,'$.op')='mcp_call' RETURNING task",
                [op_id], |r| r.get(0),
            ).db()?;
            if let Some(root) = tree::work_root(db, &task)? {
                tree::lost_operation(db, &root, &task)
            } else {
                stop_chain(db, &task, "unknown", "MCP call lost its reply; outcome unknown")
            }
        })
    }

    pub fn tool_result_op(&mut self, op_id: &str, result: std::result::Result<&str, &str>) -> Result<()> {
        self.transaction(|db| {
            let (ok, text) = match result {
                Ok(text) => (true, text),
                Err(error) => (false, error),
            };
            let (task, action, batch_id): (String, Value, Option<String>) = db
                .query_row(
                    "UPDATE operations SET state='done',reserved=0,ok=?2,result=?3 WHERE id=?1 AND state='started' RETURNING task,action,batch_id",
                    params![op_id, ok, text],
                    |r| Ok((r.get(0)?, action_at(r, 1)?, r.get(2)?)),
                )
                .optional()
                .db()?
                .ok_or("operation is not active")?;
            if action["op"] == "verify" {
                if let Some(root) = tree::work_root(db, &task)? {
                    tree::finish_check(db, &root, ok, text)
                } else {
                    finish_check(db, &task, ok, text)
                }
            } else if let Some(bid) = batch_id {
                refresh_batch_or_queue(db, &task, &bid)
            } else {
                queue(db, &task, json!({"task":task,"tool":action["op"],"ok":ok,"result":text}))
            }
        })
    }

    pub fn discard_late_tool_op(&mut self, op_id: &str) -> Result<bool> {
        self.transaction(|db| {
            let stale: bool = db
                .query_row(
                    "SELECT CASE WHEN EXISTS(SELECT 1 FROM operations WHERE id=?1) THEN
                        EXISTS(SELECT 1 FROM operations o JOIN tasks t ON t.id=o.task
                               WHERE o.id=?1 AND (o.state<>'started' OR t.status IN ('cancelled','failed','unknown')))
                     ELSE 1 END",
                    [op_id],
                    |r| r.get(0),
                )
                .db()?;
            if stale {
                db.execute("UPDATE operations SET reserved=0 WHERE id=?1 AND state='unknown'", [op_id]).db()?;
            }
            Ok(stale)
        })
    }

    pub fn cancel(&mut self, task: &str) -> Result<()> {
        self.transaction(|db| {
            if let Some(root) = tree::work_root(db,task)? {
                return tree::cancel(db,&root,task);
            }
            let descendants = {
                let mut q = db.prepare("WITH RECURSIVE subtree(id) AS (SELECT id FROM tasks WHERE id=?1
                    UNION ALL SELECT t.id FROM tasks t JOIN subtree s ON t.parent=s.id)
                    SELECT id FROM subtree WHERE id IN (SELECT id FROM tasks WHERE status IN ('queued','running','waiting','approval'))").db()?;
                let ids = q.query_map([task],|r|r.get::<_,String>(0)).db()?;
                ids.collect::<rusqlite::Result<Vec<_>>>().db()?
            };
            if descendants.is_empty() { return Err("task does not exist or is already terminal".into()); }
            let mut uncertain = false;
            for child in descendants {
                let started = db.execute("UPDATE operations SET state='unknown' WHERE task=?1 AND state='started'",[&child]).db()? > 0;
                uncertain |= started;
                db.execute("UPDATE operations SET state='cancelled' WHERE task=?1 AND state IN ('approval','ready')",[&child]).db()?;
                let (status,reason) = if started { ("unknown","cancelled after tool start; outcome unknown") } else { ("cancelled","cancelled by user") };
                // Do not release an in-flight model here. Its stale completion cannot authorize work.
                db.execute("UPDATE tasks SET status=?2,result=?3 WHERE id=?1",params![child,status,reason]).db()?;
            }
            let (status,reason) = if uncertain { ("unknown","cancelled after tool start; outcome unknown") } else { ("cancelled","cancelled by user") };
            stop_chain(db,task,status,reason)
        })
    }

    pub fn delete(&mut self, task_id: &str) -> Result<String> {
        self.transaction(|db| {
            let root: String = db
                .query_row("SELECT root FROM tasks WHERE id=?1", [task_id], |r| r.get(0))
                .optional()
                .db()?
                .ok_or_else(|| format!("unknown task: {task_id}"))?;
            let in_flight: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM tasks WHERE root=?1 AND model_reserved=1)
                        OR EXISTS(SELECT 1 FROM operations o JOIN tasks t ON t.id=o.task WHERE t.root=?1 AND o.reserved=1)
                        OR EXISTS(SELECT 1 FROM tree_runs WHERE root=?1 AND phase='reporting')",
                    [&root],
                    |r| r.get(0),
                )
                .db()?;
            if in_flight {
                return Err(
                    "cannot delete session while work is in flight; cancel it first and wait for the current operation to settle"
                        .into(),
                );
            }
            let internal_agents: Vec<String> = {
                let mut q = db
                    .prepare(
                        "SELECT DISTINCT t.agent FROM tasks t JOIN agents a ON a.name=t.agent WHERE t.root=?1 AND a.internal=1",
                    )
                    .db()?;
                let rows = q.query_map([&root], |r| r.get::<_, String>(0)).db()?;
                rows.collect::<rusqlite::Result<_>>().db()?
            };
            db.execute("DELETE FROM clarifications WHERE root=?1", [&root]).db()?;
            db.execute("DELETE FROM steerings WHERE root=?1", [&root]).db()?;
            db.execute("DELETE FROM whiteboard_mentions WHERE root=?1", [&root]).db()?;
            db.execute("DELETE FROM whiteboard_entries WHERE root=?1", [&root]).db()?;
            db.execute("DELETE FROM tree_rounds WHERE root=?1", [&root]).db()?;
            db.execute("DELETE FROM root_model_settings WHERE root=?1", [&root]).db()?;
            db.execute("DELETE FROM tree_runs WHERE root=?1", [&root]).db()?;
            db.execute("DELETE FROM root_policies WHERE root=?1", [&root]).db()?;
            db.execute("DELETE FROM node_messages WHERE task IN (SELECT id FROM tasks WHERE root=?1)", [&root]).db()?;
            db.execute("DELETE FROM operations WHERE task IN (SELECT id FROM tasks WHERE root=?1)", [&root]).db()?;
            db.execute("UPDATE tasks SET parent=NULL WHERE root=?1", [&root]).db()?;
            db.execute("DELETE FROM tasks WHERE root=?1 AND id<>?1", [&root]).db()?;
            db.execute("DELETE FROM tasks WHERE id=?1", [&root]).db()?;
            for agent in internal_agents {
                db.execute("DELETE FROM messages WHERE agent=?1", [&agent]).db()?;
                db.execute("DELETE FROM agents WHERE name=?1 AND internal=1", [&agent]).db()?;
            }
            Ok(root)
        })
    }

    #[cfg(test)]
    pub fn release_cancelled(&mut self, task: &str) -> Result<()> {
        self.transaction(|db| release_reservations(db, task))
    }

    pub fn whiteboard(&mut self, task_or_root: &str) -> Result<Value> {
        let root: String = self
            .db
            .query_row("SELECT root FROM tasks WHERE id=?1", [task_or_root], |r| r.get(0))
            .optional()
            .db()?
            .ok_or_else(|| format!("unknown task: {task_or_root}"))?;
        let round = self
            .db
            .query_row("SELECT round FROM tree_runs WHERE root=?1", [&root], |r| r.get(0))
            .optional()
            .db()?
            .ok_or("legacy tasks do not have a collaborative whiteboard")?;
        let (seq, entries) = tree::whiteboard_entries(&self.db, &root, None, None, None)?;
        let recipients = board_mentions::recipients(&self.db, &root, round, None)?;
        Ok(json!({"root": root, "seq": seq, "entries": entries, "recipients": recipients}))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn user_wb_write(
        &mut self,
        task_or_root: &str,
        key: &str,
        mode: &str,
        kind: Option<&str>,
        content: Option<&str>,
        expected_version: Option<i64>,
        mentions: &Value,
    ) -> Result<Value> {
        self.transaction(|db| {
            let root: String = db
                .query_row("SELECT root FROM tasks WHERE id=?1", [task_or_root], |r| r.get(0))
                .optional()
                .db()?
                .ok_or_else(|| format!("unknown task: {task_or_root}"))?;
            let round: Option<i64> =
                db.query_row("SELECT round FROM tree_runs WHERE root=?1", [&root], |r| r.get(0)).optional().db()?;
            let Some(round) = round else {
                return Err("legacy tasks do not have a collaborative whiteboard".into());
            };
            let mut receipt =
                tree::wb_write_entry(db, &root, round, None, "user", key, mode, kind, content, expected_version)?;
            if receipt["ok"] == true {
                board_mentions::publish(db, &root, round, None, "user", mentions, &mut receipt)?;
                let deleted = if mode == "delete" {
                    receipt["key"].as_str().map(|k| vec![k.to_owned()]).unwrap_or_default()
                } else {
                    Vec::new()
                };
                tree::wake_wb_waiters_with(db, &root, &deleted)?;
            }
            Ok(receipt)
        })
    }

    pub fn apply_observation_masking(&mut self, task: &str) -> Result<bool> {
        self.transaction(|db| {
            if tree::report_root(db, task)?.is_some() {
                return Ok(false);
            }
            let row: Option<(String, bool)> = db
                .query_row(
                    "SELECT agent, EXISTS(SELECT 1 FROM tree_runs WHERE tree_runs.root=tasks.root)
                     FROM tasks WHERE id=?1 AND status='running' AND model_reserved=1",
                    [task],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .db()?;
            let Some((agent, is_tree)) = row else {
                return Ok(false);
            };
            let (table, column, owner) =
                if is_tree { ("node_messages", "task", task) } else { ("messages", "agent", agent.as_str()) };
            let rows: Vec<(i64, String, String)> = {
                let mut q = db
                    .prepare(&format!("SELECT rowid,role,content FROM {table} WHERE {column}=?1 ORDER BY rowid"))
                    .db()?;
                let mapped = q.query_map([owner], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).db()?;
                mapped.collect::<rusqlite::Result<Vec<_>>>().db()?
            };
            let end = rows.len().saturating_sub(8);
            if end <= 2 {
                return Ok(false);
            }
            let mut masked = 0usize;
            for idx in 2..end {
                let (rowid, ref role, ref content) = rows[idx];
                if role != "user" {
                    continue;
                }
                let asst = (rows[idx - 1].1 == "assistant").then_some(rows[idx - 1].2.as_str());
                if let Some(updated) = mask_tool_result_message(content, asst) {
                    db.execute(
                        &format!("UPDATE {table} SET content=?3 WHERE {column}=?1 AND rowid=?2"),
                        params![owner, rowid, updated],
                    )
                    .db()?;
                    masked += 1;
                }
            }
            if masked == 0 {
                return Ok(false);
            }
            db.execute("UPDATE compactions SET valid=0 WHERE is_tree=?1 AND owner=?2", params![is_tree, owner]).db()?;
            db.execute(
                "UPDATE tasks SET model_reserved=0, status='queued', last_input_tokens=0, last_history_bytes=0 WHERE id=?1",
                [task],
            )
            .db()?;
            Ok(true)
        })
    }

    pub fn steer(&mut self, task_or_root: &str, text: &str) -> Result<Value> {
        nonempty(text, "steering text")?;
        self.transaction(|db| {
            let root: String = db
                .query_row("SELECT root FROM tasks WHERE id=?1", [task_or_root], |r| r.get(0))
                .optional()
                .db()?
                .ok_or_else(|| format!("unknown task: {task_or_root}"))?;
            let row: Option<(String, Option<String>)> = db
                .query_row("SELECT phase,question FROM tree_runs WHERE root=?1", [&root], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()
                .db()?;
            let Some((phase, question)) = row else {
                return Err("legacy tasks do not support mid-turn steering".into());
            };
            if phase == "complete" {
                return Err("session has already settled; send follow-up input to continue instead".into());
            }
            if question.is_some() {
                return Err("session is waiting for clarification; use answer instead".into());
            }
            let target_task = (task_or_root != root).then_some(task_or_root);
            db.execute(
                "INSERT INTO steerings(id,root,task,text,created_at) VALUES (?1,?2,?3,?4,?5)",
                params![id(), root, target_task, text.trim(), unix_secs_now()],
            )
            .db()?;
            Ok(json!({"ok":true,"root":root,"task":task_or_root}))
        })
    }

    pub fn prepare_compaction(&mut self, task: &str) -> Result<Option<CompactionJob>> {
        self.transaction(|db| {
            if tree::report_root(db, task)?.is_some() {
                return Ok(None);
            }
            let row: Option<(String, String, bool)> = db
                .query_row(
                    "SELECT root,agent,EXISTS(SELECT 1 FROM tree_runs WHERE tree_runs.root=tasks.root)
                     FROM tasks WHERE id=?1 AND status='running' AND model_reserved=1",
                    [task],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .db()?;
            let Some((root, agent, is_tree)) = row else {
                return Ok(None);
            };
            prepare_compaction_job(db, task, &root, agent, is_tree, true)
        })
    }
}

/// A tool result message: either a single tool result or one multi-result batch result block.
fn is_tool_result_message(message: &Value) -> bool {
    if message["role"] != "user" {
        return false;
    }
    message["content"]
        .as_str()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .is_some_and(|v| v.get("batch_results").is_some() || v.get("tool").is_some())
}

fn splits_tool_turn(history: &[Value], boundary: usize) -> bool {
    if boundary == 0 || boundary == history.len() {
        return false;
    }
    let (left, right) = (&history[boundary - 1], &history[boundary]);
    (left["role"] == "assistant" && right["role"] == "user")
        || (is_tool_result_message(left) && is_tool_result_message(right))
}

// Node and legacy histories share this selection: role/content shape is identical for both tables.
fn compute_compaction_slice(history: &[Value]) -> Option<(usize, usize, usize)> {
    let len = history.len();
    if len < 4 {
        return None;
    }
    let mut head_keep = 2usize.min(len.saturating_sub(2));
    while head_keep > 0 && splits_tool_turn(history, head_keep) {
        head_keep -= 1;
    }
    let mut mid_end = len.saturating_sub(if len >= 10 { 6 } else { 2.min(len.saturating_sub(head_keep + 2)) });
    // A pending assistant request may acquire a result while the summary is being generated.
    if history[len - 1]["role"] == "assistant" {
        mid_end = mid_end.min(len - 1);
    }
    while mid_end > head_keep && mid_end < len && splits_tool_turn(history, mid_end) {
        mid_end += 1;
    }
    if mid_end <= head_keep + 1 {
        return None;
    }
    Some((head_keep, len - mid_end, mid_end))
}

fn prepare_compaction_job(
    db: &Connection,
    task: &str,
    root: &str,
    agent: String,
    is_tree: bool,
    automatic: bool,
) -> Result<Option<CompactionJob>> {
    let (table, column, owner) =
        if is_tree { ("node_messages", "task", task) } else { ("messages", "agent", agent.as_str()) };
    let mut q = db.prepare(&format!("SELECT rowid,role,content FROM {table} WHERE {column}=?1 ORDER BY rowid")).db()?;
    let mut rows = q.query([owner]).db()?;
    let mut ids = Vec::new();
    let mut history = Vec::new();
    while let Some(row) = rows.next().db()? {
        ids.push(row.get::<_, i64>(0).db()?);
        history.push(json!({"role":row.get::<_,String>(1).db()?, "content":row.get::<_,String>(2).db()?}));
    }
    let Some((start, _, end)) = compute_compaction_slice(&history) else { return Ok(None) };
    let snapshot = CompactionSnapshot {
        token: id(),
        start_rowid: ids[start],
        end_rowid: ids[end - 1],
        dropped: end - start,
        automatic,
    };
    db.execute(
        "INSERT OR REPLACE INTO compactions(task,token,owner,is_tree,round,stopped,tree_stopped)
         SELECT t.id,?2,?3,?4,g.round,CASE WHEN t.status IN ('failed','cancelled','unknown') THEN t.status END,
                CASE WHEN g.outcome IN ('failed','cancelled','unknown') THEN g.outcome END
         FROM tasks t LEFT JOIN tree_runs g ON g.root=t.root WHERE t.id=?1",
        params![task, snapshot.token, owner, is_tree],
    )
    .db()?;
    Ok(Some(CompactionJob {
        task: task.to_owned(),
        agent,
        middle: history.drain(start..end).collect(),
        snapshot,
        settings: root_model_settings(db, root)?,
    }))
}

impl Store {
    pub fn prepare_manual_compaction(&mut self, task_or_root: &str) -> Result<CompactionJob> {
        self.transaction(|db| {
            let root: String = db
                .query_row("SELECT root FROM tasks WHERE id=?1", [task_or_root], |r| r.get(0))
                .optional()
                .db()?
                .ok_or_else(|| format!("unknown task: {task_or_root}"))?;
            let tree_info: Option<(String, Option<String>)> = db
                .query_row("SELECT phase,continuation_node FROM tree_runs WHERE root=?1", [&root], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()
                .db()?;
            let target = match &tree_info {
                Some((phase, cont)) => {
                    if phase == "reporting" {
                        return Err("cannot compact while reporter is running".into());
                    }
                    if task_or_root == root && phase == "complete" {
                        cont.clone().unwrap_or_else(|| task_or_root.to_owned())
                    } else {
                        task_or_root.to_owned()
                    }
                }
                None => task_or_root.to_owned(),
            };
            let (agent, model_busy): (String, bool) = db
                .query_row("SELECT agent,model_reserved FROM tasks WHERE id=?1", [&target], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .db()?;
            let op_busy: bool = db
                .query_row("SELECT EXISTS(SELECT 1 FROM operations WHERE task=?1 AND reserved=1)", [&target], |r| {
                    r.get(0)
                })
                .db()?;
            if model_busy || op_busy {
                return Err("cannot compact while a turn or tool operation is in flight".into());
            }
            let is_tree = tree_info.is_some();
            let job = prepare_compaction_job(db, &target, &root, agent, is_tree, false)?
                .ok_or("conversation history is too short to compact yet")?;
            db.execute("UPDATE tasks SET model_reserved=1 WHERE id=?1", [&target]).db()?;
            Ok(job)
        })
    }

    /// False means the completion was superseded or cancelled. Only the owning token may
    /// rewrite its range, release its reservation, or requeue an automatic turn.
    pub fn apply_compaction(&mut self, task: &str, snapshot: &CompactionSnapshot, summary: &str) -> Result<bool> {
        self.transaction(|db| {
            let row: Option<(String, bool, bool, bool)> = db
                .query_row(
                    "SELECT c.owner,c.is_tree,t.status='running',c.valid AND c.round IS g.round
                        AND c.stopped IS CASE WHEN t.status IN ('failed','cancelled','unknown') THEN t.status END
                        AND c.tree_stopped IS CASE WHEN g.outcome IN ('failed','cancelled','unknown') THEN g.outcome END
                     FROM compactions c JOIN tasks t ON t.id=c.task LEFT JOIN tree_runs g ON g.root=t.root
                     WHERE c.task=?1 AND c.token=?2 AND t.model_reserved=1",
                    params![task, snapshot.token],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .db()?;
            let Some((owner, is_tree, running, valid)) = row else { return Ok(false) };
            let apply = valid && running == snapshot.automatic;
            if apply {
                let (table, column) = if is_tree { ("node_messages", "task") } else { ("messages", "agent") };
                let checkpoint = json!({
                    "compacted_history": true,
                    "dropped_messages": snapshot.dropped,
                    "summary": summary,
                });
                db.execute(
                    &format!("UPDATE {table} SET role='user',content=?3,meta=NULL WHERE {column}=?1 AND rowid=?2"),
                    params![owner, snapshot.start_rowid, checkpoint.to_string()],
                )
                .db()?;
                db.execute(
                    &format!("DELETE FROM {table} WHERE {column}=?1 AND rowid>?2 AND rowid<=?3"),
                    params![owner, snapshot.start_rowid, snapshot.end_rowid],
                )
                .db()?;
                // Legacy tasks sharing an agent can hold snapshots of the same history.
                db.execute("UPDATE compactions SET valid=0 WHERE is_tree=?1 AND owner=?2", params![is_tree, owner])
                    .db()?;
                db.execute("UPDATE tasks SET last_input_tokens=0,last_history_bytes=0 WHERE id=?1", [task]).db()?;
            }
            db.execute(
                "UPDATE tasks SET model_reserved=0,
                    status=CASE WHEN ?2 AND status='running' THEN 'queued' ELSE status END WHERE id=?1",
                params![task, snapshot.automatic],
            )
            .db()?;
            Ok(apply)
        })
    }

    pub fn recover(&mut self) -> Result<()> {
        self.transaction(|db| {
            // Reserved turns are already charged. A repeated model request gets a new charge.
            db.execute("UPDATE tasks SET status='queued',wb_wait_key=NULL,wb_wait_seq=NULL WHERE status='running'", [])
                .db()?;
            db.execute("UPDATE tasks SET model_reserved=0 WHERE model_reserved=1", []).db()?;
            db.execute("UPDATE operations SET reserved=0 WHERE reserved=1", []).db()?;
            let lost = {
                let mut q =
                    db.prepare("UPDATE operations SET state='unknown' WHERE state='started' RETURNING task").db()?;
                let rows = q.query_map([], |r| r.get::<_, String>(0)).db()?;
                rows.collect::<rusqlite::Result<Vec<_>>>().db()?
            };
            let mut seen_lost = HashSet::new();
            for task in lost {
                if !seen_lost.insert(task.clone()) {
                    continue;
                }
                if let Some(root) = tree::work_root(db, &task)? {
                    tree::lost_operation(db, &root, &task)?;
                } else {
                    stop_chain(db, &task, "unknown", "tool was started without a durable result; outcome unknown")?;
                }
            }
            // Older stores may already have marked an interrupted worker terminal without fencing
            // the unstarted rows its batch left behind.
            db.execute(
                "UPDATE operations SET state='cancelled',reserved=0,
                    result=coalesce(result,'not started: operation no longer belongs to an active stage or check')
                 WHERE state IN ('approval','ready')
                   AND NOT EXISTS (SELECT 1 FROM eligible_operations e WHERE e.id=operations.id)",
                [],
            )
            .db()?;
            let active_roots: Vec<String> = {
                let mut q = db.prepare("SELECT root FROM tree_runs WHERE phase='work'").db()?;
                let rows = q.query_map([], |r| r.get::<_, String>(0)).db()?;
                rows.collect::<rusqlite::Result<_>>().db()?
            };
            for root in active_roots {
                tree::wake_wb_waiters(db, &root)?;
            }
            tree::recover_reports(db)
        })
    }
}

fn is_read_only_local_tool(op: &str) -> bool {
    matches!(
        op,
        "read_file" | "list_dir" | "grep_files" | "read_skill" | "mcp_list" | "mcp_resources" | "mcp_read_resource"
    )
}

fn is_local_tool_op(op: &str) -> bool {
    is_read_only_local_tool(op)
        || matches!(op, "edit_lines" | "edit_file" | "apply_patch" | "shell" | "mcp_call" | "run_skill_script")
}

fn validate_local_tool(action: &Value) -> Result<()> {
    match field(action, "op")? {
        "read_file" => {
            nonempty(field(action, "path")?, "path")?;
        }
        "list_dir" => {
            if let Some(p) = action.get("path").filter(|v| !v.is_null()) {
                nonempty(p.as_str().ok_or("expected string field path")?, "path")?;
            }
        }
        "grep_files" => {
            nonempty(field(action, "pattern")?, "pattern")?;
        }
        "edit_lines" => {
            nonempty(field(action, "path")?, "path")?;
            let edits = action.get("edits").and_then(Value::as_array).ok_or("edit_lines requires edits array")?;
            if edits.is_empty() || edits.len() > 64 {
                return Err("edit_lines requires 1 to 64 edits".into());
            }
            for item in edits {
                let mode = item.get("mode").and_then(Value::as_str).ok_or("edit_lines entry requires mode")?;
                if !matches!(mode, "replace" | "insert_after" | "insert_before" | "delete") {
                    return Err(format!("invalid edit_lines mode {mode:?}"));
                }
                nonempty(
                    item.get("start").and_then(Value::as_str).ok_or("edit_lines entry requires start anchor")?,
                    "start",
                )?;
                if let Some(end_v) = item.get("end").filter(|v| !v.is_null()) {
                    nonempty(end_v.as_str().ok_or("edit_lines end must be string")?, "end")?;
                }
                if mode != "delete" {
                    item.get("content")
                        .and_then(Value::as_str)
                        .ok_or_else(|| format!("edit_lines {mode} requires content string"))?;
                }
            }
        }
        "edit_file" => {
            nonempty(field(action, "path")?, "path")?;
            field(action, "old")?;
            field(action, "new")?;
        }
        "apply_patch" => {
            nonempty(field(action, "patch")?, "patch")?;
        }
        "shell" => {
            nonempty(field(action, "command")?, "command")?;
        }
        "read_skill" | "run_skill_script" => {
            nonempty(field(action, "name")?, "name")?;
            if action["op"] == "run_skill_script" {
                let path = field(action, "path")?;
                if !path.starts_with("scripts/") || path.split('/').any(|p| matches!(p, "" | "." | "..")) {
                    return Err("expected a file under scripts/".into());
                }
                if let Some(args) = action.get("args").filter(|v| !v.is_null()) {
                    let args = args.as_array().ok_or("args must be an array of strings")?;
                    if args.iter().any(|v| !v.is_string()) {
                        return Err("expected string script arguments".into());
                    }
                }
            } else if !action["path"].is_null() {
                nonempty(field(action, "path")?, "path")?;
            }
        }
        "mcp_resources" | "mcp_read_resource" => {
            nonempty(field(action, "server")?, "server")?;
            if action["op"] == "mcp_read_resource" {
                nonempty(field(action, "uri")?, "uri")?;
            }
            if !action["templates"].is_null() && !action["templates"].is_boolean() {
                return Err("expected boolean templates flag".into());
            }
        }
        "mcp_list" => {
            if let Some(s) = action.get("server").filter(|v| !v.is_null()) {
                nonempty(s.as_str().ok_or("expected string field server")?, "server")?;
            }
        }
        "mcp_call" => {
            nonempty(field(action, "server")?, "server")?;
            nonempty(field(action, "tool")?, "tool")?;
            if !action["arguments"].is_null() && !action["arguments"].is_object() {
                return Err("expected MCP arguments object".into());
            }
        }
        _ => return Err("not a model-requestable local tool".into()),
    }
    Ok(())
}

fn validate_update_plan(action: &Value) -> Result<Value> {
    let items = action.get("plan").and_then(Value::as_array).ok_or("update_plan requires plan array")?;
    if items.is_empty() || items.len() > 32 {
        return Err("update_plan requires 1 to 32 steps".into());
    }
    let mut in_progress = 0usize;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let step = nonempty(item.get("step").and_then(Value::as_str).ok_or("plan step must be string")?, "plan step")?;
        let status = item.get("status").and_then(Value::as_str).ok_or("plan status must be string")?;
        if !matches!(status, "pending" | "in_progress" | "completed") {
            return Err("plan step status must be pending, in_progress, or completed".into());
        }
        if status == "in_progress" {
            in_progress += 1;
            if in_progress > 1 {
                return Err("update_plan allows at most one in_progress step".into());
            }
        }
        out.push(json!({"step": step, "status": status}));
    }
    Ok(Value::Array(out))
}

fn refresh_batch_or_queue(db: &Connection, task: &str, batch_id: &str) -> Result<()> {
    let (approval_cnt, active_cnt): (i64, i64) = db
        .query_row(
            "SELECT
                COALESCE(SUM(CASE WHEN state='approval' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN state IN ('approval','ready','started') THEN 1 ELSE 0 END), 0)
             FROM operations WHERE task=?1 AND batch_id=?2",
            params![task, batch_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .db()?;
    if approval_cnt > 0 {
        db.execute("UPDATE tasks SET status='approval' WHERE id=?1", [task]).db()?;
        return Ok(());
    }
    if active_cnt > 0 {
        db.execute("UPDATE tasks SET status='waiting' WHERE id=?1", [task]).db()?;
        return Ok(());
    }
    let mut q = db
        .prepare("SELECT action,state,ok,result FROM operations WHERE task=?1 AND batch_id=?2 ORDER BY seq_idx,rowid")
        .db()?;
    let rows = q
        .query_map(params![task, batch_id], |r| {
            Ok((action_at(r, 0)?, r.get::<_, String>(1)?, r.get::<_, Option<bool>>(2)?, r.get::<_, Option<String>>(3)?))
        })
        .db()?;
    let mut results = Vec::new();
    for row in rows {
        let (action, state, ok, res) = row.db()?;
        let item = if state == "denied" {
            json!({
                "task": task,
                "tool": action["op"],
                "ok": false,
                "result": res.unwrap_or_else(|| "tool denied by user".into())
            })
        } else {
            json!({
                "task": task,
                "tool": action["op"],
                "ok": ok.unwrap_or(false),
                "result": res.unwrap_or_default()
            })
        };
        results.push(item);
    }
    queue(db, task, json!({"batch_results": results}))
}

fn release_reservations(db: &Connection, task: &str) -> Result<()> {
    db.execute("UPDATE tasks SET model_reserved=0 WHERE id=?1 AND status IN ('failed','cancelled','unknown')", [task])
        .db()?;
    db.execute("UPDATE operations SET reserved=0 WHERE task=?1 AND state='unknown'", [task]).db()?;
    Ok(())
}

fn stop_work(db: &Connection, task: &str, status: &str, reason: &str) -> Result<()> {
    if let Some(root) = tree::work_root(db, task)? {
        db.execute(
            "UPDATE tasks SET status=?2,result=?3,wb_wait_key=NULL,wb_wait_seq=NULL WHERE id=?1",
            params![task, status, reason],
        )
        .db()?;
        tree::advance(db, &root)
    } else {
        stop_chain(db, task, status, reason)
    }
}

const TASK_VIEW: &str = "SELECT t.id,t.root,t.parent,t.agent,
    CASE WHEN t.id<>g.root OR g.root IS NULL THEN t.status WHEN g.phase='complete' THEN g.outcome
         WHEN g.question IS NOT NULL THEN 'input' WHEN COALESCE(g.active_root,g.root)=g.root AND at.status IN ('queued','running','approval','waiting') THEN at.status ELSE 'waiting' END,
    substr(CAST(CASE WHEN t.id=g.root THEN g.result ELSE t.result END AS BLOB),1,65537),
    substr(CAST(CASE WHEN t.id=g.root THEN COALESCE((SELECT tr.prompt FROM tree_rounds tr WHERE tr.root=t.root AND tr.round=1), t.prompt) ELSE t.prompt END AS BLOB),1,65537),
    substr(CAST(CASE WHEN g.root IS NOT NULL AND t.id=g.root THEN at.check_command ELSE t.check_command END AS BLOB),1,4097),
    substr(CAST(CASE WHEN g.root IS NOT NULL AND t.id=g.root THEN at.proposal ELSE t.proposal END AS BLOB),1,4097),
    CASE WHEN octet_length(o.action)>4096 AND NOT (?1 AND o.state='approval') THEN json_object('op',json_extract(o.action,'$.op'),'preview',substr(o.action,1,512),'truncated',json('true')) ELSE o.action END,
    CASE WHEN o.state='approval' THEN o.id END,o.state,
    CASE WHEN g.root IS NOT NULL THEN g.round_turns_used ELSE r.turns_used END,
    NULL,p.policy,
    CASE WHEN g.root IS NULL THEN 'legacy' WHEN t.kind='summarizer' THEN 'summarizer' WHEN t.id=g.root THEN 'root' WHEN a.internal=1 THEN 'repair' ELSE 'node' END,
    CASE WHEN t.id=g.root AND g.question IS NOT NULL THEN 'input' WHEN g.root IS NOT NULL AND t.id=g.root THEN at.status ELSE t.status END,
    substr(CAST(CASE WHEN t.id=g.root THEN g.question END AS BLOB),1,4097),
    substr(CAST(CASE WHEN t.id=g.root AND at.status='failed' THEN at.result END AS BLOB),1,4097),
    CASE WHEN g.root IS NOT NULL THEN g.round ELSE 1 END,
    CASE WHEN t.id=g.root THEN g.active_root END,
    CASE WHEN t.id=g.root THEN g.continuation_node END,
    CASE WHEN t.id=g.root AND cn.id IS NOT NULL THEN CASE WHEN cn.kind='summarizer' THEN 'summarizer' ELSE cn.agent END END,
    CASE WHEN t.id=g.root AND cn.id IS NOT NULL THEN CASE WHEN cn.kind='summarizer' THEN 'summarizer' ELSE 'leaf' END END
    FROM tasks t JOIN tasks r ON r.id=t.root JOIN agents a ON a.name=t.agent JOIN root_policies p ON p.root=r.id
    LEFT JOIN tree_runs g ON g.root=t.root
    LEFT JOIN tasks at ON at.id=g.active_root
    LEFT JOIN tasks cn ON cn.id=g.continuation_node
    LEFT JOIN operations o ON o.id = (
        SELECT o2.id FROM operations o2
        WHERE (
            (o2.task=t.id AND o2.round=t.round)
            OR (g.root IS NOT NULL AND t.id=g.root AND COALESCE(g.active_root,g.root)<>g.root
                AND o2.task=g.active_root AND o2.round=g.round AND json_extract(o2.action,'$.op')='verify')
        ) AND o2.state IN ('approval','ready','started','unknown')
        ORDER BY CASE o2.state WHEN 'approval' THEN 0 WHEN 'unknown' THEN 1 WHEN 'started' THEN 2 ELSE 3 END, o2.seq_idx, o2.rowid
        LIMIT 1
    )";

fn action_at(row: &Row<'_>, col: usize) -> rusqlite::Result<Value> {
    let serialized: Option<String> = row.get(col)?;
    serialized
        .map(|s| {
            serde_json::from_str(&s)
                .map_err(|e| rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Text, Box::new(e)))
        })
        .unwrap_or(Ok(Value::Null))
}

fn project_text(value: &mut Value, r: &Row<'_>, col: usize, key: &str, cap: usize) -> rusqlite::Result<()> {
    let raw: Option<Vec<u8>> = r.get(col)?;
    if raw.as_ref().is_some_and(|b| b.len() > cap) {
        value[format!("{key}_truncated")] = json!(true);
        value["status_truncated"] = json!(true);
    }
    value[key] = json!(raw.map(|b| preview(&b, cap)));
    Ok(())
}

// Status lists query one extra row, newest first, and present retained rows in chronological order.
fn status_list(task: &mut Value, key: &str, mut rows: Vec<Value>) {
    let omitted = rows.len() > STATUS_EVIDENCE_LIMIT as usize;
    if omitted {
        rows.pop();
    }
    if omitted || rows.iter().any(|r| r["status_truncated"] == true) {
        task[format!("{key}_truncated")] = json!(true);
        task["status_truncated"] = json!(true);
    }
    rows.reverse();
    task[key] = Value::Array(rows);
}

fn task_view(r: &Row<'_>) -> rusqlite::Result<Value> {
    let text = |n| r.get::<_, Option<String>>(n);
    let mut value = json!({"id":text(0)?,"root":text(1)?,"parent":text(2)?,"agent":text(3)?,"status":text(4)?,
        "action":action_at(r,9)?,
        "approval_id":text(10)?,"tool_state":text(11)?,"turns_used":r.get::<_,u32>(12)?,"turn_budget":r.get::<_,Option<u32>>(13)?,
        "policy":text(14)?,"kind":text(15)?,"stage_status":text(16)?,
        "round":r.get::<_,u32>(19)?,"active_root":text(20)?,"continuation_node":text(21)?,
        "continuation_agent":text(22)?,"continuation_kind":text(23)?});
    for (col, key, cap) in [
        (5, "result", 65536),
        (6, "prompt", 65536),
        (7, "check", 4096),
        (8, "proposal", 4096),
        (17, "question", 4096),
        (18, "stage_error", 4096),
    ] {
        project_text(&mut value, r, col, key, cap)?;
    }
    if value["action"]["truncated"] == true {
        value["status_truncated"] = json!(true);
        value["action_truncated"] = json!(true);
    }
    Ok(value)
}

const APPROVAL_PAGE_ROWS: usize = 32;
// Leave room for a full 2 MiB action, its envelope and the rest of the status frame.
const APPROVAL_PAGE_BYTES: usize = 3 * 1024 * 1024;

fn pending_approvals(db: &Connection, id: &str, root: bool, after: i64) -> Result<(Vec<Value>, Option<i64>)> {
    // Page on operations, not tasks: multiple pending batch members can share a task.
    // Select sizes first so neither SQLite's sort nor a lookahead needs to return action bodies.
    let mut q = db
        .prepare(
            "SELECT o.rowid,o.task,o.id,octet_length(o.action) FROM operations o JOIN tasks t ON t.id=o.task
             WHERE o.rowid>?1 AND o.state='approval' AND (o.task=?2 OR
                 (?3 AND t.root=?2 AND t.status IN ('queued','running','waiting','approval')))
             ORDER BY o.rowid LIMIT ?4",
        )
        .db()?;
    let mut rows = q.query(params![after, id, root, APPROVAL_PAGE_ROWS as i64 + 1]).db()?;
    let mut fetch = db.prepare("SELECT action FROM operations WHERE rowid=?1").db()?;
    let mut page = Vec::new();
    let mut bytes = 2; // array delimiters
    let mut last = None;
    while let Some(r) = rows.next().db()? {
        if page.len() == APPROVAL_PAGE_ROWS {
            return Ok((page, last));
        }
        let mut row =
            json!({"task": r.get::<_, String>(1).db()?, "approval_id": r.get::<_, String>(2).db()?, "action": null});
        // Actions are stored as compact JSON. Replace the null placeholder and count the comma.
        bytes += row.to_string().len() - 4 + r.get::<_, u32>(3).db()? as usize + usize::from(!page.is_empty());
        if bytes > APPROVAL_PAGE_BYTES {
            if page.is_empty() {
                return Err("pending approval exceeds status page size".into());
            }
            return Ok((page, last));
        }
        let rowid: i64 = r.get(0).db()?;
        row["action"] = fetch.query_row([rowid], |r| action_at(r, 0)).db()?;
        page.push(row);
        last = Some(rowid);
    }
    Ok((page, None))
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
