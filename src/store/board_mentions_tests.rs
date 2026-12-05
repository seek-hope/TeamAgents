use super::*;
use crate::store::{id, ModelSettings, Store, Turn};
use std::{fs, path::PathBuf};

struct Session(PathBuf);

impl Session {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("teamagents-mentions-{}", id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn open(&self) -> Store {
        Store::open(&self.0.join("store.db")).unwrap()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn claim(s: &mut Store) -> Turn {
    s.claim().unwrap().unwrap()
}

fn packets(turn: &Turn) -> Vec<Value> {
    turn.messages
        .iter()
        .filter_map(|m| serde_json::from_str::<Value>(m["content"].as_str()?).ok())
        .filter(|v| v["whiteboard_mentions"].is_array())
        .collect()
}

fn pending(db: &Connection, task: &str) -> i64 {
    db.query_row("SELECT count(*) FROM whiteboard_mentions WHERE task=?1", [task], |r| r.get(0)).unwrap()
}

#[test]
fn publish_wakes_only_board_waits_and_defers_review_until_approval() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit_with_policy("default", "collaborate", None, true).unwrap();
    claim(&mut s);
    let children: Vec<_> =
        ["writer", "reader", "all", "under review"].iter().map(|name| json!({"agent":name,"text":"work"})).collect();
    s.apply(&root, &json!({"op":"handoff","text":"brief","children":children})).unwrap();
    let writer = claim(&mut s).task;
    let reader = claim(&mut s).task;
    let late = claim(&mut s).task;
    let review = claim(&mut s).task;
    s.apply(&reader, &json!({"op":"wb_wait","key":"different-prefix"})).unwrap();
    s.request_tool(&review, &json!({"op":"shell","command":"true"})).unwrap();
    let approval = s.task(&review).unwrap()["approval_id"].as_str().unwrap().to_owned();

    let directory = recipients(s.conn(), &root, 1, Some(&writer)).unwrap();
    assert_eq!(directory.as_array().unwrap().len(), 3);
    assert_eq!(directory[0]["mention"], "@reader");
    assert_eq!(directory[1]["mention"], format!("@{late}"));
    assert_eq!(directory[2]["mention"], format!("@{review}"));
    assert_eq!(directory[2]["status"], "approval");

    let write = json!({"op":"wb_write","key":"contract:api","content":"contract body","mentions":["@reader","@all",format!("@{reader}")]});
    s.apply(&writer, &write).unwrap();
    let writer_turn = claim(&mut s);
    assert_eq!(writer_turn.task, writer);
    assert!(writer_turn.messages.iter().any(|m| m["content"].as_str().unwrap().contains(r#""mention_count":3"#)));
    assert_eq!(pending(s.conn(), &root), 0);
    assert_eq!(pending(s.conn(), &writer), 0);
    for target in [&reader, &late, &review] {
        assert_eq!(pending(s.conn(), target), 1);
    }
    assert!(s.claim_tool().unwrap().is_none());
    assert_eq!(s.task(&review).unwrap()["approval_id"], approval);
    // This turn began before publication. Its later wait must notice the pending mention, too.
    s.apply(&late, &json!({"op":"wb_wait","key":"unrelated"})).unwrap();
    for target in [&reader, &late] {
        let turn = claim(&mut s);
        assert_eq!(&turn.task, target);
        let delivered = packets(&turn);
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0]["untrusted"], true);
        assert_eq!(
            delivered[0]["whiteboard_mentions"],
            json!([{"seq":1,"key":"contract:api","version":1,"sender_task":writer,"sender":"writer"}])
        );
        assert!(turn.messages.iter().any(|m| m["content"].as_str().unwrap().contains(r#""woke":"mention"#)));
    }
    assert!(s.claim().unwrap().is_none());
    s.approve(&approval, false).unwrap();
    let resumed = claim(&mut s);
    assert_eq!(resumed.task, review);
    assert_eq!(packets(&resumed).len(), 1);
}

#[test]
fn explicit_targets_validate_atomically_and_never_cross_stages_or_rounds() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit("default", "work").unwrap();
    let other = s.submit("default", "separate work").unwrap();
    claim(&mut s);
    s.apply(&root, &json!({"op":"handoff","children":[{"agent":"same","text":"work"}],"text":"forward"})).unwrap();
    assert_eq!(claim(&mut s).task, other);
    let stage = claim(&mut s).task;
    assert_eq!(recipients(s.conn(), &root, 1, None).unwrap()[0]["task"], stage);
    for invalid in [json!("@all"), json!(["@same", format!("@{other}")]), json!(["@default"]), json!([1])] {
        assert!(s.user_wb_write(&root, "k", "set", None, Some("body"), None, &invalid).is_err());
        assert_eq!(s.whiteboard(&root).unwrap()["seq"], 0);
        assert_eq!(pending(s.conn(), &stage), 0);
    }
    s.user_wb_write(&root, "k", "set", None, Some("@same is plain text"), None, &Value::Null).unwrap();
    assert_eq!(pending(s.conn(), &stage), 0);
    s.user_wb_write(&root, "k", "delete", None, None, None, &json!(["@same"])).unwrap();
    assert_eq!(pending(s.conn(), &stage), 1);
    s.apply(&stage, &json!({"op":"finish","text":"done"})).unwrap();
    assert_eq!(recipients(s.conn(), &root, 1, None).unwrap(), json!([]));
    // The sole leaf keeps its task ID when promoted. A prior-round pending delivery cannot follow it.
    s.continue_tree(&root, "again", None, false, &ModelSettings::default()).unwrap();
    let next = claim(&mut s);
    assert_eq!(next.task, stage);
    assert!(packets(&next).is_empty());
    assert_eq!(pending(s.conn(), &other), 0);
    s.apply(&stage, &json!({"op":"finish","text":"done"})).unwrap();
    s.delete(&root).unwrap();
    assert_eq!(pending(s.conn(), &stage), 0);
}

#[test]
fn stale_handles_cannot_notify_a_replacement_stage_in_the_same_round() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit("default", "coordinate").unwrap();
    claim(&mut s);
    s.apply(&root, &json!({"op":"handoff","text":"brief","children":[{"agent":"reader","text":"read"},{"agent":"peer","text":"work"}]})).unwrap();
    let first = claim(&mut s).task;
    s.user_wb_write(&root, "old", "set", None, Some("data"), None, &json!(["@reader"])).unwrap();
    s.apply(&first, &json!({"op":"finish","text":"done"})).unwrap();
    let replacement = id();
    // Exercise a stored tree with a reused member name. Published notices still identify the original stage.
    s.conn()
        .execute(
            "INSERT INTO tasks(id,root,parent,agent,prompt,status) VALUES (?1,?2,?2,'reader','rejoined','queued')",
            params![replacement, root],
        )
        .unwrap();
    let directory = recipients(s.conn(), &root, 1, None).unwrap();
    let reader = directory.as_array().unwrap().iter().find(|r| r["name"] == "reader").unwrap();
    let handle = format!("@{replacement}");
    assert_eq!(reader["mention"], handle);
    for stale in ["@reader".to_owned(), format!("@{first}")] {
        assert!(s.user_wb_write(&root, "new", "set", None, Some("data"), None, &json!([stale])).is_err());
    }
    assert_eq!(s.whiteboard(&root).unwrap()["seq"], 1);
    s.user_wb_write(&root, "old", "delete", None, None, None, &json!([handle])).unwrap();
    assert_eq!(pending(s.conn(), &replacement), 1);
    claim(&mut s); // peer
    let notices = packets(&claim(&mut s));
    assert_eq!(notices[0]["recipient_task"], replacement);
    assert_eq!(notices[0]["round"], 1);
    assert_eq!(
        notices[0]["whiteboard_mentions"],
        json!([{"seq":2,"key":"old","version":1,"sender":"user","sender_task":null}])
    );
}

#[test]
fn queued_packets_are_bounded_and_survive_compaction_restart_and_retries() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit("default", "work").unwrap();
    for _ in 0..4 {
        node_message(s.conn(), &root, "user", "earlier context").unwrap();
    }
    for i in 0..=PER_TURN {
        s.user_wb_write(&root, &format!("topic-{i}"), "set", None, Some("data"), None, &json!(["@all"])).unwrap();
    }
    let first = packets(&claim(&mut s));
    assert_eq!(first.len(), 1);
    assert_eq!(first[0]["whiteboard_mentions"].as_array().unwrap().len(), PER_TURN);
    assert_eq!(first[0]["more_pending"], true);
    assert_eq!(first[0]["whiteboard_mentions"][0]["sender"], "user");
    assert!(first[0]["whiteboard_mentions"][0]["sender_task"].is_null());
    // An uninterrupted history tail would retain the packet; exercise compaction of the packet itself.
    for _ in 0..8 {
        node_message(s.conn(), &root, "user", "more context").unwrap();
    }
    let job = s.prepare_compaction(&root).unwrap().unwrap();
    assert!(job.middle.iter().any(|m| m["content"].as_str().unwrap().contains("whiteboard_mentions")));
    assert!(s.apply_compaction(&root, &job.snapshot, "a summary without notices").unwrap());
    assert_eq!(packets(&claim(&mut s)), first);
    drop(s);
    let mut s = home.open();
    s.recover().unwrap();
    assert_eq!(packets(&claim(&mut s)), first);
    s.apply(&root, &json!({"op":"members"})).unwrap();
    assert_eq!(pending(s.conn(), &root), 1);
    let next = packets(&claim(&mut s));
    assert_eq!(next.len(), 2);
    assert_eq!(next[1]["whiteboard_mentions"].as_array().unwrap().len(), 1);
    assert_eq!(next[1]["whiteboard_mentions"][0]["seq"], PER_TURN + 1);
    assert_eq!(next[1]["more_pending"], false);
    s.apply(&root, &json!({"op":"finish","text":"done"})).unwrap();
    assert_eq!(pending(s.conn(), &root), 0);
}
