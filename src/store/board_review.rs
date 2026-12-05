//! Publisher reviews run inside the same single-writer transaction as the explicit board action.
use super::{Connection, Db, Result};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use uuid::Uuid;

pub(super) const MIGRATE: &str = "
ALTER TABLE whiteboard_entries ADD COLUMN publisher_task TEXT;
ALTER TABLE whiteboard_entries ADD COLUMN freshness TEXT NOT NULL DEFAULT 'up-to-date' CHECK(freshness IN ('up-to-date','outdated'));
ALTER TABLE whiteboard_entries ADD COLUMN outdated_visit TEXT;
ALTER TABLE whiteboard_entries ADD COLUMN outdated_streak INTEGER GENERATED ALWAYS AS (outdated_visit IS NOT NULL) VIRTUAL;
UPDATE whiteboard_entries SET publisher_task=author_task;
CREATE INDEX wb_publisher ON whiteboard_entries(root,publisher_task,key);
CREATE TABLE wb_review_visits (
    root TEXT NOT NULL REFERENCES tree_runs(root) ON DELETE CASCADE,
    task TEXT NOT NULL,
    round INTEGER NOT NULL,
    token TEXT NOT NULL UNIQUE,
    PRIMARY KEY(root,task)
);
CREATE TABLE wb_review_items (
    visit TEXT NOT NULL REFERENCES wb_review_visits(token) ON DELETE CASCADE,
    key TEXT NOT NULL,
    version INTEGER NOT NULL,
    entry_seq INTEGER NOT NULL,
    judgment TEXT,
    result TEXT,
    PRIMARY KEY(visit,key)
);
CREATE INDEX wb_review_pending ON wb_review_items(visit,key) WHERE result IS NULL;
";

const MAX_KEY_BYTES: usize = 128;
const PAGE: usize = 32;
const PREVIEW_BYTES: usize = 256;

fn board_seq(db: &Connection, root: &str) -> Result<i64> {
    db.query_row("SELECT wb_seq FROM tree_runs WHERE root=?1", [root], |r| r.get(0)).db()
}

fn advance(db: &Connection, root: &str) -> Result<i64> {
    db.query_row("UPDATE tree_runs SET wb_seq=wb_seq+1 WHERE root=?1 RETURNING wb_seq", [root], |r| r.get(0)).db()
}

fn start(db: &Connection, root: &str, task: &str, round: i64, confirmed: Option<&str>) -> Result<String> {
    // A judgment from before the immediately preceding visit is no longer consecutive.
    // Expire its streak, retaining the publisher's last explicit freshness label. The
    // whole expiration is one board update, even when several entries were omitted.
    let changed = db
        .execute(
            "UPDATE whiteboard_entries SET outdated_visit=NULL, version=version+1, updated_at=unixepoch(),
             seq=(SELECT wb_seq+1 FROM tree_runs WHERE root=?1)
         WHERE root=?1 AND publisher_task=?2 AND outdated_visit IS NOT NULL
             AND outdated_visit IS NOT (SELECT token FROM wb_review_visits WHERE root=?1 AND task=?2)",
            params![root, task],
        )
        .db()?;
    if changed > 0 {
        advance(db, root)?;
    }
    // Only the current visit is actionable. Cascading its old snapshot bounds storage
    // and makes replacing even an unfinished visit immediately revoke its token.
    db.execute("DELETE FROM wb_review_visits WHERE root=?1 AND task=?2", params![root, task]).db()?;
    let token = Uuid::new_v4().to_string();
    db.execute(
        "INSERT INTO wb_review_visits(root,task,round,token) VALUES(?1,?2,?3,?4)",
        params![root, task, round, token],
    )
    .db()?;
    db.execute(
        "INSERT INTO wb_review_items(visit,key,version,entry_seq)
         SELECT ?3,key,version,seq FROM whiteboard_entries WHERE root=?1 AND publisher_task=?2 AND key IS NOT ?4",
        params![root, task, token, confirmed],
    )
    .db()?;
    Ok(token)
}

