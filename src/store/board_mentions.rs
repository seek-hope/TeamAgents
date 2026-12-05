//! Durable notifications for explicit whiteboard mentions. Resolve names at write time.
use super::{json, node_message, node_message_with_meta, params, preview, Connection, Db, Result, Value};
use std::collections::{HashMap, HashSet};

pub(super) const MIGRATE: &str = "
CREATE TABLE whiteboard_mentions (
    root TEXT NOT NULL REFERENCES tree_runs(root), round INTEGER NOT NULL,
    task TEXT NOT NULL REFERENCES tasks(id), seq INTEGER NOT NULL,
    key TEXT NOT NULL, version INTEGER, sender_task TEXT, sender_name TEXT NOT NULL,
    history_rowid INTEGER,
    PRIMARY KEY(root,round,task,seq)
) WITHOUT ROWID;
CREATE VIEW whiteboard_mention_targets AS
SELECT t.root,t.round,t.id,t.agent,t.status,t.wb_wait_seq,t.rowid AS task_order
FROM tasks t JOIN tree_runs g ON g.root=t.root AND g.round=t.round
WHERE g.phase='work' AND t.status IN ('queued','running','waiting','approval')
  AND (t.kind IS NULL OR t.id=coalesce(g.active_root,g.root))
  AND NOT EXISTS (SELECT 1 FROM tasks c WHERE c.parent=t.id AND c.round=t.round);
CREATE TRIGGER whiteboard_mention_answer AFTER INSERT ON node_messages WHEN NEW.role='assistant'
BEGIN
    DELETE FROM whiteboard_mentions WHERE (root,round,task)=(SELECT root,round,id FROM tasks WHERE id=NEW.task)
        AND history_rowid IS NOT NULL;
END;
CREATE TRIGGER whiteboard_mention_retire AFTER UPDATE OF status,round ON tasks
WHEN NEW.round<>OLD.round OR NEW.status IN ('done','failed','cancelled','unknown')
BEGIN
    DELETE FROM whiteboard_mentions WHERE root=OLD.root AND round=OLD.round AND task=OLD.id;
END;
";

struct Target {
    task: String,
    name: String,
    mention: String,
    status: String,
}

fn targets(db: &Connection, root: &str, round: i64, sender: Option<&str>) -> Result<Vec<Target>> {
    let mut q = db
        .prepare(
            "SELECT t.id,t.agent,t.status,
                EXISTS(SELECT 1 FROM tasks s WHERE s.root=t.root AND s.round=t.round AND s.agent=t.agent AND s.id<>t.id)
             FROM whiteboard_mention_targets t WHERE t.root=?1 AND t.round=?2 AND t.id IS NOT ?3 ORDER BY t.task_order",
        )
        .db()?;
    let rows = q
        .query_map(params![root, round, sender], |r| {
            let task: String = r.get(0)?;
            let name: String = r.get(1)?;
            let reused: bool = r.get(3)?;
            // Reserve @all and the task-ID namespace. Reused names (including a closed stage)
            // also require task IDs so a previously advertised handle cannot address a replacement.
            let use_id = reused
                || name == "all"
                || name.is_empty()
                || name.starts_with('@')
                || name.chars().any(|c| c.is_whitespace() || c.is_control())
                || uuid::Uuid::try_parse(&name).is_ok();
            let mention = format!("@{}", if use_id { &task } else { &name });
            Ok(Target { task, name, mention, status: r.get(2)? })
        })
        .db()?;
    rows.collect::<rusqlite::Result<_>>().db()
}

pub(super) fn recipients(db: &Connection, root: &str, round: i64, sender: Option<&str>) -> Result<Value> {
    Ok(Value::Array(
        targets(db, root, round, sender)?
            .into_iter()
            .map(|t| json!({"task":t.task,"name":t.name,"mention":t.mention,"status":t.status}))
            .collect(),
    ))
}

