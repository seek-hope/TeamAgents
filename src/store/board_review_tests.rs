use super::*;
use crate::store::{tree, Store};
use std::{fs, path::PathBuf};

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("wb-review-{}", Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn open(&self) -> Store {
        Store::open(&self.0.join("session.db")).unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn act(s: &mut Store, task: &str, a: Value) -> Value {
    assert_eq!(s.claim().unwrap().unwrap().task, task);
    s.apply(task, &a).unwrap();
    let text: String =
        s.db.query_row(
            "SELECT content FROM node_messages WHERE task=?1 AND role='user' ORDER BY rowid DESC LIMIT 1",
            [task],
            |r| r.get(0),
        )
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

fn judge(visit: &Value, freshness: &str) -> Value {
    let item = &visit["review"]["items"][0];
    json!({"op":"wb_read","review_visit":visit["review"]["visit"],"reviews":[{"key":item["key"],"version":item["version"],"freshness":freshness}]})
}

#[test]
fn strict_publisher_visits_survive_reopen_and_only_consecutive_judgments_delete() {
    let home = Home::new();
    let mut s = home.open();
    let root = s.submit("default", "board review").unwrap();
    let first = act(&mut s, &root, json!({"op":"wb_write","key":"topic","content":"original"}));
    assert_eq!(first["review"]["remaining"], 0);
    assert_eq!(first["entry"]["publisher_task"], root);
    let old = act(&mut s, &root, json!({"op":"wb_read","key":"unrelated"}));
    assert_eq!(old["entries"], json!([]));
    assert_eq!(old["review"]["items"][0]["key"], "topic");
    let vote = judge(&old, "outdated");
    let applied = act(&mut s, &root, vote.clone());
    assert_eq!(applied["review"]["receipts"][0]["result"], "applied");
    assert!(applied.get("entries").is_none());
    drop(s);
    let mut s = home.open();
    let replay = act(&mut s, &root, vote.clone());
    assert_eq!(replay["seq"], applied["seq"]);
    assert_eq!(replay["review"]["receipts"][0]["replayed"], true);
    let contrary = act(&mut s, &root, judge(&old, "up-to-date"));
    assert_eq!(contrary["review"]["receipts"][0]["result"], "conflict");
    let gap = act(&mut s, &root, json!({"op":"wb_read"}));
    assert_eq!(gap["entries"][0]["outdated_streak"], 1);
    let skipped = act(&mut s, &root, json!({"op":"wb_read"}));
    assert_eq!(skipped["entries"][0]["outdated_streak"], 0);
    assert_eq!(skipped["entries"][0]["freshness"], "outdated");
    // An old token, an unsuccessful CAS, passive status/digest, user reads/writes,
    // and a wait/wake cannot age the entry or supersede the current visit.
    assert_eq!(act(&mut s, &root, vote)["review"]["stale_visit"], true);
    let cas = act(&mut s, &root, json!({"op":"wb_write","key":"topic","content":"old version","expected_version":1}));
    assert_eq!(cas["conflict"], true);
    assert!(cas.get("review").is_none());
    assert_eq!(s.task(&root).unwrap()["whiteboard"][0]["freshness"], "outdated");
    assert!(tree::whiteboard_digest(&s.db, &root, 0).unwrap().unwrap().1.contains("outdated"));
    s.user_wb_write(&root, "user", "set", None, Some("user note"), None, &Value::Null).unwrap();
    act(&mut s, &root, json!({"op":"wb_wait","key":"missing"}));
    assert_eq!(act(&mut s, &root, judge(&skipped, "outdated"))["review"]["receipts"][0]["result"], "applied");
    let next = act(&mut s, &root, json!({"op":"wb_read"}));
    assert_eq!(next["review"]["remaining"], 1);
    let delete = judge(&next, "outdated");
    let deleted = act(&mut s, &root, delete.clone());
    assert_eq!(deleted["review"]["receipts"][0]["result"], "deleted");
    let again = act(&mut s, &root, delete);
    assert_eq!(again["review"]["receipts"][0]["replayed"], true);
    assert_eq!(again["seq"], deleted["seq"]);
    let board = s.whiteboard(&root).unwrap();
    assert_eq!(board["entries"].as_array().unwrap().len(), 1);
    assert_eq!(board["entries"][0]["key"], "user");
    assert!(board["entries"][0]["publisher_task"].is_null());
    s.cancel(&root).unwrap();
    s.delete(&root).unwrap();
    for table in ["wb_review_items", "wb_review_visits", "whiteboard_entries"] {
        assert_eq!(s.db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }
}

fn write(s: &mut Store, root: &str, task: Option<&str>, key: &str, mode: &str, text: Option<&str>) -> Value {
    s.transaction(|db| tree::wb_write_entry(db, root, 1, task, "same-agent", key, mode, None, text, None)).unwrap()
}

fn review(s: &mut Store, root: &str, task: &str, round: i64, a: &Value) -> Value {
    let mut reply = json!({});
    s.transaction(|db| visit(db, root, task, round, a, &mut reply)).unwrap();
    reply
}

#[test]
fn pending_items_require_same_incarnation_publisher_round_and_snapshot_version() {
    let home = Home::new();
    let mut s = home.open();
    let root = s.submit("default", "identity").unwrap();
    let read = json!({"op":"wb_read"});
    write(&mut s, &root, Some(&root), "k", "append", Some("A"));
    let snapshot = review(&mut s, &root, &root, 1, &read);
    let vote = judge(&snapshot, "outdated");
    assert_eq!(review(&mut s, &root, "other-task", 1, &vote)["review"]["stale_visit"], true);
    assert_eq!(review(&mut s, &root, &root, 2, &vote)["review"]["stale_visit"], true);
    let other_root = s.submit("default", "separate tree").unwrap();
    assert_eq!(review(&mut s, &other_root, &root, 1, &vote)["review"]["stale_visit"], true);
    let deleted = write(&mut s, &root, None, "k", "delete", None);
    assert_eq!(deleted["version"], 1);
    let new = write(&mut s, &root, Some(&root), "k", "set", Some("B"));
    assert_eq!(new["entry"]["version"], snapshot["review"]["items"][0]["version"]);
    assert_eq!(review(&mut s, &root, &root, 1, &vote)["review"]["receipts"][0]["result"], "conflict");
    assert_eq!(s.whiteboard(&root).unwrap()["entries"][0]["freshness"], "up-to-date");
    let snap = review(&mut s, &root, &root, 1, &read);
    let stale = judge(&snap, "outdated");
    let append = write(&mut s, &root, Some("other-task"), "k", "append", Some("more"));
    assert_eq!(append["entry"]["author_task"], "other-task");
    assert_eq!(append["entry"]["publisher_task"], root);
    assert_eq!(review(&mut s, &root, &root, 1, &stale)["review"]["receipts"][0]["result"], "conflict");
    assert_eq!(review(&mut s, &root, "other-task", 1, &read)["review"]["remaining"], 0);
    let snap = review(&mut s, &root, &root, 2, &read);
    assert_eq!(review(&mut s, &root, &root, 1, &stale)["review"]["stale_visit"], true);
    review(&mut s, &root, &root, 2, &judge(&snap, "outdated"));
    let resolved = write(&mut s, &root, None, "k", "resolve", None);
    assert_eq!(resolved["entry"]["status"], "resolved");
    assert_eq!(resolved["entry"]["freshness"], "outdated");
    let snap = review(&mut s, &root, &root, 2, &read);
    review(&mut s, &root, &root, 2, &judge(&snap, "up-to-date"));
    let current = s.whiteboard(&root).unwrap();
    assert_eq!(current["entries"][0]["outdated_streak"], 0);
    assert_eq!(current["entries"][0]["status"], "resolved");
    let snap = review(&mut s, &root, &root, 2, &read);
    review(&mut s, &root, &root, 2, &judge(&snap, "outdated"));
    let resolved = write(&mut s, &root, None, "k", "resolve", Some("final note"));
    assert_eq!(resolved["entry"]["freshness"], "up-to-date");
    assert_eq!(resolved["entry"]["publisher_task"], root);
    let snap = review(&mut s, &root, &root, 2, &read);
    let replace = write(&mut s, &root, None, "k", "set", Some("user took ownership"));
    assert!(replace["entry"]["publisher_task"].is_null());
    assert_eq!(
        review(&mut s, &root, &root, 2, &judge(&snap, "outdated"))["review"]["receipts"][0]["result"],
        "conflict"
    );
}

#[test]
fn bounded_checklist_cursor_and_partial_replays_preserve_unsubmitted_items() {
    let home = Home::new();
    let mut s = home.open();
    let root = s.submit("default", "review pages").unwrap();
    let long = format!("{}😃", "x".repeat(255));
    for i in 0..PAGE + 4 {
        write(&mut s, &root, Some(&root), &format!("key{i:03}"), "set", Some(&long));
    }
    let first = act(&mut s, &root, json!({"op":"wb_read", "prefix":"not-on-board"}));
    let page = &first["review"];
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), PAGE);
    assert_eq!(items[0]["content_preview"].as_str().unwrap().len(), 255);
    assert_eq!(items[0]["content_truncated"], true);
    assert_eq!(page["remaining"], (PAGE + 4) as i64);
    let mut cursor = json!({"op":"wb_read","review_visit":page["visit"],"reviews":[],"review_after":page["next_after"],"key":"key000"});
    let tail = act(&mut s, &root, cursor.clone());
    assert_eq!(tail["entries"][0]["content"], long);
    assert_eq!(tail["review"]["items"].as_array().unwrap().len(), 4);
    assert!(tail["review"]["next_after"].is_null());
    assert_eq!(tail["review"]["remaining"], page["remaining"]);
    cursor.as_object_mut().unwrap().remove("review_after");
    cursor.as_object_mut().unwrap().remove("key");
    cursor["reviews"] = json!(items
        .iter()
        .map(|i| json!({"key":i["key"],"version":i["version"],"freshness":"outdated"}))
        .collect::<Vec<_>>());
    let applied = act(&mut s, &root, cursor.clone());
    assert_eq!(applied["review"]["remaining"], 4);
    assert_eq!(applied["review"]["items"], tail["review"]["items"]);
    assert_eq!(applied["review"]["receipts"].as_array().unwrap().len(), PAGE);
    let replay = act(&mut s, &root, cursor.clone());
    assert_eq!(replay["seq"], applied["seq"]);
    assert!(replay["review"]["receipts"].as_array().unwrap().iter().all(|r| r["replayed"] == true));
    cursor["reviews"].as_array_mut().unwrap().push(json!({"key":"extra","version":1,"freshness":"outdated"}));
    assert!(s.transaction(|db| visit(db, &root, &root, 1, &cursor, &mut json!({}))).is_err());
    assert_eq!(s.whiteboard(&root).unwrap()["seq"], replay["seq"]);
}

#[test]
fn migration_bootstraps_the_recorded_author_without_touching_board_versions() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE tree_runs(root TEXT PRIMARY KEY); CREATE TABLE whiteboard_entries(root TEXT,key TEXT,author_task TEXT,version INTEGER,seq INTEGER); INSERT INTO whiteboard_entries VALUES ('r','old','task-id',7,19),('r','user',NULL,3,20);").unwrap();
    db.execute_batch(MIGRATE).unwrap();
    let rows: i64 = db.query_row("SELECT count(*) FROM whiteboard_entries WHERE publisher_task IS author_task AND freshness='up-to-date' AND outdated_streak=0 AND ((version=7 AND seq=19) OR (version=3 AND seq=20))", [], |r| r.get(0)).unwrap();
    assert_eq!(rows, 2);
}

#[test]
fn expiry_deletion_wakes_wb_waiter_with_deleted_keys() {
    let home = Home::new();
    let mut s = home.open();
    let root = s.submit("default", "board review wake").unwrap();
    assert_eq!(s.claim().unwrap().unwrap().task, root);
    s.apply(
        &root,
        &json!({"op":"handoff","text":"split","children":[{"agent":"owner","text":"publish"},{"agent":"watcher","text":"wait"}]}),
    )
    .unwrap();
    let owner = s.claim().unwrap().unwrap().task;
    let watcher = s.claim().unwrap().unwrap().task;
    s.apply(&owner, &json!({"op":"wb_write","key":"topic","content":"v1"})).unwrap();
    assert_eq!(s.claim().unwrap().unwrap().task, owner);
    // Owner starts visit 1 and marks `topic` outdated once (streak=1).
    let read1 = {
        s.apply(&owner, &json!({"op":"wb_read","key":"other"})).unwrap();
        let raw: String =
            s.db.query_row(
                "SELECT content FROM node_messages WHERE task=?1 AND role='user' ORDER BY rowid DESC LIMIT 1",
                [&owner],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str::<Value>(&raw).unwrap()
    };
    assert_eq!(s.claim().unwrap().unwrap().task, owner);
    s.apply(&owner, &judge(&read1, "outdated")).unwrap();
    // Watcher now waits specifically on `topic`.
    s.apply(&watcher, &json!({"op":"wb_wait","key":"topic"})).unwrap();
    // Owner starts visit 2 and votes `outdated` again -> entry deleted -> wakes watcher with deleted_keys!
    assert_eq!(s.claim().unwrap().unwrap().task, owner);
    let read2 = {
        s.apply(&owner, &json!({"op":"wb_read","key":"other"})).unwrap();
        let raw: String =
            s.db.query_row(
                "SELECT content FROM node_messages WHERE task=?1 AND role='user' ORDER BY rowid DESC LIMIT 1",
                [&owner],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str::<Value>(&raw).unwrap()
    };
    assert_eq!(s.claim().unwrap().unwrap().task, owner);
    s.apply(&owner, &judge(&read2, "outdated")).unwrap();
    // Owner is still running/queued (not finished), so watcher could only wake via expiry deletion.
    let woken = s.claim().unwrap().unwrap();
    let woken_task = if woken.task == owner { s.claim().unwrap().unwrap() } else { woken };
    assert_eq!(woken_task.task, watcher);
    let wake_msg = woken_task
        .messages
        .iter()
        .find_map(|m| {
            m["content"].as_str().and_then(|c| serde_json::from_str::<Value>(c).ok()).filter(|v| v["woke"] == "updated")
        })
        .expect("expected wb_wait wake payload");
    assert_eq!(wake_msg["deleted_keys"], json!(["topic"]));
}