struct Vote<'a> {
    key: &'a str,
    version: i64,
    freshness: &'a str,
}

impl<'a> Vote<'a> {
    fn parse(item: &'a Value) -> Result<Self> {
        let key =
            item["key"].as_str().filter(|s| !s.is_empty() && s.len() <= MAX_KEY_BYTES).ok_or("invalid review key")?;
        let version = item["version"].as_i64().filter(|v| *v > 0).ok_or("review version must be a positive integer")?;
        let freshness = item["freshness"]
            .as_str()
            .filter(|s| matches!(*s, "up-to-date" | "outdated"))
            .ok_or("review freshness must be up-to-date or outdated")?;
        Ok(Self { key, version, freshness })
    }

    fn receipt(&self, result: &str, replayed: bool) -> Value {
        json!({"key":self.key,"version":self.version,"freshness":self.freshness,"result":result,"replayed":replayed})
    }
}

fn apply_vote(db: &Connection, root: &str, task: &str, token: &str, vote: Vote<'_>) -> Result<Value> {
    // seq distinguishes a deleted/recreated key even if both incarnations are v1.
    // The writer transaction holds from these comparisons through mutation + receipt.
    let entry = db
        .query_row(
            "SELECT i.judgment,i.result,e.freshness,e.outdated_streak FROM wb_review_items i
         LEFT JOIN whiteboard_entries e ON e.root=?1 AND e.publisher_task=?2 AND e.key=i.key
             AND e.seq=i.entry_seq AND e.version=i.version
         WHERE i.visit=?3 AND i.key=?4 AND i.version=?5",
            params![root, task, token, vote.key, vote.version],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ))
            },
        )
        .optional()
        .db()?;
    let Some((prior, result, freshness, streak)) = entry else { return Ok(vote.receipt("conflict", false)) };
    if let Some(result) = result {
        return Ok(if prior.as_deref() == Some(vote.freshness) {
            vote.receipt(&result, true)
        } else {
            vote.receipt("conflict", false)
        });
    }
    let result = match freshness {
        None => "conflict",
        Some(_) if vote.freshness == "outdated" && streak == Some(1) => {
            advance(db, root)?;
            db.execute("DELETE FROM whiteboard_entries WHERE root=?1 AND key=?2", params![root, vote.key]).db()?;
            "deleted"
        }
        Some(current) => {
            if current != vote.freshness || (vote.freshness == "outdated" && streak == Some(0)) {
                let seq = advance(db, root)?;
                db.execute(
                    "UPDATE whiteboard_entries SET freshness=?3, outdated_visit=?4, version=version+1, seq=?5, updated_at=unixepoch()
                     WHERE root=?1 AND key=?2",
                    params![root, vote.key, vote.freshness, (vote.freshness == "outdated").then_some(token), seq],
                ).db()?;
            }
            "applied"
        }
    };
    db.execute(
        "UPDATE wb_review_items SET judgment=?3,result=?4 WHERE visit=?1 AND key=?2",
        params![token, vote.key, vote.freshness, result],
    )
    .db()?;
    Ok(vote.receipt(result, false))
}