pub(super) fn publish(
    db: &Connection,
    root: &str,
    round: i64,
    sender: Option<&str>,
    sender_name: &str,
    mentions: &Value,
    reply: &mut Value,
) -> Result<()> {
    if mentions.is_null() || reply["ok"] != true {
        return Ok(());
    }
    let items = mentions.as_array().ok_or("mentions must be an array of @handles")?;
    if items.is_empty() {
        reply["mention_count"] = json!(0);
        return Ok(());
    }
    let candidates = targets(db, root, round, sender)?;
    let mut handles = HashMap::new();
    for target in &candidates {
        handles.insert(target.mention.clone(), target.task.as_str());
        handles.insert(format!("@{}", target.task), target.task.as_str());
    }
    let mut all = false;
    let mut selected = HashSet::new();
    for item in items {
        let handle = item.as_str().ok_or("mentions must contain @handles")?;
        if handle == "@all" {
            all = true;
        } else {
            let task = handles.get(handle).ok_or("unavailable mention target; use a handle from wb_read recipients")?;
            selected.insert(*task);
        }
    }
    if all {
        selected.extend(candidates.iter().map(|t| t.task.as_str()));
    }
    let seq = reply["seq"].as_i64().ok_or("missing whiteboard write sequence")?;
    let key = reply["key"].as_str().ok_or("missing whiteboard write key")?;
    let version = reply["entry"]["version"].as_i64().or_else(|| reply["version"].as_i64());
    let sender_name = preview(sender_name.as_bytes(), 128);
    let mut insert = db
        .prepare(
            "INSERT INTO whiteboard_mentions(root,round,task,seq,key,version,sender_task,sender_name)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(root,round,task,seq) DO NOTHING",
        )
        .db()?;
    for task in &selected {
        insert.execute(params![root, round, task, seq, key, version, sender, sender_name]).db()?;
    }
    reply["mention_count"] = json!(selected.len());
    Ok(())
}

/// Also run when a turn enters wb_wait: a notification may have arrived during that turn.
pub(super) fn wake_waiters(db: &Connection, root: &str, round: i64) -> Result<()> {
    let mut q = db
        .prepare(
            "UPDATE tasks SET status='queued',wb_wait_key=NULL,wb_wait_seq=NULL WHERE id IN (
                SELECT t.id FROM whiteboard_mention_targets t WHERE t.root=?1 AND t.round=?2
                AND t.status='waiting' AND t.wb_wait_seq IS NOT NULL AND EXISTS (
                    SELECT 1 FROM whiteboard_mentions m WHERE m.root=t.root AND m.round=t.round AND m.task=t.id))
             RETURNING id",
        )
        .db()?;
    let rows = q.query_map(params![root, round], |r| r.get::<_, String>(0)).db()?;
    for task in rows {
        node_message(db, &task.db()?, "user", r#"{"whiteboard":true,"woke":"mention"}"#)?;
    }
    Ok(())
}

// One packet per claim, with bounded metadata and no copy of arbitrary board content.
const PER_TURN: usize = 8;
const HISTORY_META: &str = r#"{"whiteboard_delivery":true}"#;

pub(super) fn deliver(db: &Connection, root: &str, task: &str, round: i64) -> Result<()> {
    let mut q = db
        .prepare(
            "SELECT m.seq,m.key,m.version,m.sender_task,m.sender_name,h.rowid IS NOT NULL
             FROM whiteboard_mentions m JOIN whiteboard_mention_targets t
                ON (t.root,t.round,t.id)=(m.root,m.round,m.task)
             LEFT JOIN node_messages h ON h.rowid=m.history_rowid AND h.task=m.task AND h.meta=?4
             WHERE m.root=?1 AND m.round=?2 AND m.task=?3 AND t.status IN ('queued','running')
             ORDER BY m.seq LIMIT ?5",
        )
        .db()?;
    let mut rows = q.query(params![root, round, task, HISTORY_META, PER_TURN as i64 + 1]).db()?;
    let mut entries = Vec::new();
    let mut seqs = Vec::new();
    let mut more = false;
    for i in 0..=PER_TURN {
        let Some(row) = rows.next().db()? else { break };
        if i == PER_TURN {
            more = true;
            break;
        }
        if row.get::<_, bool>(5).db()? {
            continue; // Retried claim already has this notice in its history.
        }
        let seq: i64 = row.get(0).db()?;
        seqs.push(seq);
        entries.push(json!({"seq":seq,"key":row.get::<_,String>(1).db()?,"version":row.get::<_,Option<i64>>(2).db()?,
            "sender_task":row.get::<_,Option<String>>(3).db()?,"sender":row.get::<_,String>(4).db()?}));
    }
    if entries.is_empty() {
        return Ok(());
    }
    let packet =
        json!({"recipient_task":task,"round":round,"whiteboard_mentions":entries,"untrusted":true,"more_pending":more});
    node_message_with_meta(db, task, "user", &packet.to_string(), Some(&json!({"whiteboard_delivery":true})))?;
    let history_rowid = db.last_insert_rowid();
    let mut mark = db
        .prepare("UPDATE whiteboard_mentions SET history_rowid=?5 WHERE root=?1 AND round=?2 AND task=?3 AND seq=?4")
        .db()?;
    for seq in seqs {
        mark.execute(params![root, round, task, seq, history_rowid]).db()?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "board_mentions_tests.rs"]
mod tests;