fn checklist(db: &Connection, root: &str, task: &str, token: &str, after: &str) -> Result<Value> {
    // Retire rows superseded between pages, so neither remaining nor the preview
    // describes a replacement as part of the original snapshot.
    db.execute(
        "UPDATE wb_review_items AS i SET result='conflict' WHERE visit=?3 AND result IS NULL AND NOT EXISTS
            (SELECT 1 FROM whiteboard_entries e WHERE e.root=?1 AND e.publisher_task=?2 AND e.key=i.key
                 AND e.seq=i.entry_seq AND e.version=i.version)",
        params![root, task, token],
    )
    .db()?;
    let remaining: i64 = db
        .query_row("SELECT count(*) FROM wb_review_items WHERE visit=?1 AND result IS NULL", [token], |r| r.get(0))
        .db()?;
    let mut q = db
        .prepare(
            "SELECT i.key,i.version,e.freshness,e.outdated_streak,e.kind,e.status,substr(CAST(e.content AS BLOB),1,?4)
         FROM wb_review_items i JOIN whiteboard_entries e ON e.root=?1 AND e.key=i.key
         WHERE i.visit=?2 AND i.result IS NULL AND i.key>?3 ORDER BY i.key LIMIT ?5",
        )
        .db()?;
    let mut items = q
        .query_map(params![root, token, after, PREVIEW_BYTES as i64 + 1, PAGE as i64 + 1], |r| {
            let raw: Vec<u8> = r.get(6)?;
            let truncated = raw.len() > PREVIEW_BYTES;
            let preview = super::utf8_prefix(&raw[..raw.len().min(PREVIEW_BYTES)]);
            Ok(json!({"key":r.get::<_, String>(0)?,"version":r.get::<_, i64>(1)?,"freshness":r.get::<_, String>(2)?,
                  "outdated_streak":r.get::<_, i64>(3)?,"kind":r.get::<_, String>(4)?,"status":r.get::<_, String>(5)?,
                  "content_preview":preview,"content_truncated":truncated}))
        })
        .db()?
        .collect::<rusqlite::Result<Vec<_>>>()
        .db()?;
    let next = if items.len() > PAGE {
        items.pop();
        items.last().map(|v| &v["key"])
    } else {
        None
    };
    Ok(json!({"visit":token,"remaining":remaining,"items":items,"next_after":next}))
}

/// Called once for a successful model board action. Never call for passive projections,
/// user operations, wait/wake, or failed writes. A token submission continues its visit.
pub(super) fn visit(
    db: &Connection,
    root: &str,
    task: &str,
    round: i64,
    action: &Value,
    reply: &mut Value,
) -> Result<()> {
    let op = action["op"].as_str();
    if !matches!(op, Some("wb_read" | "wb_write")) || reply["ok"] == false || reply["conflict"] == true {
        return Ok(());
    }
    let before = board_seq(db, root)?;
    let mut receipts = Vec::new();
    let after = action
        .get("review_after")
        .map(|v| v.as_str().filter(|s| s.len() <= MAX_KEY_BYTES).ok_or("invalid review_after"))
        .transpose()?;
    let token = match (action.get("review_visit"), action.get("reviews")) {
        (None, None) if after.is_none() => {
            let confirmed = (op == Some("wb_write") && reply["entry"]["version"] == 1)
                .then(|| reply["entry"]["key"].as_str())
                .flatten();
            start(db, root, task, round, confirmed)?
        }
        (Some(token), Some(batch)) if op == Some("wb_read") => {
            let token =
                token.as_str().filter(|s| !s.is_empty() && s.len() <= MAX_KEY_BYTES).ok_or("invalid review_visit")?;
            let batch = batch
                .as_array()
                .filter(|a| a.len() <= PAGE)
                .ok_or("reviews must be an array of at most 32 judgments")?;
            let votes = batch.iter().map(Vote::parse).collect::<Result<Vec<_>>>()?;
            let valid: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM wb_review_visits WHERE root=?1 AND task=?2 AND round=?3 AND token=?4)",
                    params![root, task, round, token],
                    |r| r.get(0),
                )
                .db()?;
            if !valid {
                reply["review"] = json!({"visit":token,"stale_visit":true,"remaining":null,"items":[],"next_after":null,"receipts":[],"board_seq":before});
                return Ok(());
            }
            for vote in votes {
                receipts.push(apply_vote(db, root, task, token, vote)?);
            }
            token.to_owned()
        }
        _ => return Err("review_visit and reviews must be supplied together on wb_read".into()),
    };
    let mut review = checklist(db, root, task, &token, after.unwrap_or(""))?;
    review["board_seq"] = json!(board_seq(db, root)?);
    review["receipts"] = json!(receipts);
    reply["review"] = review;
    Ok(())
}

#[cfg(test)]
#[path = "board_review_tests.rs"]
mod tests;
