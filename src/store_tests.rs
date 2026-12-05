use super::*;
use std::{
    fs,
    path::PathBuf,
    sync::{Arc, Barrier},
    thread,
};

struct Session(PathBuf);
impl Session {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("swarm-store-{}", id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn open(&self) -> Store {
        Store::open(&self.0.join("swarm.db")).unwrap()
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Store {
    fn submit_root(
        &mut self,
        agent: &str,
        prompt: &str,
        check: Option<&str>,
        review: bool,
        tree: bool,
    ) -> Result<String> {
        self.create_root(agent, prompt, check, review, tree.then_some(&ModelSettings::default()), None, &[])
    }
}

fn legacy(s: &mut Store, agent: &str, prompt: &str) -> Result<String> {
    s.submit_root(agent, prompt, None, false, false)
}
fn legacy_checked(s: &mut Store, agent: &str, prompt: &str, check: Option<&str>) -> Result<String> {
    s.submit_root(agent, prompt, check, false, false)
}
fn turn(s: &mut Store) -> Turn {
    s.claim().unwrap().unwrap()
}
fn claim(s: &mut Store, task: &str) -> Turn {
    let turn = turn(s);
    assert_eq!(turn.task, task);
    turn
}
fn spawn(s: &mut Store, task: &str, agent: &str) {
    claim(s, task);
    s.apply(task, &json!({"op":"spawn","agent":agent})).unwrap();
}
fn finish(s: &mut Store, task: &str, text: &str) {
    s.apply(task, &json!({"op":"finish","text":text})).unwrap();
}
fn chat(turn: &Turn) -> String {
    turn.messages
        .iter()
        .map(|m| {
            assert!(matches!(m["role"].as_str(), Some("assistant" | "user")));
            m["content"].as_str().unwrap()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn private_histories_persist_and_only_explicit_messages_cross_agents() {
    let home = Session::new();
    let mut s = home.open();
    let root = legacy(&mut s, "default", "private alpha prompt").unwrap();
    spawn(&mut s, &root, "peer");
    claim(&mut s, &root);
    s.apply(&root, &json!({"op":"send","agent":"peer","text":"public question"})).unwrap();
    claim(&mut s, &root);
    s.apply(&root, &json!({"op":"delegate","agent":"peer","text":"delegated scope"})).unwrap();
    drop(s);
    let mut s = home.open();
    s.recover().unwrap();
    let child = turn(&mut s);
    assert_eq!(child.agent, "peer");
    let context = chat(&child);
    assert!(context.contains("public question") && context.contains("delegated scope"));
    assert!(!context.contains("private alpha prompt"));
    let action = json!({"op":"edit_file","path":"file","old":"","new":"private edit body"});
    s.request_tool(&child.task, &action).unwrap();
    assert_eq!(s.claim_tool().unwrap().unwrap(), (child.task.clone(), action));
    s.tool_result(&child.task, Ok("private beta receipt")).unwrap();
    let root_status = s.task(&root).unwrap();
    assert_eq!(root_status["policy"], "auto");
    assert_eq!(root_status["evidence"], json!([]));
    assert_eq!(
        root_status["subtree_receipts"],
        json!([{"id":s.evidence_page(&child.task,None).unwrap()["entries"][0]["op"],"root":root,"round":1,
            "task":child.task,"agent":"peer","op":"edit_file","label":"file","ok":true}])
    );
    assert!(!root_status.to_string().contains("private edit body"));
    assert!(!root_status.to_string().contains("private beta receipt"));
    let child_status = s.task(&child.task).unwrap();
    assert_eq!(child_status["evidence"][0]["result"], "private beta receipt");
    assert!(child_status.get("subtree_receipts").is_none());
    claim(&mut s, &child.task);
    finish(&mut s, &child.task, "published child result");
    let parent = claim(&mut s, &root);
    let context = chat(&parent);
    assert!(context.contains("published child result"));
    assert!(!context.contains("private beta receipt"));
    assert!(!context.contains("subtree_receipts") && !context.contains("private edit body"));
    finish(&mut s, &root, "private alpha result");
    assert_eq!(s.task(&root).unwrap()["verification"], "not_requested");
    let later = legacy(&mut s, "peer", "follow up").unwrap();
    let context = chat(&claim(&mut s, &later));
    assert!(context.contains("private beta receipt") && context.contains("published child result"));
    assert!(!context.contains("private alpha"));
}

#[test]
fn failure_of_a_delegate_propagates_state_not_private_diagnostics() {
    let home = Session::new();
    let mut s = home.open();
    let root = legacy(&mut s, "default", "root").unwrap();
    spawn(&mut s, &root, "peer");
    claim(&mut s, &root);
    s.apply(&root, &json!({"op":"delegate", "agent":"peer", "text":"part"})).unwrap();
    let child = turn(&mut s).task;
    s.fail(&child, "peer private diagnostic").unwrap();
    assert_eq!(s.task(&child).unwrap()["result"], "peer private diagnostic");
    assert_eq!(s.task(&root).unwrap()["status"], "failed");
    let next = legacy(&mut s, "default", "retry another way").unwrap();
    let history = chat(&claim(&mut s, &next));
    assert!(history.contains(&child) && !history.contains("peer private diagnostic"));
}

#[test]
fn legacy_work_has_no_turn_budget_or_member_cap_across_restarts() {
    let home = Session::new();
    let mut s = home.open();
    let root = legacy(&mut s, "default", "root").unwrap();
    spawn(&mut s, &root, "b");
    spawn(&mut s, &root, "c");
    claim(&mut s, &root);
    s.apply(&root, &json!({"op":"delegate","agent":"b","text":"part"})).unwrap();
    let child = turn(&mut s);
    assert!(s.apply(&child.task, &json!({"op":"delegate","agent":"default","text":"cycle"})).is_err());
    s.apply(&child.task, &json!({"op":"delegate","agent":"c","text":"part two"})).unwrap();
    let leaf = turn(&mut s);
    assert_eq!(s.task(&leaf.task).unwrap()["turns_used"], 5);
    assert!(s.task(&leaf.task).unwrap()["turn_budget"].is_null());
    drop(s);
    let mut s = home.open();
    s.recover().unwrap();
    let reclaimed = claim(&mut s, &leaf.task);
    assert_eq!(s.task(&leaf.task).unwrap()["turns_used"], 6);
    assert!(s.task(&leaf.task).unwrap()["turn_budget"].is_null());
    finish(&mut s, &reclaimed.task, "completed after restart");
    assert_eq!(s.task(&leaf.task).unwrap()["status"], "done");
    let resumed_child = claim(&mut s, &child.task);
    finish(&mut s, &resumed_child.task, "child complete");
    let resumed_root = claim(&mut s, &root);
    finish(&mut s, &resumed_root.task, "root complete");
    assert_eq!(s.task(&root).unwrap()["status"], "done");
    assert_eq!(s.task(&root).unwrap()["turns_used"], 8);
    let next = legacy(&mut s, "c", "independent").unwrap();
    claim(&mut s, &next);
    assert_eq!(s.task(&next).unwrap()["turns_used"], 1);
    assert!(s.task(&next).unwrap()["turn_budget"].is_null());
    s.apply(&next, &json!({"op":"spawn","agent":"extra"})).unwrap();
    assert_eq!(s.agents().unwrap().as_array().unwrap().len(), 4);
}

#[test]
fn two_connections_spawn_new_members_concurrently_without_cap() {
    let home = Session::new();
    let mut s = home.open();
    let a = legacy(&mut s, "default", "A").unwrap();
    spawn(&mut s, &a, "b");
    let b = legacy(&mut s, "b", "B").unwrap();
    claim(&mut s, &a);
    claim(&mut s, &b);
    let s2 = home.open();
    let gate = Arc::new(Barrier::new(2));
    let run = |mut s: Store, task: String, name: &'static str, gate: Arc<Barrier>| {
        thread::spawn(move || {
            gate.wait();
            s.apply(&task, &json!({"op":"spawn","agent":name}))
        })
    };
    let x = run(s, a, "third", gate.clone());
    let y = run(s2, b, "another third", gate);
    assert!(x.join().unwrap().is_ok());
    assert!(y.join().unwrap().is_ok());
    assert_eq!(home.open().agents().unwrap().as_array().unwrap().len(), 4);
}

#[test]
fn same_agent_calls_run_concurrently_while_cancelled_calls_stay_fenced() {
    let home = Session::new();
    let mut s = home.open();
    let first = legacy(&mut s, "default", "first").unwrap();
    spawn(&mut s, &first, "other");
    let second = legacy(&mut s, "default", "second").unwrap();
    let parallel = legacy(&mut s, "other", "parallel").unwrap();
    claim(&mut s, &first);
    let mut s2 = home.open();
    claim(&mut s2, &second);
    claim(&mut s2, &parallel);
    s.cancel(&first).unwrap();
    assert!(s.apply(&first, &json!({"op":"send","agent":"other","text":"stale"})).is_err());
    s.release_cancelled(&first).unwrap();
    s.request_tool(&second, &json!({"op":"read_file","path":"f"})).unwrap();
    s.claim_tool().unwrap().unwrap();
    let third = legacy(&mut s, "default", "third").unwrap();
    s.cancel(&second).unwrap();
    assert_eq!(s.task(&second).unwrap()["status"], "unknown");
    claim(&mut s2, &third);
    s.release_cancelled(&second).unwrap();
    assert!(s.tool_result(&second, Ok("stale")).is_err());
    assert_eq!(s.task(&second).unwrap()["tool_state"], "unknown");
}

#[test]
fn approvals_are_one_shot_exact_and_survive_all_pre_start_boundaries() {
    let home = Session::new();
    let mut s = home.open();
    let t = s.submit_root("default", "edit", None, true, false).unwrap();
    claim(&mut s, &t);
    let shell = json!({"op":"shell","command":"first command"});
    s.request_tool(&t, &shell).unwrap();
    assert!(s.claim_tool().unwrap().is_none());
    drop(s);
    let mut s = home.open();
    s.recover().unwrap();
    let task = s.task(&t).unwrap();
    let first = task["approval_id"].as_str().unwrap();
    assert_eq!(task["action"], shell);
    assert!(s.approve(&t, true).is_err());
    s.approve(first, false).unwrap();
    assert!(s.claim_tool().unwrap().is_none());
    assert!(chat(&claim(&mut s, &t)).contains("denied"));
    let edit = json!({"op":"edit_file","path":"new.txt","old":"","new":"some bytes\n"});
    s.request_tool(&t, &edit).unwrap();
    let listed = s.tasks().unwrap();
    let second = listed[0]["approval_id"].as_str().unwrap();
    assert_ne!(first, second);
    assert!(s.approve(first, true).is_err());
    s.approve(second, true).unwrap();
    assert!(s.approve(second, true).is_err());
    drop(s);
    let mut s = home.open();
    s.recover().unwrap();
    assert_eq!(s.claim_tool().unwrap().unwrap(), (t.clone(), edit.clone()));
    assert!(s.claim_tool().unwrap().is_none());
    s.tool_result(&t, Err("conflicting edit")).unwrap();
    assert!(s.tool_result(&t, Ok("not applied")).is_err());
    let task = s.task(&t).unwrap();
    assert_eq!(
        task["evidence"],
        json!([{"id":second,"task":t,"root":t,"round":1,"action":edit,"ok":false,"result":"conflicting edit"}])
    );
    assert!(chat(&claim(&mut s, &t)).contains("conflicting edit"));
}

#[test]
fn uncertain_tool_recovers_once_and_invalidates_all_ancestors() {
    let home = Session::new();
    let mut s = home.open();
    let root = legacy(&mut s, "default", "root").unwrap();
    spawn(&mut s, &root, "peer");
    claim(&mut s, &root);
    s.apply(&root, &json!({"op":"delegate","agent":"peer","text":"child"})).unwrap();
    let child = turn(&mut s).task;
    let cmd = json!({"op":"shell","command":"write something"});
    s.request_tool(&child, &cmd).unwrap();
    let task = s.task(&child).unwrap();
    assert_eq!(task["policy"], "auto");
    assert_eq!(task["tool_state"], "ready");
    assert!(task["approval_id"].is_null());
    assert_eq!(s.claim_tool().unwrap().unwrap(), (child.clone(), cmd.clone()));
    drop(s);
    let mut s = home.open();
    for _ in 0..2 {
        s.recover().unwrap();
        assert!(s.claim_tool().unwrap().is_none());
        assert!(s.claim().unwrap().is_none());
        let leaf = s.task(&child).unwrap();
        assert_eq!(leaf["status"], "unknown");
        assert_eq!(leaf["action"], cmd);
        assert_eq!(leaf["evidence"], json!([]));
        assert_eq!(s.task(&root).unwrap()["status"], "unknown");
    }
}

#[test]
fn recovered_partial_batch_fences_its_worker_and_keeps_siblings_runnable() {
    use crate::model::{ModelAction, ModelOutput};

    let home = Session::new();
    let mut s = home.open();
    let root = s.submit("default", "fan out work").unwrap();
    claim(&mut s, &root);
    handoff(&mut s, &root, &[("alpha", "first part"), ("beta", "second part")]).unwrap();
    let alpha = turn(&mut s);
    let beta = turn(&mut s);

    // Alpha starts only its first read-only job; the second stays ready when the process dies.
    let alpha_batch = ModelOutput {
        actions: vec![
            ModelAction {
                action: json!({"op":"read_file","path":"alpha-one"}),
                call_id: Some("a1".into()),
                fc_id: None,
                raw_arguments: None,
            },
            ModelAction {
                action: json!({"op":"read_file","path":"alpha-two"}),
                call_id: Some("a2".into()),
                fc_id: None,
                raw_arguments: None,
            },
        ],
        commentary: None,
        reasoning_summary: None,
        meta: None,
        usage: None,
    };
    s.apply_model_output(&alpha.task, &alpha_batch).unwrap();
    let started = s.claim_tool_job().unwrap().unwrap();
    assert_eq!(started.task, alpha.task);
    assert_eq!(started.action["path"], "alpha-one");

    // Beta's independent sibling job is still unstarted and must keep working after recovery.
    s.request_tool(&beta.task, &json!({"op":"read_file","path":"beta"})).unwrap();
    drop(s);

    let mut s = home.open();
    s.recover().unwrap();
    assert_eq!(s.task(&alpha.task).unwrap()["status"], "unknown");
    let states: Vec<String> = {
        let mut q = s.db.prepare("SELECT state FROM operations WHERE task=?1 ORDER BY seq_idx,rowid").unwrap();
        q.query_map([&alpha.task], |r| r.get(0)).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap()
    };
    assert_eq!(states, vec!["unknown".to_owned(), "cancelled".to_owned()]);

    let sibling = s.claim_tool_job().unwrap().unwrap();
    assert_eq!(sibling.task, beta.task);
    assert_eq!(sibling.action, json!({"op":"read_file","path":"beta"}));
    s.tool_result_op(&sibling.op_id, Ok("beta bytes")).unwrap();
    // The fenced alpha row is never replayed, so nothing else is claimable.
    assert!(s.claim_tool_job().unwrap().is_none());

    let beta_turn = claim(&mut s, &beta.task);
    finish(&mut s, &beta_turn.task, "beta done");
    let reporter = turn(&mut s);
    let body = packet(&reporter);
    assert_eq!(body["outcome"], "unknown");
    assert!(body["leaf_results"]
        .as_array()
        .unwrap()
        .iter()
        .any(|leaf| leaf["task"] == beta.task && leaf["status"] == "done"));
    finish(&mut s, &reporter.task, "partial report");
    assert!(s.claim_tool_job().unwrap().is_none() && s.claim().unwrap().is_none());
}

#[test]
fn interrupted_review_batch_cannot_be_approved_or_executed() {
    use crate::model::{ModelAction, ModelOutput};

    let home = Session::new();
    let mut s = home.open();
    let root = s.submit_with_policy("default", "reviewed batch", None, true).unwrap();
    claim(&mut s, &root);
    let batch = ModelOutput {
        actions: vec![
            ModelAction {
                action: json!({"op":"shell","command":"first"}),
                call_id: None,
                fc_id: None,
                raw_arguments: None,
            },
            ModelAction {
                action: json!({"op":"shell","command":"second"}),
                call_id: None,
                fc_id: None,
                raw_arguments: None,
            },
        ],
        commentary: None,
        reasoning_summary: None,
        meta: None,
        usage: None,
    };
    s.apply_model_output(&root, &batch).unwrap();
    let first = s.task(&root).unwrap()["approval_id"].as_str().unwrap().to_owned();
    s.approve(&first, true).unwrap();
    let second = s.task(&root).unwrap()["approval_id"].as_str().unwrap().to_owned();
    assert_eq!(s.claim_tool_job().unwrap().unwrap().action, json!({"op":"shell","command":"first"}));
    drop(s);

    // The first job started without a durable result, so the still-pending approval is fenced.
    let mut s = home.open();
    s.recover().unwrap();
    assert!(s.approve(&second, true).is_err());
    assert!(s.claim_tool_job().unwrap().is_none());
    let task = s.task(&root).unwrap();
    assert_eq!(task["status"], "unknown");
    assert_eq!(task["tool_state"], "unknown");
    let states: Vec<String> = {
        let mut q = s.db.prepare("SELECT state FROM operations WHERE task=?1 ORDER BY seq_idx,rowid").unwrap();
        q.query_map([&root], |r| r.get(0)).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap()
    };
    assert_eq!(states, vec!["unknown".to_owned(), "cancelled".to_owned()]);
    assert!(s.claim().unwrap().is_none());
}

#[test]
fn terminal_stage_rejects_stale_ready_rows_but_still_runs_authorized_verify() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit_checked("default", "checked stage", Some("exact check")).unwrap();
    claim(&mut s, &root);

    // Simulate an older store that left an unstarted batch row behind; it precedes the check row.
    s.db.execute(
        "INSERT INTO operations(id,task,action,state,round,batch_id,seq_idx)
         VALUES ('stale-ready',?1,'{\"op\":\"shell\",\"command\":\"touch stale\"}','ready',1,'old-batch',1)",
        [&root],
    )
    .unwrap();
    finish(&mut s, &root, "stage done");
    drop(s);

    let mut s = home.open();
    // The claim predicate alone skips the stale row even before recovery runs.
    let verify = s.claim_tool_job().unwrap().unwrap();
    assert_eq!(verify.task, root);
    assert_eq!(verify.action, json!({"op":"verify","command":"exact check"}));
    s.tool_result_op(&verify.op_id, Ok("passed output")).unwrap();
    assert_eq!(s.task(&root).unwrap()["verification"], "passed");

    // A stale approval on the terminal stage is neither approvable nor executable.
    s.db.execute(
        "INSERT INTO operations(id,task,action,state,round,batch_id,seq_idx)
         VALUES ('stale-approval',?1,'{\"op\":\"shell\",\"command\":\"touch approved\"}','approval',1,'old-batch',2)",
        [&root],
    )
    .unwrap();
    assert!(s.approve("stale-approval", true).is_err());
    assert!(s.claim_tool_job().unwrap().is_none());

    // Recovery fences both leftover rows for good while the legacy verify receipt stays durable.
    s.recover().unwrap();
    let rows: Vec<(String, String, String)> = {
        let mut q =
            s.db.prepare(
                "SELECT id,state,COALESCE(result,'') FROM operations
                 WHERE task=?1 AND state IN ('approval','ready','cancelled') ORDER BY id",
            )
            .unwrap();
        q.query_map([&root], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    assert_eq!(rows.len(), 2);
    for (id, state, result) in rows {
        assert!((id == "stale-ready" || id == "stale-approval") && state == "cancelled", "{id}: {state}");
        assert!(result.contains("not started"), "{id}: {result}");
    }
    assert!(s.approve("stale-approval", true).is_err());
    assert!(s.claim_tool_job().unwrap().is_none());
    assert_eq!(s.task(&root).unwrap()["status"], "done");
}

#[test]
fn only_current_subtree_check_is_claimable_after_continuation_and_restart() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit_checked("default", "first round", Some("old check")).unwrap();
    claim(&mut s, &root);
    handoff(&mut s, &root, &[("leaf", "assignment")]).unwrap();
    let leaf = turn(&mut s).task;
    finish(&mut s, &leaf, "first done");
    let check = s.claim_tool_job().unwrap().unwrap();
    s.tool_result_op(&check.op_id, Ok("passed")).unwrap();
    s.continue_tree(&leaf, "next round", Some("new check"), false, &ModelSettings::default()).unwrap();
    let continued = claim(&mut s, &leaf);
    let receipt = continued
        .messages
        .iter()
        .find_map(|m| serde_json::from_str::<Value>(m["content"].as_str()?).ok()?.get("previous_round_check").cloned())
        .unwrap();
    assert_eq!(receipt["operation_id"], check.op_id);
    assert_eq!(receipt["root"], root);
    assert_eq!(receipt["round"], 1);
    assert_eq!(receipt["ok"], true);
    assert_eq!(receipt["command"], "old check");
    for (id, task, round, command) in [
        ("old-round", &leaf, 1, "new check"),
        ("wrong-owner", &root, 2, "old check"),
        ("wrong-command", &leaf, 2, "old check"),
    ] {
        s.db.execute(
            "INSERT INTO operations(id,task,round,action,state) VALUES (?1,?2,?3,?4,'ready')",
            params![id, task, round, json!({"op":"verify","command":command}).to_string()],
        )
        .unwrap();
    }
    assert!(s.claim_tool_job().unwrap().is_none());
    finish(&mut s, &leaf, "stage done");
    drop(s);
    let mut s = home.open();
    s.recover().unwrap();
    let check = s.claim_tool_job().unwrap().unwrap();
    assert_eq!(check.task, leaf);
    assert_eq!(check.action, json!({"op":"verify","command":"new check"}));
    assert!(!s.discard_late_tool_op(&check.op_id).unwrap());
    s.tool_result_op(&check.op_id, Ok("passed")).unwrap();
    assert_eq!(s.task(&root).unwrap()["verification"], "passed");
    s.db.execute(
        "INSERT INTO operations(id,task,round,action,state) VALUES ('already-settled',?1,2,?2,'ready')",
        params![leaf, check.action.to_string()],
    )
    .unwrap();
    assert!(s.claim_tool_job().unwrap().is_none());
}

#[test]
fn checked_finish_is_gated_only_by_the_submitted_command_and_persists_its_receipt() {
    let home = Session::new();
    let mut s = home.open();
    let cmd = json!({"op":"verify","command":"my verifier"});
    for (check, expected_status, accepted) in
        [(Ok("pass output"), "done", true), (Err("check failed"), "queued", false)]
    {
        let task = legacy_checked(&mut s, "default", "assignment", Some("my verifier")).unwrap();
        claim(&mut s, &task);
        assert!(s.request_tool(&task, &cmd).is_err());
        assert!(s.apply(&task, &cmd).is_err());
        finish(&mut s, &task, "proposed result");
        let pending = s.task(&task).unwrap();
        assert_eq!(pending["status"], "waiting");
        assert_eq!(pending["proposal"], "proposed result");
        assert!(pending["result"].is_null());
        assert!(s.claim().unwrap().is_none());
        assert_eq!(s.claim_tool().unwrap().unwrap(), (task.clone(), cmd.clone()));
        s.tool_result(&task, check).unwrap();
        drop(s);
        s = home.open();
        s.recover().unwrap();
        assert!(s.claim_tool().unwrap().is_none());
        let t = s.task(&task).unwrap();
        assert_eq!(t["status"], expected_status);
        assert_eq!(
            t["evidence"],
            json!([{"id":s.evidence_page(&task,None).unwrap()["entries"][0]["op"],"task":task,"root":task,"round":1,"action":cmd,"ok":accepted,"result":check.unwrap_or_else(|e|e)}])
        );
        assert_eq!(t["verification"], if accepted { "passed" } else { "pending" });
        if accepted {
            assert_eq!(t["result"], "proposed result");
        } else {
            assert!(t["result"].is_null());
            let repaired = claim(&mut s, &task).task;
            finish(&mut s, &repaired, "aborted");
        }
    }
}

#[test]
fn failed_checks_queue_durable_repairs_until_success_or_the_tenth_attempt() {
    for pass_last in [true, false] {
        let home = Session::new();
        let mut s = home.open();
        let task = legacy_checked(&mut s, "default", "fix", Some("run checks")).unwrap();
        let verify = json!({"op":"verify","command":"run checks"});
        for attempt in 1..=10 {
            let turn = claim(&mut s, &task);
            if attempt > 1 {
                let previous = attempt - 1;
                assert!(turn.messages.iter().any(|m| {
                    let Ok(body) = serde_json::from_str::<Value>(m["content"].as_str().unwrap()) else { return false };
                    body["tool"] == "verify"
                        && body["ok"] == false
                        && body["attempt"] == previous
                        && body["result"] == format!("diagnostics {previous}")
                        && body["next"].is_string()
                }));
            }
            finish(&mut s, &task, &format!("proposal {attempt}"));
            assert_eq!(s.claim_tool().unwrap(), Some((task.clone(), verify.clone())));
            let success = attempt == 10 && pass_last;
            let diagnostics = format!("diagnostics {attempt}");
            s.tool_result(&task, if success { Ok("tests pass") } else { Err(&diagnostics) }).unwrap();
            drop(s);
            s = home.open();
            s.recover().unwrap();
            assert!(s.claim_tool().unwrap().is_none());
            let status = s.task(&task).unwrap();
            assert_eq!(status["turns_used"], attempt);
            assert_eq!(status["evidence"].as_array().unwrap().len(), attempt as usize);
            assert_eq!(status["evidence"][attempt as usize - 1]["ok"], success);
            if attempt < 10 {
                assert_eq!(status["status"], "queued");
                assert_eq!(status["verification"], "pending");
                assert!(status["proposal"].is_null() && status["result"].is_null());
            } else if success {
                assert_eq!(status["status"], "done");
                assert_eq!(status["verification"], "passed");
                assert_eq!(status["result"], "proposal 10");
            } else {
                assert_eq!(status["status"], "failed");
                assert_eq!(status["verification"], "failed");
                assert!(status["result"].as_str().unwrap().contains("check attempt limit"));
                assert!(status["proposal"].is_null());
            }
        }
        assert!(s.claim().unwrap().is_none());
    }
}

#[test]
fn lost_check_never_accepts_or_requeues_the_proposal() {
    let home = Session::new();
    let mut s = home.open();
    let task = legacy_checked(&mut s, "default", "fix", Some("my check")).unwrap();
    claim(&mut s, &task);
    finish(&mut s, &task, "claim of success");
    assert_eq!(s.claim_tool().unwrap().unwrap().1, json!({"op":"verify","command":"my check"}));
    drop(s);
    let mut s = home.open();
    s.recover().unwrap();
    assert!(s.tool_result(&task, Ok("late pass")).is_err());
    assert!(s.claim().unwrap().is_none() && s.claim_tool().unwrap().is_none());
    let status = s.task(&task).unwrap();
    assert_eq!(status["status"], "unknown");
    assert_eq!(status["tool_state"], "unknown");
    assert_eq!(status["verification"], "failed");
    assert!(status["verification_note"].as_str().unwrap().contains("outcome is unknown"));
    assert_eq!(status["subtree_receipts"], json!([]));
    assert!(status["result"].as_str().unwrap().contains("outcome unknown"));

    let skipped = legacy_checked(&mut s, "default", "next", Some("my check")).unwrap();
    claim(&mut s, &skipped);
    finish(&mut s, &skipped, "not yet verified");
    s.cancel(&skipped).unwrap();
    let status = s.task(&skipped).unwrap();
    assert_eq!(status["status"], "cancelled");
    assert_eq!(status["verification"], "pending");
    assert!(status["verification_note"].as_str().unwrap().contains("before the submitted check ran"));
    assert!(s.claim_tool().unwrap().is_none());
}

#[test]
fn cancelled_tree_revokes_unstarted_effects_and_cannot_publish_a_late_result() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit_root("default", "root", None, true, false).unwrap();
    spawn(&mut s, &root, "peer");
    claim(&mut s, &root);
    s.apply(&root, &json!({"op":"delegate","agent":"peer","text":"part"})).unwrap();
    let child = turn(&mut s).task;
    s.request_tool(&child, &json!({"op":"shell","command":"test"})).unwrap();
    let t = s.task(&child).unwrap();
    s.cancel(&root).unwrap();
    assert!(s.approve(t["approval_id"].as_str().unwrap(), true).is_err());
    assert_eq!(s.task(&child).unwrap()["status"], "cancelled");
    assert_eq!(s.task(&root).unwrap()["status"], "cancelled");
    assert!(s.claim_tool().unwrap().is_none());
    assert!(s.claim().unwrap().is_none());
}

fn legacy_database(home: &Session) -> Connection {
    let db = Connection::open(home.0.join("swarm.db")).unwrap();
    db.execute_batch(SCHEMA_V1).unwrap();
    db.pragma_update(None, "application_id", APP_ID).unwrap();
    db.pragma_update(None, "user_version", 1).unwrap();
    db.execute_batch("INSERT INTO settings VALUES (1,2,10,NULL); INSERT INTO agents VALUES ('default'),('peer');")
        .unwrap();
    db
}

#[test]
fn upgraded_mcp_approval_cannot_run_against_an_unbound_server() {
    let home = Session::new();
    let db = legacy_database(&home);
    let action = json!({"op":"mcp_call", "server":"old", "tool":"mutate", "arguments":{}});
    db.execute("INSERT INTO tasks(id,root,agent,prompt,status) VALUES ('a','a','default','old call','approval')", [])
        .unwrap();
    let mut old_input = action.clone();
    old_input["server_revision"] = json!("untrusted field from a pre-V12 model");
    db.execute(
        "INSERT INTO operations(id,task,action,state) VALUES ('legacy-call','a',?1,'approval')",
        [old_input.to_string()],
    )
    .unwrap();
    drop(db);
    let mut s = home.open();
    s.recover().unwrap();
    assert_eq!(s.task("a").unwrap()["approval_id"], "legacy-call");
    s.approve("legacy-call", true).unwrap();
    let job = s.claim_tool_job().unwrap().unwrap();
    assert_eq!(job.action, action);
    let error = crate::tools::execute(&home.0, &job.action).unwrap_err();
    assert!(error.contains("server_revision"), "{error}");
}

#[test]
fn untrusted_mcp_revision_rejects_the_entire_batch_before_enqueue() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit("default", "test scope").unwrap();
    claim(&mut s, &root);
    let forged = json!({"op":"mcp_call", "server":"test", "tool":"mutate", "server_revision":"model"});
    let batch = tool_batch(vec![json!({"op":"shell", "command":"true"}), forged.clone()]);
    for output in [batch, ModelOutput::single(forged, None, None)] {
        assert!(s.apply_model_output(&root, &output).unwrap_err().contains("assigned by the daemon"));
        assert!(s.claim_tool_job().unwrap().is_none());
    }
}

#[test]
fn migration_preserves_legacy_root_policy_pending_and_ready_operations() {
    let home = Session::new();
    let db = legacy_database(&home);
    db.execute_batch(
        "INSERT INTO tasks(id,root,parent,agent,prompt,status) VALUES
        ('a','a',NULL,'default','review me','approval'),
        ('b','b',NULL,'default','delegated','waiting'),
        ('c','b','b','peer','execute approved edit','waiting');",
    )
    .unwrap();
    let shell = json!({"op":"shell","command":"list files"});
    let edit = json!({"op":"edit_file","path":"file","old":"","new":"update"});
    for (op, task, action, state) in [("one", "a", &shell, "approval"), ("two", "c", &edit, "ready")] {
        db.execute(
            "INSERT INTO operations(id,task,action,state) VALUES (?1,?2,?3,?4)",
            params![op, task, action.to_string(), state],
        )
        .unwrap();
    }
    drop(db);

    let mut s = home.open();
    s.recover().unwrap();
    assert_eq!(s.db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0)).unwrap(), 12);
    for t in s.tasks().unwrap().as_array().unwrap() {
        assert_eq!(t["policy"], "review");
    }
    let pending = s.task("a").unwrap();
    assert_eq!(pending["action"], shell);
    assert_eq!(pending["approval_id"], "one");
    assert!(s.approve("two", true).is_err());
    assert_eq!(s.claim_tool().unwrap(), Some(("c".into(), edit.clone())));
    assert!(s.claim_tool().unwrap().is_none());
    s.tool_result("c", Ok("edited")).unwrap();
    claim(&mut s, "c");
    s.request_tool("c", &shell).unwrap();
    let child = s.task("c").unwrap();
    assert_eq!(child["tool_state"], "approval");
    assert_eq!(
        s.task("b").unwrap()["pending_approvals"],
        json!([{"task":"c", "approval_id":child["approval_id"], "action":shell}])
    );
    assert!(s.claim_tool().unwrap().is_none());
    s.approve("one", true).unwrap();
    assert_eq!(s.claim_tool().unwrap(), Some(("a".into(), shell)));
    let new = s.submit("default", "new work").unwrap();
    drop(s);
    let mut s = home.open();
    assert_eq!(s.task(&new).unwrap()["policy"], "auto");
    assert_eq!(s.task("c").unwrap()["policy"], "review");
}

#[test]
fn existing_board_entries_keep_their_contents_and_begin_up_to_date_after_upgrade() {
    let home = Session::new();
    let db = legacy_database(&home);
    for migration in [
        MIGRATE_V2,
        tree::MIGRATE_V3,
        MIGRATE_V4,
        tree::MIGRATE_V5,
        MIGRATE_V6,
        tree::MIGRATE_V7,
        MIGRATE_V8,
        MIGRATE_V9,
        MIGRATE_V10,
    ] {
        db.execute_batch(migration).unwrap();
    }
    db.execute_batch("INSERT INTO tasks(id,root,agent,prompt,status) VALUES ('r','r','default','work','queued');
        INSERT INTO tree_runs(root,reporter,active_root,wb_seq) VALUES ('r','report-r','r',2);
        INSERT INTO root_policies(root,policy) VALUES ('r','review');
        INSERT INTO whiteboard_entries(root,key,kind,content,author_task,author_agent,version,seq,status,updated_at) VALUES
            ('r','api','contract','response shape','r','default',3,1,'resolved',0),
            ('r','rule','note','keep this',NULL,'user',1,2,'active',0);").unwrap();
    db.pragma_update(None, "user_version", 10).unwrap();
    drop(db);
    let mut store = home.open();
    let board = store.whiteboard("r").unwrap();
    assert_eq!(board["seq"], 2);
    let rows = board["entries"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!((rows[0]["content"].as_str(), rows[0]["status"].as_str()), (Some("response shape"), Some("resolved")));
    assert_eq!(rows[0]["version"], 3);
    for entry in rows {
        assert_eq!(entry["freshness"], "up-to-date");
        assert_eq!(entry["outdated_streak"], 0);
    }
    drop(store);
    assert_eq!(home.open().whiteboard("r").unwrap(), board);
}

#[test]
fn migration_rolls_back_and_unknown_versions_do_not_open() {
    let home = Session::new();
    let db = legacy_database(&home);
    db.execute_batch("DROP TABLE messages").unwrap();
    let path = home.0.join("swarm.db");
    assert!(Store::open(&path).is_err());
    assert_eq!(db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0)).unwrap(), 1);
    assert_eq!(
        db.query_row("SELECT count(*) FROM sqlite_schema WHERE name='root_policies'", [], |r| r.get::<_, u32>(0))
            .unwrap(),
        0
    );

    let other = Session::new();
    let path = other.0.join("swarm.db");
    let db = legacy_database(&other);
    for (app, version) in [(APP_ID, 13), (APP_ID, 0), (0, 1), (0, 2), (42, 2)] {
        db.pragma_update(None, "application_id", app).unwrap();
        db.pragma_update(None, "user_version", version).unwrap();
        assert!(Store::open(&path).is_err());
        assert_eq!(db.pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0)).unwrap(), "delete");
    }
}

#[test]
fn reject_foreign_state_bind_workspace_and_keep_invalid_requests_atomic() {
    let home = Session::new();
    let path = home.0.join("foreign.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE important(data);").unwrap();
    assert!(Store::open(&path).is_err());
    assert_eq!(db.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0)).unwrap(), "delete");
    let mut s = home.open();
    assert_eq!(s.db.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0)).unwrap(), "wal");
    assert_eq!(s.db.query_row("PRAGMA synchronous", [], |r| r.get::<_, i32>(0)).unwrap(), 2);
    s.bind_workspace(&home.0).unwrap();
    s.bind_workspace(&home.0.join(".")).unwrap();
    let other = Session::new();
    assert!(s.bind_workspace(&other.0).is_err());
    assert!(s.submit("missing", "work").is_err());
    assert!(s.submit("default", " ").is_err());
    assert!(s.submit_checked("default", "x", Some(" ")).is_err());
    assert_eq!(s.tasks().unwrap(), json!([]));
    let t = legacy(&mut s, "default", "ok").unwrap();
    claim(&mut s, &t);
    let before = s.task(&t).unwrap();
    assert!(s.request_tool(&t, &json!({"op":"edit_file","path":"a"})).is_err());
    assert!(s.apply(&t, &json!({"op":"send","agent":"not here","text":"invalid attempt"})).is_err());
    assert_eq!(s.task(&t).unwrap(), before);
    drop(s);
    let mut s = home.open();
    assert!(s.bind_workspace(&other.0).is_err());
    s.recover().unwrap();
    let retried = claim(&mut s, &t);
    assert!(!chat(&retried).contains("invalid attempt"));
    assert_eq!(s.task(&t).unwrap()["turns_used"], 2);
}

fn handoff(s: &mut Store, task: &str, children: &[(&str, &str)]) -> Result<()> {
    let children: Vec<_> = children.iter().map(|(agent, text)| json!({"agent":agent,"text":text})).collect();
    s.apply(task, &json!({"op":"handoff","text":"shared forward brief","children":children}))
}

fn packet(reporter: &Turn) -> Value {
    assert_eq!(reporter.kind, TurnKind::Reporter);
    assert_eq!(reporter.messages.len(), 1);
    serde_json::from_str(reporter.messages[0]["content"].as_str().unwrap()).unwrap()
}

#[test]
fn model_overrides_are_scoped_to_session_and_provider() {
    let home = Session::new();
    let mut s = home.open();
    let api =
        ModelSettings { provider: Some("api".into()), model: Some("api-model".into()), effort: Some("high".into()) };
    let chatgpt = ModelSettings { provider: Some("chatgpt".into()), model: None, effort: Some("medium".into()) };
    s.set_model_settings("api", &api).unwrap();
    s.set_model_settings("chatgpt", &chatgpt).unwrap();
    drop(s);

    let mut s = home.open();
    assert_eq!(s.model_settings("api", Some("env-model")).unwrap(), api);
    assert_eq!(s.model_settings("chatgpt", None).unwrap(), chatgpt);
    assert_eq!(
        s.model_settings("chatgpt", Some("env-model")).unwrap(),
        ModelSettings { provider: Some("chatgpt".into()), model: Some("env-model".into()), ..chatgpt.clone() },
    );
    s.set_model_settings("api", &ModelSettings::default()).unwrap();
    assert_eq!(
        s.model_settings("api", None).unwrap(),
        ModelSettings { provider: Some("api".into()), ..ModelSettings::default() }
    );
    assert_eq!(s.model_settings("chatgpt", None).unwrap(), chatgpt);

    let other = Session::new();
    assert_eq!(
        other.open().model_settings("chatgpt", None).unwrap(),
        ModelSettings { provider: Some("chatgpt".into()), ..ModelSettings::default() }
    );
}

#[test]
fn submitted_settings_survive_changes_and_restart_through_handoff_repair_and_report() {
    let home = Session::new();
    let mut s = home.open();
    let overrides = ModelSettings { provider: None, model: None, effort: Some("low".into()) };
    s.set_model_settings("api", &overrides).unwrap();
    let submitted = s.model_settings("api", Some("at-submission")).unwrap();
    let root = s.submit_with_model("default", "fix", Some("check it"), false, &submitted).unwrap();
    s.set_model_settings(
        "api",
        &ModelSettings { provider: Some("api".into()), model: Some("later-model".into()), effort: None },
    )
    .unwrap();
    drop(s);

    let mut s = home.open();
    s.recover().unwrap();
    assert_eq!(claim(&mut s, &root).settings.as_ref(), Some(&submitted));
    handoff(&mut s, &root, &[("worker", "implement")]).unwrap();
    let child = turn(&mut s);
    assert_eq!(child.agent, "worker");
    assert_eq!(child.settings.as_ref(), Some(&submitted));
    finish(&mut s, &child.task, "first pass");
    assert_eq!(s.claim_tool().unwrap().unwrap().0, root);
    s.tool_result(&root, Err("fix required")).unwrap();
    let repair = turn(&mut s);
    assert!(repair.agent.starts_with("repair-"));
    assert_eq!(repair.settings.as_ref(), Some(&submitted));
    finish(&mut s, &repair.task, "fixed");
    assert_eq!(s.claim_tool().unwrap().unwrap().0, root);
    s.tool_result(&root, Ok("passed")).unwrap();
    let reporter = turn(&mut s);
    assert_eq!(reporter.kind, TurnKind::Reporter);
    assert_eq!(reporter.settings.as_ref(), Some(&submitted));
    finish(&mut s, &reporter.task, "verified");
    assert_eq!(s.task(&root).unwrap()["status"], "done");
}

#[test]
fn failed_snapshot_write_rolls_back_root_submission() {
    let home = Session::new();
    let mut s = home.open();
    s.db.execute_batch(
        "CREATE TRIGGER reject_snapshot BEFORE INSERT ON root_model_settings
        BEGIN SELECT RAISE(ABORT,'snapshot write failed'); END;",
    )
    .unwrap();
    let error = s.submit_with_model("default", "work", None, false, &ModelSettings::default()).unwrap_err();
    assert!(error.contains("snapshot write failed"));
    assert_eq!(s.tasks().unwrap(), json!([]));
    assert!(s.claim().unwrap().is_none());
}

#[test]
fn schema_three_tree_keeps_legacy_model_selection_alongside_an_empty_snapshot() {
    let home = Session::new();
    let db = legacy_database(&home);
    db.execute_batch("INSERT INTO tasks(id,root,agent,prompt,status) VALUES ('old','old','default','work','queued')")
        .unwrap();
    db.execute_batch(MIGRATE_V2).unwrap();
    db.execute_batch(tree::MIGRATE_V3).unwrap();
    db.execute("UPDATE settings SET max_agents=6", []).unwrap();
    db.execute("INSERT INTO tree_runs(root,reporter) VALUES ('old','report-old')", []).unwrap();
    db.pragma_update(None, "user_version", 3).unwrap();
    drop(db);

    let mut s = home.open();
    let new = s.submit_with_model("default", "new work", None, false, &ModelSettings::default()).unwrap();
    s.set_model_settings(
        "api",
        &ModelSettings { provider: Some("api".into()), model: Some("future-model".into()), effort: None },
    )
    .unwrap();
    assert_eq!(claim(&mut s, "old").settings, None);
    handoff(&mut s, "old", &[("o1", "1"), ("o2", "2")]).unwrap();
    assert_eq!(claim(&mut s, &new).settings, Some(ModelSettings::default()));
    let o1 = turn(&mut s).task;
    let o2 = turn(&mut s).task;
    finish(&mut s, &o1, "o1 result");
    finish(&mut s, &o2, "o2 result");
    assert_eq!(claim(&mut s, "report-old").settings, None);
    finish(&mut s, "report-old", "old report");
    handoff(&mut s, &new, &[("n1", "1"), ("n2", "2")]).unwrap();
    let n1 = turn(&mut s).task;
    let n2 = turn(&mut s).task;
    finish(&mut s, &n1, "n1 result");
    finish(&mut s, &n2, "n2 result");
    let reporter = turn(&mut s);
    assert_eq!(reporter.kind, TurnKind::Reporter);
    assert_eq!(reporter.settings, Some(ModelSettings::default()));
}

#[test]
fn schema_two_keeps_private_history_active_operations_and_legacy_actions() {
    let home = Session::new();
    let db = legacy_database(&home);
    db.execute_batch("INSERT INTO tasks(id,root,agent,prompt,status) VALUES ('old','old','default','prior intent','waiting');
        INSERT INTO messages VALUES ('default','user','prior private history');
        INSERT INTO operations(id,task,action,state) VALUES ('op','old','{\"op\":\"shell\",\"command\":\"prior command\"}','ready');").unwrap();
    db.execute_batch(MIGRATE_V2).unwrap();
    db.execute("UPDATE settings SET max_agents=4", []).unwrap();
    db.execute("UPDATE root_policies SET policy='auto'", []).unwrap();
    db.pragma_update(None, "user_version", 2).unwrap();
    drop(db);

    let mut s = home.open();
    s.recover().unwrap();
    assert_eq!(s.task("old").unwrap()["policy"], "auto");
    assert_eq!(s.claim_tool().unwrap(), Some(("old".into(), json!({"op":"shell","command":"prior command"}))));
    s.tool_result("old", Ok("legacy receipt")).unwrap();
    let old = claim(&mut s, "old");
    assert_eq!(old.kind, TurnKind::Legacy);
    assert_eq!(old.settings, None);
    assert!(chat(&old).contains("prior private history"));
    s.apply("old", &json!({"op":"delegate","agent":"peer","text":"legacy assignment"})).unwrap();
    let child = turn(&mut s);
    assert_eq!(child.kind, TurnKind::Legacy);
    assert_eq!(child.settings, None);
    finish(&mut s, &child.task, "legacy result");
    assert!(chat(&claim(&mut s, "old")).contains("legacy result"));
    finish(&mut s, "old", "old finished");
    let root = s.submit("default", "fresh intent").unwrap();
    let fresh_turn = claim(&mut s, &root);
    assert_eq!(fresh_turn.kind, TurnKind::Root);
    assert!(!chat(&fresh_turn).contains("prior private history") && !chat(&fresh_turn).contains("legacy"));
    handoff(&mut s, &root, &[("w1", "1"), ("w2", "2")]).unwrap();
    let w1 = turn(&mut s).task;
    let w2 = turn(&mut s).task;
    finish(&mut s, &w1, "fresh 1");
    finish(&mut s, &w2, "fresh 2");
    let reporter = turn(&mut s);
    assert!(!chat(&reporter).contains("legacy") && !chat(&reporter).contains("prior private history"));
}

#[test]
fn handoff_is_atomic_and_sibling_stages_settle_concurrently_without_upward_messages() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit("default", "private original intent").unwrap();
    claim(&mut s, &root);
    for op in ["spawn", "delegate", "send"] {
        assert!(s.apply(&root, &json!({"op":op,"agent":"worker","text":"bad"})).is_err());
    }
    for children in
        [vec![("b", "new"), ("b", "duplicate")], vec![("b", "new"), ("default", "cycle")], vec![("b", "too many"); 17]]
    {
        assert!(handoff(&mut s, &root, &children).is_err());
        assert_eq!(s.agents().unwrap(), json!([{"name":"default"}]));
    }
    handoff(&mut s, &root, &[("b", "only b"), ("c", "only c")]).unwrap();
    let b = turn(&mut s);
    let c = turn(&mut s);
    assert_eq!((b.kind, c.kind), (TurnKind::Node, TurnKind::Node));
    assert!(chat(&b).contains("shared forward brief") && chat(&b).contains("only b"));
    // Default forked handoff shares the parent's immutable prefix while keeping sibling assignments isolated.
    assert!(chat(&b).contains("private original intent") && chat(&c).contains("private original intent"));
    assert_eq!(b.messages[..b.messages.len() - 1], c.messages[..c.messages.len() - 1]);
    let b_last = b.messages.last().unwrap()["content"].as_str().unwrap();
    let c_last = c.messages.last().unwrap()["content"].as_str().unwrap();
    assert!(b_last.contains("only b") && !b_last.contains("only c"));
    assert!(c_last.contains("only c") && !c_last.contains("only b"));
    assert!(handoff(&mut s, &b.task, &[("c", "invalid sibling")]).is_err());
    assert!(s.apply(&b.task, &json!({"op":"ask","text":"invalid"})).is_err());
    assert!(s.claim().unwrap().is_none());
    let status = s.task(&root).unwrap();
    assert_eq!(status["status"], "waiting");
    assert_eq!(status["stage_status"], "done");
    let gate = Arc::new(Barrier::new(2));
    let closes = [(s, b, "published b"), (home.open(), c, "published c")].map(|(mut store, node, text)| {
        let gate = gate.clone();
        thread::spawn(move || {
            gate.wait();
            finish(&mut store, &node.task, text);
        })
    });
    for worker in closes {
        worker.join().unwrap();
    }
    let mut s = home.open();
    let reporter = turn(&mut s);
    let body = packet(&reporter);
    assert_eq!(body["intent"], "private original intent");
    assert_eq!(body["leaf_results"].as_array().unwrap().len(), 2);
    assert_eq!(body["leaf_results"][1]["result"], "published c");
    assert!(!chat(&reporter).contains("shared forward brief"));
    assert!(s.claim().unwrap().is_none());
    for action in [json!({"op":"members"}), json!({"op":"handoff","text":"bad","children":[]})] {
        assert!(s.apply(&reporter.task, &action).is_err());
    }
    assert!(s.request_tool(&reporter.task, &json!({"op":"shell","command":"bad"})).is_err());
    finish(&mut s, &reporter.task, "independent report");
    let settled = s.task(&root).unwrap();
    assert_eq!(settled["result"], "independent report");
    assert_eq!(settled["continuation_node"], reporter.task);
    assert_eq!(settled["continuation_kind"], "summarizer");
    assert_eq!(settled["leaf_results"].as_array().unwrap().len(), 2);
    assert_eq!(s.tasks().unwrap().as_array().unwrap().len(), 4);
    assert_eq!(s.task(&reporter.task).unwrap()["kind"], "summarizer");
    let next = s.submit("default", "new root").unwrap();
    let private = chat(&claim(&mut s, &next));
    assert!(!private.contains("published") && !private.contains("independent report"));
    finish(&mut s, &next, "new output");
    // Single-leaf settlement skips reporter and keeps history isolated from prior sessions.
    assert!(s.claim().unwrap().is_none());
    let next_status = s.task(&next).unwrap();
    assert_eq!(next_status["status"], "done");
    assert_eq!(next_status["result"], "new output");
    assert_eq!(next_status["continuation_node"], next);
}

#[test]
fn handoff_opt_out_isolates_parent_history_and_usage_aggregates_per_root() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit("default", "secret parent prompt").unwrap();
    claim(&mut s, &root);
    s.record_usage(
        &root,
        &crate::model::UsageStats { input_tokens: 1000, cached_tokens: 200, output_tokens: 50 },
        3000,
    )
    .unwrap();
    let meta = json!({"reasoning":[{"type":"reasoning","id":"rs1"}]});
    let action = json!({
        "op":"handoff",
        "text":"fresh brief",
        "inherit_context":false,
        "children":[{"agent":"b","text":"only b"},{"agent":"c","text":"only c"}]
    });
    s.apply_with_meta(&root, &action, Some(&meta)).unwrap();
    let b = turn(&mut s);
    let c = turn(&mut s);
    assert!(chat(&b).contains("fresh brief") && chat(&b).contains("only b"));
    assert!(!chat(&b).contains("secret parent prompt") && !chat(&b).contains("only c"));
    assert_eq!(b.last_input_tokens, 0);
    s.record_usage(
        &b.task,
        &crate::model::UsageStats { input_tokens: 400, cached_tokens: 300, output_tokens: 20 },
        1200,
    )
    .unwrap();
    s.record_usage(
        &c.task,
        &crate::model::UsageStats { input_tokens: 400, cached_tokens: 300, output_tokens: 20 },
        1200,
    )
    .unwrap();
    finish(&mut s, &b.task, "b done");
    finish(&mut s, &c.task, "c done");
    let reporter = turn(&mut s);
    s.record_usage(
        &reporter.task,
        &crate::model::UsageStats { input_tokens: 200, cached_tokens: 0, output_tokens: 10 },
        600,
    )
    .unwrap();
    finish(&mut s, &reporter.task, "overall done");
    let status = s.task(&root).unwrap();
    assert_eq!(status["usage"]["input_tokens"], 2000);
    assert_eq!(status["usage"]["cached_tokens"], 800);
    assert_eq!(status["usage"]["output_tokens"], 100);
}

#[test]
fn clarifications_wait_durably_and_are_in_reporter_intent_only_for_their_root() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit_checked("default", "choose a version", Some("exact check")).unwrap();
    let ask = json!({"op":"ask","text":"Which version?"});
    claim(&mut s, &root);
    s.apply(&root, &ask).unwrap();
    drop(s);
    let mut s = home.open();
    s.recover().unwrap();
    let status = s.task(&root).unwrap();
    assert_eq!(status["status"], "input");
    assert_eq!(status["question"], "Which version?");
    assert!(s.claim().unwrap().is_none() && s.claim_tool().unwrap().is_none());
    assert!(s.answer(&root, " ").is_err());
    s.answer(&root, "version 2").unwrap();
    assert!(s.answer(&root, "version 3").is_err());
    assert!(chat(&claim(&mut s, &root)).contains("version 2"));
    s.apply(&root, &json!({"op":"members"})).unwrap();
    claim(&mut s, &root);
    assert!(s.apply(&root, &ask).is_err());
    handoff(&mut s, &root, &[("w1", "part 1"), ("w2", "part 2")]).unwrap();
    let w1 = turn(&mut s);
    let w2 = turn(&mut s);
    finish(&mut s, &w1.task, "public result 1");
    finish(&mut s, &w2.task, "public result 2");
    assert!(s.claim().unwrap().is_none());
    s.claim_tool().unwrap().unwrap();
    s.tool_result(&root, Ok("private check evidence")).unwrap();
    let reporter = turn(&mut s);
    let body = packet(&reporter);
    assert_eq!(body["clarifications"], json!([{"question":"Which version?","answer":"version 2"}]));
    assert_eq!(body["verification"], "passed");
    assert!(!chat(&reporter).contains("private check evidence"));
    finish(&mut s, &reporter.task, "finished");
    let next = s.submit("default", "another").unwrap();
    claim(&mut s, &next);
    s.request_tool(&next, &json!({"op":"read_file","path":"file"})).unwrap();
    s.claim_tool().unwrap().unwrap();
    s.tool_result(&next, Err("private diagnostic")).unwrap();
    claim(&mut s, &next);
    assert!(s.apply(&next, &ask).is_err());
    handoff(&mut s, &next, &[("w1", "a"), ("w2", "b")]).unwrap();
    let nw1 = turn(&mut s);
    let nw2 = turn(&mut s);
    finish(&mut s, &nw1.task, "done 1");
    finish(&mut s, &nw2.task, "done 2");
    let reporter = turn(&mut s);
    assert_eq!(packet(&reporter)["clarifications"], json!([]));
    assert!(!chat(&reporter).contains("private diagnostic") && !chat(&reporter).contains("version 2"));
}

#[test]
fn failed_or_unknown_branch_allows_approved_sibling_to_settle_and_blocks_success() {
    for failed in [true, false] {
        let home = Session::new();
        let mut s = home.open();
        let root = s.submit_with_policy("default", "parent", Some("gated check"), true).unwrap();
        claim(&mut s, &root);
        handoff(&mut s, &root, &[("b", "first"), ("c", "second")]).unwrap();
        let b = turn(&mut s);
        let c = turn(&mut s);
        s.request_tool(&c.task, &json!({"op":"edit_file","path":"w","old":"","new":"private edit"})).unwrap();
        let approval = s.task(&c.task).unwrap()["approval_id"].as_str().unwrap().to_owned();
        if failed {
            s.fail(&b.task, "private provider failure").unwrap();
        } else {
            s.request_tool(&b.task, &json!({"op":"read_file","path":"private path"})).unwrap();
            assert_eq!(s.claim_tool().unwrap().unwrap().0, b.task);
            drop(s);
            s = home.open();
            s.recover().unwrap();
            s.recover().unwrap();
            assert!(s.tool_result(&b.task, Ok("late")).is_err());
        }
        assert!(s.claim().unwrap().is_none() && s.claim_tool().unwrap().is_none());
        s.approve(&approval, true).unwrap();
        s.claim_tool().unwrap().unwrap();
        assert!(s.claim().unwrap().is_none());
        s.tool_result(&c.task, Ok("private tool receipt")).unwrap();
        claim(&mut s, &c.task);
        finish(&mut s, &c.task, "published independent success");
        assert!(s.claim_tool().unwrap().is_none());
        let reporter = turn(&mut s);
        let status = if failed { "failed" } else { "unknown" };
        let body = packet(&reporter);
        assert_eq!(body["verification"], "not_run");
        assert_eq!(body["outcome"], status);
        assert_eq!(body["leaf_results"][0]["status"], status);
        assert!(body["leaf_results"][0]["result"].is_null());
        assert!(chat(&reporter).contains("published independent success") && !chat(&reporter).contains("private"));
        finish(&mut s, &reporter.task, "partial result");
        assert_eq!(s.task(&root).unwrap()["status"], status);
    }
}

#[test]
fn tree_checks_use_forward_private_repair_jobs_and_stop_after_ten_attempts() {
    for pass in [true, false] {
        let home = Session::new();
        let mut s = home.open();
        let root = s.submit_with_policy("default", "user intent", Some("exact command"), true).unwrap();
        claim(&mut s, &root);
        finish(&mut s, &root, "first public result");
        let verify = json!({"op":"verify","command":"exact command"});
        for attempt in 1..=10 {
            assert!(s.claim().unwrap().is_none());
            assert_eq!(s.claim_tool().unwrap(), Some((root.clone(), verify.clone())));
            let diag = format!("private check evidence {attempt}");
            s.tool_result(&root, if attempt == 10 && pass { Ok(&diag) } else { Err(&diag) }).unwrap();
            drop(s);
            s = home.open();
            s.recover().unwrap();
            assert!(s.claim_tool().unwrap().is_none());
            let status = s.task(&root).unwrap();
            assert_eq!(status["stage_status"], "done");
            assert_eq!(status["status"], "waiting");
            if attempt < 10 {
                let repair = turn(&mut s);
                assert_eq!(repair.kind, TurnKind::Node);
                assert_ne!(repair.agent, "default");
                assert!(chat(&repair).contains(&diag) && chat(&repair).contains("user intent"));
                assert_eq!(s.task(&repair.task).unwrap()["policy"], "review");
                assert_eq!(s.agents().unwrap(), json!([{"name":"default"}]));
                assert!(s.submit(&repair.agent, "new root").is_err());
                finish(&mut s, &repair.task, &format!("repair completed {attempt}"));
            }
        }
        let reporter = turn(&mut s);
        let body = packet(&reporter);
        assert_eq!(body["outcome"], if pass { "done" } else { "failed" });
        assert_eq!(body["verification"], if pass { "passed" } else { "failed" });
        assert!(!chat(&reporter).contains("private check evidence"));
        finish(&mut s, &reporter.task, "check report");
        let status = s.task(&root).unwrap();
        assert_eq!(status["evidence"].as_array().unwrap().len(), 10);
        assert_eq!(status["tree_nodes"][2]["kind"], "repair");
        assert_eq!(status["turns_used"], 11);
        assert_eq!(status["status"], body["outcome"]);
        assert_eq!(status["verification"], body["verification"]);
        assert!(s.claim_tool().unwrap().is_none());
        let later = s.submit("default", "later work").unwrap();
        assert!(!chat(&claim(&mut s, &later)).contains("private check evidence"));
    }
}

#[test]
fn tree_unknown_check_never_replays_and_reporter_never_turns_it_into_success() {
    // 1-leaf lost check settles directly as unknown without continuation.
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit_checked("default", "checked", Some("check")).unwrap();
    claim(&mut s, &root);
    finish(&mut s, &root, "work complete");
    s.claim_tool().unwrap().unwrap();
    drop(s);
    let mut s = home.open();
    s.recover().unwrap();
    assert!(s.tool_result(&root, Ok("late pass")).is_err());
    assert!(s.claim().unwrap().is_none());
    let status = s.task(&root).unwrap();
    assert_eq!(status["stage_status"], "done");
    assert_eq!(status["status"], "unknown");
    assert_eq!(status["verification"], "failed");
    assert!(status["verification_note"].as_str().unwrap().contains("outcome is unknown"));
    assert!(status["continuation_node"].is_null());
    assert!(s.claim_tool().unwrap().is_none());

    // 2-leaf lost check invokes reporter with unknown outcome and blocks continuation.
    let home2 = Session::new();
    let mut s2 = home2.open();
    let r2 = s2.submit_checked("default", "checked two", Some("check")).unwrap();
    claim(&mut s2, &r2);
    handoff(&mut s2, &r2, &[("a", "1"), ("b", "2")]).unwrap();
    let a = turn(&mut s2);
    let b = turn(&mut s2);
    finish(&mut s2, &a.task, "a complete");
    finish(&mut s2, &b.task, "b complete");
    s2.claim_tool().unwrap().unwrap();
    drop(s2);
    let mut s2 = home2.open();
    s2.recover().unwrap();
    let reporter = turn(&mut s2);
    assert_eq!(packet(&reporter)["verification"], "unknown");
    assert_eq!(packet(&reporter)["outcome"], "unknown");
    finish(&mut s2, &reporter.task, "model claims success");
    let st2 = s2.task(&r2).unwrap();
    assert_eq!(st2["status"], "unknown");
    assert!(st2["continuation_node"].is_null());
    assert!(s2.claim_tool().unwrap().is_none() && s2.claim().unwrap().is_none());
}

#[test]
fn tree_cancellation_fences_late_model_tool_check_and_reporter_callbacks() {
    for boundary in ["model", "approval", "started", "check_ready", "check_started", "reporter"] {
        let home = Session::new();
        let mut s = home.open();
        let root = s.submit_with_policy("default", "intent", Some("exact"), true).unwrap();
        claim(&mut s, &root);
        handoff(&mut s, &root, &[("b", "task"), ("c", "task 2")]).unwrap();
        let first = turn(&mut s);
        let second = turn(&mut s);
        let mut stale = first.task.clone();
        let mut approval = None;
        match boundary {
            "model" => (),
            "approval" | "started" => {
                s.request_tool(&first.task, &json!({"op":"shell","command":"model command"})).unwrap();
                let approval_id = s.task(&first.task).unwrap()["approval_id"].as_str().unwrap().to_owned();
                if boundary == "started" {
                    s.approve(&approval_id, true).unwrap();
                    s.claim_tool().unwrap().unwrap();
                }
                approval = Some(approval_id);
            }
            _ => {
                finish(&mut s, &first.task, "complete 1");
                finish(&mut s, &second.task, "complete 2");
                stale = root.clone();
                if boundary != "check_ready" {
                    s.claim_tool().unwrap().unwrap();
                }
                if boundary == "reporter" {
                    s.tool_result(&root, Ok("pass")).unwrap();
                    stale = turn(&mut s).task;
                }
            }
        }
        s.cancel(&root).unwrap();
        if let Some(id) = approval {
            assert!(s.approve(&id, true).is_err());
        }
        if boundary != "check_ready" {
            assert!(s.discard_late_completion(&stale).unwrap());
        }
        assert!(s.apply(&stale, &json!({"op":"finish","text":"late"})).is_err());
        assert!(s.request_tool(&stale, &json!({"op":"shell","command":"late"})).is_err());
        assert!(s.tool_result(&stale, Ok("late pass")).is_err());
        assert!(s.claim().unwrap().is_none() && s.claim_tool().unwrap().is_none());
        let expected = if matches!(boundary, "started" | "check_started") { "unknown" } else { "cancelled" };
        assert_eq!(s.task(&root).unwrap()["status"], expected, "{boundary}");
        if boundary == "reporter" {
            s.delete(&root).unwrap();
            assert!(s.discard_late_completion(&stale).unwrap());
            let next = s.submit("default", "independent work").unwrap();
            claim(&mut s, &next);
            finish(&mut s, &next, "complete");
            assert_eq!(s.task(&next).unwrap()["status"], "done");
        }
    }
}

#[test]
fn tree_reports_have_one_durable_claim_no_budget_cap_and_deterministic_partial_results() {
    // A single leaf settles directly without invoking a summarizer turn.
    let home_one = Session::new();
    let mut s1 = home_one.open();
    let r1 = s1.submit("default", "single direct").unwrap();
    claim(&mut s1, &r1);
    finish(&mut s1, &r1, "direct leaf result");
    assert!(s1.claim().unwrap().is_none());
    let st1 = s1.task(&r1).unwrap();
    assert_eq!(st1["status"], "done");
    assert_eq!(st1["result"], "direct leaf result");
    assert_eq!(st1["turns_used"], 1);
    assert!(st1["turn_budget"].is_null());
    assert_eq!(st1["continuation_node"], r1);

    for mode in ["interrupted", "provider_error", "oversize"] {
        let home = Session::new();
        let mut s = home.open();
        let root = s.submit("default", "intent").unwrap();
        claim(&mut s, &root);
        handoff(&mut s, &root, &[("p1", "branch 1"), ("p2", "branch 2")]).unwrap();
        match mode {
            "oversize" => {
                let p1 = turn(&mut s);
                let p2 = turn(&mut s);
                finish(&mut s, &p1.task, &"羽".repeat(1_000_000));
                finish(&mut s, &p2.task, "other");
                assert!(s.claim().unwrap().is_none());
            }
            "interrupted" | "provider_error" => {
                let p1 = turn(&mut s);
                let p2 = turn(&mut s);
                finish(&mut s, &p1.task, "public result 1");
                finish(&mut s, &p2.task, "public result 2");
                let reporter = turn(&mut s);
                if mode == "interrupted" {
                    drop(s);
                    s = home.open();
                    s.recover().unwrap();
                } else {
                    s.fail(&reporter.task, "private provider diagnostic").unwrap();
                }
                assert!(s.apply(&reporter.task, &json!({"op":"finish","text":"second attempt"})).is_err());
            }
            _ => unreachable!(),
        }
        let status = s.task(&root).unwrap();
        assert_eq!(status["status"], "failed");
        assert!(status["result"].as_str().unwrap().contains("Partial report"));
        assert_eq!(status["turns_used"], if mode == "oversize" { 3 } else { 4 });
        assert!(status["turn_budget"].is_null());
        assert!(!status.to_string().contains("private provider diagnostic"));
        if mode == "oversize" {
            assert!(status["leaf_results"][0]["result"].as_str().unwrap().contains("truncated"));
        }
        s.recover().unwrap();
        assert!(s.claim().unwrap().is_none());
        assert_eq!(s.task(&root).unwrap(), status);
    }
}

#[test]
fn delete_removes_completed_and_idle_trees_while_preserving_siblings_and_refusing_inflight() {
    let home = Session::new();
    let mut s = home.open();
    let overrides =
        ModelSettings { provider: Some("api".into()), model: Some("m1".into()), effort: Some("high".into()) };
    let target = s
        .submit_with_skills("default", "delete me", Some("cargo test"), true, &overrides, None, &["example@id".into()])
        .unwrap();

    // Clarify and handoff target tree with child + repair stage + clarifications + operations + model settings.
    claim(&mut s, &target);
    s.apply(&target, &json!({"op":"ask","text":"Which module?"})).unwrap();
    s.answer(&target, "parser").unwrap();
    claim(&mut s, &target);
    handoff(&mut s, &target, &[("worker", "build fix")]).unwrap();
    let child = turn(&mut s);
    assert_eq!(child.agent, "worker");
    s.request_tool(&child.task, &json!({"op":"shell","command":"echo hi"})).unwrap();
    let aid = s.task(&child.task).unwrap()["approval_id"].as_str().unwrap().to_owned();
    s.approve(&aid, true).unwrap();
    s.claim_tool().unwrap().unwrap();
    s.tool_result(&child.task, Ok("hi")).unwrap();
    claim(&mut s, &child.task);
    finish(&mut s, &child.task, "built");
    // Fail first check to spawn internal repair agent, then pass check and finish report.
    assert_eq!(s.claim_tool().unwrap().unwrap().0, target);
    s.tool_result(&target, Err("test failed")).unwrap();
    let repair = turn(&mut s);
    assert!(repair.agent.starts_with("repair-"));
    let repair_agent = repair.agent.clone();
    finish(&mut s, &repair.task, "repaired");
    assert_eq!(s.claim_tool().unwrap().unwrap().0, target);
    s.tool_result(&target, Ok("passed")).unwrap();
    let reporter = turn(&mut s);
    let reporter_id = reporter.task.clone();
    finish(&mut s, &reporter_id, "all green");
    let summarizer_agent = s.task(&reporter_id).unwrap()["agent"].as_str().unwrap().to_owned();
    assert!(summarizer_agent.starts_with("summarizer-"));

    // Create a sibling root before deleting target.
    let sibling = s.submit_with_model("default", "keep sibling", None, false, &overrides).unwrap();

    // Delete by child ID resolves and deletes the entire root tree and its internal repair/summarizer agents.
    assert_eq!(s.delete(&child.task).unwrap(), target);
    assert!(s.task(&target).is_err());
    assert!(s.task(&child.task).is_err());
    assert_eq!(
        s.db.query_row(
            "SELECT count(*) FROM agents WHERE name IN (?1,?2)",
            params![repair_agent, summarizer_agent],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        s.db.query_row("SELECT count(*) FROM clarifications WHERE root=?1", [&target], |r| r.get::<_, i64>(0)).unwrap(),
        0
    );
    assert_eq!(
        s.db.query_row("SELECT count(*) FROM tree_rounds WHERE root=?1", [&target], |r| r.get::<_, i64>(0)).unwrap(),
        0
    );
    // Sibling root and persistent members ("default", "worker") remain intact.
    assert_eq!(s.task(&sibling).unwrap()["prompt"], "keep sibling");
    assert!(s.agents().unwrap().as_array().unwrap().iter().any(|m| m["name"] == "worker"));

    // Idle waiting-input and approval roots on persistent member "worker" can be deleted safely.
    let waiting = s.submit_with_model("worker", "ask me", None, false, &overrides).unwrap();
    // Claim sibling off "default" so the next queued claim targets "worker" -> wait, submit sibling after or claim both:
    claim(&mut s, &sibling); // model_reserved=1 on sibling ("default")
    let w_turn = turn(&mut s);
    assert_eq!(w_turn.task, waiting);
    s.apply(&waiting, &json!({"op":"ask","text":"Need detail?"})).unwrap();
    assert_eq!(s.delete(&waiting).unwrap(), waiting);

    let approval_root = s.submit_with_model("worker", "review op", None, true, &overrides).unwrap();
    let a_turn = turn(&mut s);
    assert_eq!(a_turn.task, approval_root);
    s.request_tool(&approval_root, &json!({"op":"shell","command":"ls"})).unwrap();
    assert_eq!(s.delete(&approval_root).unwrap(), approval_root);

    // Refuse deletion whenever a model turn, tool operation, or reporter turn is in flight on sibling.
    assert!(s.delete(&sibling).unwrap_err().contains("in flight")); // model_reserved=1
    assert_eq!(s.task(&sibling).unwrap()["id"], sibling);
    s.request_tool(&sibling, &json!({"op":"shell","command":"ls"})).unwrap();
    s.claim_tool().unwrap().unwrap(); // operations.reserved=1
    assert!(s.delete(&sibling).unwrap_err().contains("in flight"));
    s.tool_result(&sibling, Ok("ok")).unwrap();
    claim(&mut s, &sibling);
    handoff(&mut s, &sibling, &[("w2", "work 2"), ("w3", "work 3")]).unwrap();
    let sw2 = turn(&mut s);
    let sw3 = turn(&mut s);
    finish(&mut s, &sw2.task, "done 2");
    finish(&mut s, &sw3.task, "done 3");
    let _rep = turn(&mut s); // phase='reporting'
    assert!(s.delete(&sibling).unwrap_err().contains("in flight"));
    assert!(s.delete("nonexistent-id").unwrap_err().contains("unknown task"));
}

#[test]
fn reject_action_queues_bounded_corrections_and_falls_back_for_reporter() {
    let home = Session::new();
    let mut s = home.open();
    let r = s.submit("default", "plain prompt with non-json text").unwrap();
    claim(&mut s, &r);
    for attempt in 1..=5 {
        let err = format!("err-{attempt}");
        s.reject_action(&r, &err).unwrap();
        let rejected = claim(&mut s, &r);
        assert!(chat(&rejected).contains(&err));
        let last_msg = rejected.messages.last().unwrap()["content"].as_str().unwrap();
        assert!(last_msg.contains("Continue task") && last_msg.contains("protocol_error"));
    }
    // 6th rejection exceeds MAX_ACTION_REJECTIONS (5) and settles 1-leaf root directly as failed.
    s.reject_action(&r, "err-6").unwrap();
    let st = s.task(&r).unwrap();
    assert_eq!(st["stage_status"], "failed");
    assert_eq!(st["stage_error"], "err-6");
    assert_eq!(st["status"], "failed");
    assert!(s.claim().unwrap().is_none());

    // Reporter rejection never retries; it falls back immediately to a partial failed report.
    let r_multi = s.submit("default", "multi leaf").unwrap();
    claim(&mut s, &r_multi);
    handoff(&mut s, &r_multi, &[("a", "part a"), ("b", "part b")]).unwrap();
    let ta = turn(&mut s);
    let tb = turn(&mut s);
    finish(&mut s, &ta.task, "done a");
    finish(&mut s, &tb.task, "done b");
    let rep = turn(&mut s);
    assert_eq!(rep.kind, TurnKind::Reporter);
    s.reject_action(&rep.task, "reporter err").unwrap();
    let settled = s.task(&r_multi).unwrap();
    assert_eq!(settled["status"], "failed");
    assert!(settled["result"].as_str().unwrap().contains("Partial report"));

    // Interleaved valid actions reset the consecutive rejection streak so >5 total rejections across a long run succeed.
    let r_reset = s.submit("default", "long running doc edit").unwrap();
    claim(&mut s, &r_reset);
    for round_err in 1..=8 {
        s.reject_action(&r_reset, &format!("blip-{round_err}")).unwrap();
        let retried = claim(&mut s, &r_reset);
        let msg = retried.messages.last().unwrap()["content"].as_str().unwrap();
        assert!(msg.contains("attempt") || msg.contains("Continue task"));
        // Every valid non-terminal action resets the streak before the next turn.
        s.apply(&r_reset, &json!({"op":"members"})).unwrap();
        claim(&mut s, &r_reset);
    }
    finish(&mut s, &r_reset, "recovered across 8 intermittent blips");
    assert_eq!(s.task(&r_reset).unwrap()["status"], "done");
}

#[test]
fn new_sessions_have_isolated_node_histories() {
    let home = Session::new();
    let mut s = home.open();
    let secret = "SECRET-SESSION-ONE-CONTEXT";
    let first = s.submit("default", secret).unwrap();
    let first_turn = claim(&mut s, &first);
    assert!(chat(&first_turn).contains(secret));
    finish(&mut s, &first, "first finished");

    let second = s.submit("default", "second unrelated task").unwrap();
    let second_turn = claim(&mut s, &second);
    assert!(!chat(&second_turn).contains(secret) && !chat(&second_turn).contains("first finished"));
    assert_eq!(second_turn.messages.len(), 1);
}

#[test]
fn single_leaf_and_summarizer_continue_as_next_subtree_root_with_fresh_budget_and_member_reuse() {
    let home = Session::new();
    let mut s = home.open();

    // Part A: 1-leaf branch settles at leaf `b`, which continues as Round-2 subtree root with fresh budget & member reuse.
    let r1 = s.submit_checked("default", "round 1 initial", Some("verify r1")).unwrap();
    claim(&mut s, &r1);
    handoff(&mut s, &r1, &[("b", "do b")]).unwrap();
    let b1 = turn(&mut s);
    finish(&mut s, &b1.task, "b1 output");
    assert_eq!(s.claim_tool().unwrap().unwrap().0, r1);
    s.tool_result(&r1, Ok("r1 ok")).unwrap();
    assert!(s.claim().unwrap().is_none()); // Skipped reporter cleanly!
    let settled1 = s.task(&r1).unwrap();
    assert_eq!(settled1["status"], "done");
    assert_eq!(settled1["verification"], "passed");
    assert_eq!(settled1["continuation_node"], b1.task);
    assert_eq!(settled1["continuation_kind"], "leaf");
    assert_eq!(settled1["continuation_agent"], "b");

    // Continue at `b1` without --check: must NOT inherit Round 1's verification=passed, must allow `ask`, fresh budget, & reuse `default`/`b`!
    let (cont_root, cont_node) =
        s.continue_tree(&b1.task, "round 2 follow up", None, false, &ModelSettings::default()).unwrap();
    assert_eq!((&cont_root, &cont_node), (&r1, &b1.task));
    let mid_r2 = s.task(&r1).unwrap();
    assert_eq!(mid_r2["round"], 2);
    assert_eq!(mid_r2["verification"], "not_requested");
    assert_eq!(mid_r2["turns_used"], 0);

    let r2_root_turn = claim(&mut s, &b1.task);
    assert_eq!(r2_root_turn.kind, TurnKind::Root);
    assert!(chat(&r2_root_turn).contains("b1 output") && chat(&r2_root_turn).contains("round 2 follow up"));
    // Can ask before using tools as the new subtree root, then reuse `default` in Round 2!
    s.apply(&b1.task, &json!({"op":"ask","text":"Need Round 2 choice?"})).unwrap();
    assert_eq!(s.task(&r1).unwrap()["status"], "input");
    s.answer(&r1, "Use path X").unwrap();
    let r2_resumed = claim(&mut s, &b1.task);
    assert!(chat(&r2_resumed).contains("Use path X"));
    handoff(&mut s, &b1.task, &[("default", "reused default"), ("c", "two leaves")]).unwrap();
    let r2_def = turn(&mut s);
    let r2_c = turn(&mut s);
    finish(&mut s, &r2_def.task, "default r2 done");
    finish(&mut s, &r2_c.task, "c r2 done");
    let sum = turn(&mut s);
    assert_eq!(sum.kind, TurnKind::Reporter);
    assert!(packet(&sum)["clarifications"].to_string().contains("Use path X"));
    finish(&mut s, &sum.task, "Round 2 summarized");
    let settled2 = s.task(&r1).unwrap();
    assert_eq!(settled2["status"], "done");
    assert_eq!(settled2["prompt"], "round 1 initial");
    assert_eq!(settled2["result"], "Round 2 summarized");
    assert_eq!(settled2["continuation_node"], sum.task);
    assert_eq!(settled2["continuation_kind"], "summarizer");
    assert_eq!(settled2["rounds"].as_array().unwrap().len(), 2);

    // Part B: Summarizer node itself becomes Round 3 subtree root and can hand off again & cancel cleanly across deep rounds.
    let (_, sum_node) =
        s.continue_tree(&r1, "round 3 from summarizer", None, false, &ModelSettings::default()).unwrap();
    assert_eq!(sum_node, sum.task);
    let r3_turn = claim(&mut s, &sum.task);
    assert_eq!(r3_turn.kind, TurnKind::Root);
    assert!(chat(&r3_turn).contains("Round 2 summarized") && chat(&r3_turn).contains("round 3 from summarizer"));
    handoff(&mut s, &sum.task, &[("b", "reused b"), ("d", "extra worker")]).unwrap();
    let _r3_b = turn(&mut s);
    let _r3_d = turn(&mut s);
    s.cancel(&r1).unwrap();
    let settled3 = s.task(&r1).unwrap();
    assert_eq!(settled3["status"], "cancelled");
    assert!(settled3["continuation_node"].is_null()); // 2 leaves were cancelled -> no single leaf/summarizer.
    assert!(s.continue_tree(&r1, "blocked", None, false, &ModelSettings::default()).is_err());

    // Part C: `unknown` outcome cannot be continued.
    let home_u = Session::new();
    let mut su = home_u.open();
    let ru = su.submit("default", "unknown op").unwrap();
    claim(&mut su, &ru);
    su.request_tool(&ru, &json!({"op":"shell","command":"ls"})).unwrap();
    su.claim_tool().unwrap().unwrap();
    drop(su);
    let mut su = home_u.open();
    su.recover().unwrap();
    assert_eq!(su.task(&ru).unwrap()["status"], "unknown");
    assert!(su.continue_tree(&ru, "nope", None, false, &ModelSettings::default()).is_err());
}

#[test]
fn schema_four_database_migrates_and_allows_concurrent_same_agent() {
    let home = Session::new();
    let mut db = legacy_database(&home);
    let tx = db.transaction().unwrap();
    tx.execute_batch(MIGRATE_V2).unwrap();
    tx.execute_batch(crate::store::tree::MIGRATE_V3).unwrap();
    tx.execute_batch(MIGRATE_V4).unwrap();
    tx.pragma_update(None, "user_version", 4).unwrap();
    // Create a completed 1-leaf tree (r1 -> c1) and a completed 2-leaf tree (r2 -> d1, d2).
    tx.execute("INSERT INTO agents(name) VALUES ('b'),('c')", []).unwrap();
    tx.execute("INSERT INTO tasks(id,root,parent,agent,prompt,status,result) VALUES ('r1','r1',NULL,'default','one leaf','done','done root')", []).unwrap();
    tx.execute("INSERT INTO tasks(id,root,parent,agent,prompt,status,result) VALUES ('c1','r1','r1','b','child','done','leaf answer')", []).unwrap();
    tx.execute("INSERT INTO root_policies(root,policy) VALUES ('r1','auto')", []).unwrap();
    tx.execute("INSERT INTO tree_runs(root,reporter,phase,outcome,result) VALUES ('r1','rep1','complete','done','leaf answer')", []).unwrap();

    tx.execute("INSERT INTO tasks(id,root,parent,agent,prompt,status,result) VALUES ('r2','r2',NULL,'default','two leaves','done','done root 2')", []).unwrap();
    tx.execute(
        "INSERT INTO tasks(id,root,parent,agent,prompt,status,result) VALUES ('d1','r2','r2','b','c1','done','ans 1')",
        [],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO tasks(id,root,parent,agent,prompt,status,result) VALUES ('d2','r2','r2','c','c2','done','ans 2')",
        [],
    )
    .unwrap();
    tx.execute("INSERT INTO root_policies(root,policy) VALUES ('r2','auto')", []).unwrap();
    tx.execute("INSERT INTO tree_runs(root,reporter,phase,outcome,result) VALUES ('r2','rep2','complete','done','old ext report')", []).unwrap();
    tx.commit().unwrap();
    drop(db);

    let mut s = home.open();
    s.recover().unwrap();
    assert_eq!(s.db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0)).unwrap(), 12);
    let t1 = s.task("r1").unwrap();
    assert_eq!(t1["continuation_node"], "c1");
    assert_eq!(t1["rounds"].as_array().unwrap().len(), 1);
    let t2 = s.task("r2").unwrap();
    assert!(t2["continuation_node"].is_null());
    assert_eq!(t2["rounds"].as_array().unwrap().len(), 1);
    let q1 = s.submit("default", "same 1").unwrap();
    let q2 = s.submit("default", "same 2").unwrap();
    let c1 = claim(&mut s, &q1);
    let c2 = claim(&mut s, &q2);
    assert_ne!(c1.task, c2.task);
}

#[test]
fn collaborative_whiteboard_supports_cas_append_resolve_delete_digest_deadlock_free_wait_and_cleanup() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit("default", "coordinate siblings via whiteboard").unwrap();
    claim(&mut s, &root);
    handoff(&mut s, &root, &[("producer", "write contract"), ("consumer", "wait and read")]).unwrap();
    let ta = turn(&mut s);
    let tb = turn(&mut s);
    assert_eq!(ta.agent, "producer");
    assert_eq!(tb.agent, "consumer");

    // `tb` parks on wb_wait while `ta` is still active (`other_active == 1`).
    s.apply(&tb.task, &json!({"op":"wb_wait","key":"contract:"})).unwrap();
    assert!(s.claim().unwrap().is_none());
    assert_eq!(s.task(&tb.task).unwrap()["status"], "waiting");

    // `ta` writes `contract:api`, waking `tb` with matching update.
    s.apply(
        &ta.task,
        &json!({"op":"wb_write","key":"contract:api","mode":"set","kind":"contract","content":"v1 payload"}),
    )
    .unwrap();
    let ta2 = claim(&mut s, &ta.task);
    assert!(chat(&ta2).contains(r#""op":"wb_write""#) && chat(&ta2).contains(r#""version":1"#));

    // CAS mismatch returns conflict without failing or mutating entry.
    s.apply(
        &ta.task,
        &json!({"op":"wb_write","key":"contract:api","mode":"set","content":"bad overwrite","expected_version":0}),
    )
    .unwrap();
    let ta3 = claim(&mut s, &ta.task);
    assert!(chat(&ta3).contains(r#""conflict":true"#) && chat(&ta3).contains(r#""actual_version":1"#));

    // Append, temporary delete, and resolve.
    s.apply(&ta.task, &json!({"op":"wb_write","key":"contract:api","mode":"append","content":"line 2"})).unwrap();
    claim(&mut s, &ta.task);
    s.apply(&ta.task, &json!({"op":"wb_write","key":"temp:scratch","mode":"set","content":"scratch"})).unwrap();
    claim(&mut s, &ta.task);
    s.apply(&ta.task, &json!({"op":"wb_write","key":"temp:scratch","mode":"delete"})).unwrap();
    claim(&mut s, &ta.task);
    s.apply(
        &ta.task,
        &json!({"op":"wb_write","key":"contract:api","mode":"resolve","content":"v1 payload\nline 2 [locked]"}),
    )
    .unwrap();
    claim(&mut s, &ta.task);

    // `tb` woke with `updated` and receives the transient Collaborative Whiteboard Digest.
    let tb2 = claim(&mut s, &tb.task);
    let tb2_chat = chat(&tb2);
    assert!(tb2_chat.contains("updated") && tb2_chat.contains("Collaborative Whiteboard Digest"));
    s.apply(&tb.task, &json!({"op":"wb_read","prefix":"contract:","since_seq":0})).unwrap();
    let tb3 = claim(&mut s, &tb.task);
    assert!(chat(&tb3).contains("line 2 [locked]") && chat(&tb3).contains("resolved"));

    // Finish `ta`, then `tb` waits on an unwritten key -> immediately wakes with `no_other_writers`.
    finish(&mut s, &ta.task, "producer done");
    s.apply(&tb.task, &json!({"op":"wb_wait","key":"never:written"})).unwrap();
    let tb4 = claim(&mut s, &tb.task);
    assert!(chat(&tb4).contains("no_other_writers"));
    finish(&mut s, &tb.task, "consumer done");

    // In-tree summarizer receives read-only `whiteboard` snapshot.
    let sum = turn(&mut s);
    assert_eq!(sum.kind, TurnKind::Reporter);
    let pkt = packet(&sum);
    let wb = pkt["whiteboard"].as_array().unwrap();
    assert_eq!(wb.len(), 1);
    assert_eq!(wb[0]["key"], "contract:api");
    assert_eq!(wb[0]["status"], "resolved");
    finish(&mut s, &sum.task, "round 1 summarized");

    // Whiteboard persists across continuation rounds and accepts user writes, then cleans up on delete.
    s.continue_tree(&sum.task, "round 2", None, false, &ModelSettings::default()).unwrap();
    s.user_wb_write(&root, "user:note", "set", Some("decision"), Some("approved by user"), None, &Value::Null).unwrap();
    let board = s.whiteboard(&root).unwrap();
    assert_eq!(board["entries"].as_array().unwrap().len(), 2);
    assert_eq!(s.task(&root).unwrap()["whiteboard"].as_array().unwrap().len(), 2);
    claim(&mut s, &sum.task);
    finish(&mut s, &sum.task, "round 2 done");
    s.delete(&root).unwrap();
    let remaining: i64 =
        s.db.query_row("SELECT count(*) FROM whiteboard_entries WHERE root=?1", [&root], |r| r.get(0)).unwrap();
    assert_eq!(remaining, 0);
}

#[test]
fn compaction_prepares_and_applies_checkpoint_and_reopens_legacy_sandbox_rows() {
    let home = Session::new();
    let mut s = home.open();
    let r_direct = s.submit("default", "direct mode").unwrap();
    assert!(s.task(&r_direct).unwrap().get("sandbox").is_none());

    claim(&mut s, &r_direct);
    s.request_tool(&r_direct, &json!({"op":"shell","command":"echo hi"})).unwrap();
    let _job = s.claim_tool_job().unwrap().unwrap();
    s.tool_result(&r_direct, Ok("hi")).unwrap();

    // Grow `r_direct`'s node_messages to >= 6 messages and verify prepare/apply compaction.
    for i in 0..3 {
        claim(&mut s, &r_direct);
        s.request_tool(&r_direct, &json!({"op":"shell","command":format!("echo step {i}")})).unwrap();
        let _ = s.claim_tool_job().unwrap().unwrap();
        s.tool_result(&r_direct, Ok("ok")).unwrap();
    }
    let before = claim(&mut s, &r_direct);
    let before_count = before.messages.len();
    assert!(before_count >= 6);
    let cjob = s.prepare_compaction(&r_direct).unwrap().unwrap();
    assert!(!cjob.middle.is_empty());
    s.apply_compaction(&r_direct, &cjob.snapshot, "condensed middle steps").unwrap();
    let after = claim(&mut s, &r_direct);
    assert!(after.messages.len() < before_count);
    assert!(chat(&after).contains("compacted_history") && chat(&after).contains("condensed middle steps"));
    finish(&mut s, &r_direct, "direct compacted done");

    // Pre-existing roots with stored sandbox='staged' or 'read_only' reopen cleanly and preserve policy & pending ops.
    let r_staged = s.submit_with_policy("default", "legacy staged", None, true).unwrap();
    claim(&mut s, &r_staged);
    s.request_tool(&r_staged, &json!({"op":"shell","command":"echo staged"})).unwrap();
    let aid = s.task(&r_staged).unwrap()["approval_id"].as_str().unwrap().to_owned();
    let r_ro = s.submit_with_policy("default", "legacy ro", None, false).unwrap();
    s.conn().execute("UPDATE root_policies SET sandbox='staged' WHERE root=?1", [&r_staged]).unwrap();
    s.conn().execute("UPDATE root_policies SET sandbox='read_only' WHERE root=?1", [&r_ro]).unwrap();
    drop(s);

    let mut reopened = home.open();
    let staged_view = reopened.task(&r_staged).unwrap();
    assert_eq!(staged_view["policy"], "review");
    assert!(staged_view.get("sandbox").is_none());
    assert_eq!(staged_view["approval_id"], aid);
    reopened.approve(&aid, true).unwrap();
    let job = reopened.claim_tool_job().unwrap().unwrap();
    assert_eq!(job.task, r_staged);
    reopened.tool_result_op(&job.op_id, Ok("staged")).unwrap();
    assert!(reopened.task(&r_ro).unwrap().get("sandbox").is_none());
}

#[test]
fn tree_continuation_skips_prompt_echo_nudges_repetition_and_keeps_compaction_pairs() {
    let home = Session::new();
    let mut s = home.open();
    let r = s.submit("default", "VERY_UNIQUE_INITIAL_PROMPT_MARKER").unwrap();
    let t0 = claim(&mut s, &r);
    assert!(chat(&t0).contains("VERY_UNIQUE_INITIAL_PROMPT_MARKER"));

    // Paginated read_file with distinct offsets must NOT re-echo the original prompt or fire repetition nudges.
    for offset in [1, 101, 201, 301] {
        s.request_tool(&r, &json!({"op":"read_file","path":"doc.md","offset":offset,"limit":100})).unwrap();
        let _ = s.claim_tool().unwrap().unwrap();
        s.tool_result(&r, Ok("page")).unwrap();
        let next = claim(&mut s, &r);
        let tail = next.messages.last().unwrap()["content"].as_str().unwrap();
        assert!(!tail.contains("Original request:"), "unexpected prompt echo: {tail}");
        assert!(!tail.contains("repeated similar"), "unexpected nudge during pagination: {tail}");
    }

    // Protocol error retries still focus cleanly without repeating the full prompt.
    s.reject_action(&r, "bad format").unwrap();
    let retry = claim(&mut s, &r);
    let retry_tail = retry.messages.last().unwrap()["content"].as_str().unwrap();
    assert!(retry_tail.contains("Continue task") && !retry_tail.contains("VERY_UNIQUE_INITIAL_PROMPT_MARKER"));

    // 4 consecutive read-only shell probes trigger a transient repetition nudge.
    let mut nudged = retry;
    for cmd in ["ls -la", "wc -l doc.md", "grep -n '#' doc.md", "cat doc.md | head -5"] {
        s.request_tool(&r, &json!({"op":"shell","command":cmd})).unwrap();
        let _ = s.claim_tool().unwrap().unwrap();
        s.tool_result(&r, Ok("out")).unwrap();
        nudged = claim(&mut s, &r);
    }
    assert!(nudged.messages.last().unwrap()["content"].as_str().unwrap().contains("repeated similar"));

    // An intervening edit_file resets the repetition detector cleanly.
    s.request_tool(&r, &json!({"op":"edit_file","path":"doc.md","old":"a","new":"b"})).unwrap();
    let _ = s.claim_tool().unwrap().unwrap();
    s.tool_result(&r, Ok("edited")).unwrap();
    let clean_after_edit = claim(&mut s, &r);
    assert!(!clean_after_edit.messages.last().unwrap()["content"].as_str().unwrap().contains("repeated similar"));

    // Compaction keeps head_keep == 1 on a root task so assistant/user tool pairs are never split.
    let cjob = s.prepare_compaction(&r).unwrap().unwrap();
    assert!(cjob.middle[0]["content"].as_str().unwrap().contains("read_file"));
}

#[test]
fn active_provider_and_multi_provider_root_snapshots_persist_across_restart() {
    let home = Session::new();
    let mut s = home.open();
    assert_eq!(s.active_provider().unwrap(), None);

    s.set_active_provider(Some("chatgpt")).unwrap();
    let gpt_settings =
        ModelSettings { provider: Some("chatgpt".into()), model: Some("gpt-5.4".into()), effort: Some("high".into()) };
    s.set_model_settings("chatgpt", &gpt_settings).unwrap();
    let root1 = s.submit_with_model("default", "gpt root", None, false, &gpt_settings).unwrap();

    // Switch session active provider and submit a second root under deepseek while root1 stays in flight.
    s.set_active_provider(Some("deepseek")).unwrap();
    let ds_settings = ModelSettings {
        provider: Some("deepseek".into()),
        model: Some("deepseek-flash".into()),
        effort: Some("medium".into()),
    };
    s.set_model_settings("deepseek", &ds_settings).unwrap();
    let root2 = s.submit_with_model("default", "deepseek root", None, false, &ds_settings).unwrap();
    drop(s);

    // Reopen across simulated restart: active_provider persists, and each root stays pinned to its snapshot.
    let mut s = home.open();
    s.recover().unwrap();
    assert_eq!(s.active_provider().unwrap().as_deref(), Some("deepseek"));

    let t1 = s.claim().unwrap().unwrap();
    let t2 = s.claim().unwrap().unwrap();
    let (turn1, turn2) = if t1.task == root1 { (t1, t2) } else { (t2, t1) };
    assert_eq!(turn1.task, root1);
    assert_eq!(turn2.task, root2);
    assert_eq!(turn1.settings.as_ref(), Some(&gpt_settings));
    assert_eq!(turn2.settings.as_ref(), Some(&ds_settings));

    // Handoff + reporter on root1 stay pinned to chatgpt even while active_provider is deepseek.
    handoff(&mut s, &root1, &[("a", "leaf a"), ("b", "leaf b")]).unwrap();
    let c1 = turn(&mut s);
    let c2 = turn(&mut s);
    assert_eq!(c1.settings.as_ref(), Some(&gpt_settings));
    assert_eq!(c2.settings.as_ref(), Some(&gpt_settings));
    finish(&mut s, &c1.task, "a ok");
    finish(&mut s, &c2.task, "b ok");
    let rep = turn(&mut s);
    assert_eq!(rep.kind, TurnKind::Reporter);
    assert_eq!(rep.settings.as_ref(), Some(&gpt_settings));
    finish(&mut s, &rep.task, "gpt done");

    // Clearing active_provider returns to None and preserves per-provider model overrides.
    s.set_active_provider(None).unwrap();
    assert_eq!(s.active_provider().unwrap(), None);
    assert_eq!(s.model_settings("chatgpt", None).unwrap(), gpt_settings);
    assert_eq!(s.model_settings("deepseek", None).unwrap(), ds_settings);
}

#[test]
fn approval_pages_split_a_batch_and_include_siblings() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit_with_policy("default", "review edits", None, true).unwrap();
    claim(&mut s, &root);
    handoff(&mut s, &root, &[("a", "first"), ("b", "second")]).unwrap();
    let a = turn(&mut s).task;
    let b = turn(&mut s).task;
    let edit = |path, text: String| json!({"op":"edit_file","path":path,"old":"","new":text});
    // Two large operations on the first child straddle the byte boundary. Include JSON escapes.
    let x = edit("x", "\n".repeat(1024 * 1024 - 64));
    let y = edit("y", "y".repeat(1280 * 1024));
    let z = edit("z", "z".into());
    let mut batch = ModelOutput::single(x.clone(), None, None);
    batch.actions.extend(ModelOutput::single(y.clone(), None, None).actions);
    s.apply_model_output(&a, &batch).unwrap();
    s.request_tool(&b, &z).unwrap();

    let first = s.task(&root).unwrap();
    let rows = first["pending_approvals"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["task"], a);
    assert_eq!(rows[0]["action"], x);
    assert_eq!(s.task(&a).unwrap()["action"], x, "status TASK_ID must show the exact operation under review");
    let after = first["pending_approval_cursor"].as_i64().unwrap();
    // Deciding the first operation between polls must not skip the other batch member.
    s.approve(rows[0]["approval_id"].as_str().unwrap(), true).unwrap();
    let second = s.task_page(&root, after).unwrap();
    let rows = second["pending_approvals"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!((&rows[0]["task"], &rows[0]["action"]), (&json!(a), &y));
    assert_eq!((&rows[1]["task"], &rows[1]["action"]), (&json!(b), &z));
    assert!(second["pending_approval_cursor"].is_null());
    for row in rows {
        s.approve(row["approval_id"].as_str().unwrap(), true).unwrap();
    }
    assert_eq!(s.task(&root).unwrap()["pending_approvals"], json!([]));
}

#[test]
fn approval_pages_cap_small_operations_by_row_count() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit_with_policy("default", "review", None, true).unwrap();
    let mut insert = s.db.prepare("INSERT INTO operations(id,task,action,state) VALUES (?1,?2,?3,'approval')").unwrap();
    for i in 0..=APPROVAL_PAGE_ROWS {
        insert.execute(params![i.to_string(), root, r#"{"op":"shell","command":"true"}"#]).unwrap();
    }
    drop(insert);
    let first = s.task(&root).unwrap();
    assert_eq!(first["pending_approvals"].as_array().unwrap().len(), APPROVAL_PAGE_ROWS);
    let second = s.task_page(&root, first["pending_approval_cursor"].as_i64().unwrap()).unwrap();
    assert_eq!(second["pending_approvals"].as_array().unwrap().len(), 1);
    assert_eq!(second["pending_approvals"][0]["approval_id"], APPROVAL_PAGE_ROWS.to_string());
    assert!(second["pending_approval_cursor"].is_null());
}

#[test]
fn parallel_batches_plan_steering_and_manual_compaction_work() {
    use crate::model::{ModelAction, ModelOutput};

    let home = Session::new();
    let mut s = home.open();

    // 1. Context prefix in handoff_context -> node_messages[0], update_plan, steer, manual compact.
    let ro_root = s
        .submit_with_full_options(
            "default",
            "Inspect bug cleanly",
            None,
            false,
            &ModelSettings::default(),
            Some("<instructions source=\"AGENTS.md\">\nBe careful.\n</instructions>"),
        )
        .unwrap();
    assert!(s.task(&ro_root).unwrap().get("sandbox").is_none());
    let first_turn = claim(&mut s, &ro_root);
    assert_eq!(first_turn.messages[0]["content"], "<instructions source=\"AGENTS.md\">\nBe careful.\n</instructions>");
    assert!(first_turn.messages[1]["content"].as_str().unwrap().contains("Inspect bug cleanly"));

    // Mid-turn steer queues durably, shows in task view, and is injected into history on next claim.
    s.steer(&ro_root, "Also check src/lib.rs").unwrap();
    assert_eq!(s.task(&ro_root).unwrap()["pending_steerings"], 1);

    // Parallel batch mixing read_file + update_plan + edit_file (auto mode): read-only starts first, mutating waits.
    let batch_out = ModelOutput {
        actions: vec![
            ModelAction {
                action: json!({"op":"read_file","path":"a.rs"}),
                call_id: Some("c1".into()),
                fc_id: None,
                raw_arguments: None,
            },
            ModelAction {
                action: json!({"op":"read_file","path":"b.rs"}),
                call_id: Some("c2".into()),
                fc_id: None,
                raw_arguments: None,
            },
            ModelAction {
                action: json!({"op":"update_plan","plan":[{"step":"Inspect","status":"in_progress"},{"step":"Report","status":"pending"}]}),
                call_id: Some("c3".into()),
                fc_id: None,
                raw_arguments: None,
            },
            ModelAction {
                action: json!({"op":"shell","command":"echo check"}),
                call_id: Some("c4".into()),
                fc_id: None,
                raw_arguments: None,
            },
        ],
        commentary: None,
        reasoning_summary: None,
        meta: None,
        usage: None,
    };
    s.apply_model_output(&ro_root, &batch_out).unwrap();
    assert_eq!(s.task(&ro_root).unwrap()["plan"][0]["step"], "Inspect");

    // Both read_file jobs claim concurrently while shell waits behind them!
    let j1 = s.claim_tool_job().unwrap().unwrap();
    let j2 = s.claim_tool_job().unwrap().unwrap();
    assert_eq!(j1.action["op"], "read_file");
    assert_eq!(j2.action["op"], "read_file");
    assert!(s.claim_tool_job().unwrap().is_none(), "mutating shell must wait for read_file ops");
    s.tool_result_op(&j1.op_id, Ok("A")).unwrap();
    s.tool_result_op(&j2.op_id, Ok("B")).unwrap();

    let j3 = s.claim_tool_job().unwrap().unwrap();
    assert_eq!(j3.action["op"], "shell");
    assert!(s.claim_tool_job().unwrap().is_none());
    s.tool_result_op(&j3.op_id, Ok("SHELL_OK")).unwrap();

    // Next claim receives batch_results in order AND consumed steering note!
    let next_turn = claim(&mut s, &ro_root);
    let joined: String = next_turn.messages.iter().filter_map(|m| m["content"].as_str()).collect::<Vec<_>>().join("\n");
    assert!(joined.contains("\"batch_results\"") && joined.contains("\"A\"") && joined.contains("\"Plan updated\""));
    assert!(joined.contains("\"steering\":true") && joined.contains("Also check src/lib.rs"));
    assert!(s.task(&ro_root).unwrap()["pending_steerings"].is_null());

    // Add one more round trip so settled node has >= 4 messages for manual compaction, then compact while settled.
    s.apply_model_output(&ro_root, &ModelOutput::single(json!({"op":"read_file","path":"c.rs"}), None, None)).unwrap();
    let j4 = s.claim_tool_job().unwrap().unwrap();
    s.tool_result_op(&j4.op_id, Ok("C")).unwrap();
    let _ = claim(&mut s, &ro_root);
    finish(&mut s, &ro_root, "verified");
    let cjob = s.prepare_manual_compaction(&ro_root).unwrap();
    assert!(!cjob.middle.is_empty());
    s.apply_compaction(&cjob.task, &cjob.snapshot, "manual summary").unwrap();
    assert_eq!(s.task(&ro_root).unwrap()["status"], "done");

    // 2. Multi-approval batch under --review: deny cascades to remaining batch items cleanly.
    let rev_root = s.submit_with_policy("default", "review batch", None, true).unwrap();
    claim(&mut s, &rev_root);
    let rev_batch = ModelOutput {
        actions: vec![
            ModelAction {
                action: json!({"op":"edit_file","path":"x.txt","old":"","new":"1"}),
                call_id: None,
                fc_id: None,
                raw_arguments: None,
            },
            ModelAction {
                action: json!({"op":"shell","command":"echo 2"}),
                call_id: None,
                fc_id: None,
                raw_arguments: None,
            },
        ],
        commentary: None,
        reasoning_summary: None,
        meta: None,
        usage: None,
    };
    s.apply_model_output(&rev_root, &rev_batch).unwrap();
    let tv1 = s.task(&rev_root).unwrap();
    assert_eq!(tv1["status"], "approval");
    let aid1 = tv1["approval_id"].as_str().unwrap().to_owned();
    s.approve(&aid1, true).unwrap();
    // Second op still needs approval -> task remains approval with new approval_id!
    let tv2 = s.task(&rev_root).unwrap();
    assert_eq!(tv2["status"], "approval");
    let aid2 = tv2["approval_id"].as_str().unwrap().to_owned();
    assert_ne!(aid1, aid2);
    s.approve(&aid2, false).unwrap();
    // Next turn wakes with batch_results reflecting executed/denied state (edit_file didn't start because approval blocked, or ran after deny).
    let after_deny = claim(&mut s, &rev_root);
    assert!(chat(&after_deny).contains("\"batch_results\""));
}

fn history_rows(s: &Store, task_or_agent: &str, is_tree: bool) -> Vec<(String, String, Option<String>)> {
    let (sql, owner): (&str, &str) = if is_tree {
        ("SELECT role,content,meta FROM node_messages WHERE task=?1 ORDER BY rowid", task_or_agent)
    } else {
        ("SELECT role,content,meta FROM messages WHERE agent=?1 ORDER BY rowid", task_or_agent)
    };
    let mut q = s.db.prepare(sql).unwrap();
    q.query_map([owner], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap()
}

fn seed_history(s: &Store, task_or_agent: &str, is_tree: bool, history: &[(String, String)]) {
    for (role, content) in history {
        let (sql, owner) = if is_tree {
            ("INSERT INTO node_messages(task,role,content) VALUES (?1,?2,?3)", task_or_agent)
        } else {
            ("INSERT INTO messages(agent,role,content) VALUES (?1,?2,?3)", task_or_agent)
        };
        s.db.execute(sql, rusqlite::params![owner, role, content]).unwrap();
    }
}

fn tool_batch(actions: Vec<Value>) -> crate::model::ModelOutput {
    crate::model::ModelOutput {
        actions: actions
            .into_iter()
            .map(|action| crate::model::ModelAction { action, call_id: None, fc_id: None, raw_arguments: None })
            .collect(),
        commentary: None,
        reasoning_summary: None,
        meta: None,
        usage: None,
    }
}

fn single_request(path: &str) -> String {
    json!({"op":"read_file","path":path}).to_string()
}

fn single_result(value: &str) -> String {
    json!({"task":"t","tool":"read_file","ok":true,"result":value}).to_string()
}

fn batch_request(paths: &[&str]) -> String {
    json!({"batch": paths.iter().map(|p| json!({"op":"read_file","path":p})).collect::<Vec<_>>()}).to_string()
}

fn batch_result(values: &[&str]) -> String {
    let items: Vec<Value> =
        values.iter().map(|v| json!({"task":"t","tool":"read_file","ok":true,"result":v})).collect();
    json!({"batch_results": items}).to_string()
}

/// Prompt, parallel batches (one recorded as a single multi-result message, one as several result
/// messages), a pending action. Both selection boundaries land inside tool traffic for this shape.
fn batch_boundary_history() -> Vec<(String, String)> {
    vec![
        ("user".into(), "seeded batch prompt".into()),
        ("assistant".into(), batch_request(&["a.rs", "b.rs"])),
        ("user".into(), batch_result(&["A", "B"])),
        ("assistant".into(), batch_request(&["c.rs", "d.rs", "e.rs"])),
        ("user".into(), single_result("C")),
        ("user".into(), single_result("D")),
        ("user".into(), single_result("E")),
        ("assistant".into(), single_request("f.rs")),
        ("user".into(), single_result("F")),
        ("assistant".into(), batch_request(&["g.rs", "h.rs"])),
        ("user".into(), batch_result(&["G", "H"])),
        ("assistant".into(), single_request("i.rs")),
    ]
}

#[test]
fn compaction_slice_keeps_multi_result_tool_batches_whole_for_nodes_and_legacy() {
    let seeded = batch_boundary_history();
    let messages: Vec<Value> = seeded.iter().map(|(role, content)| json!({"role": role, "content": content})).collect();

    // Both boundaries must leave every assistant request together with all of its result messages.
    let (head_keep, tail_keep, mid_end) = compute_compaction_slice(&messages).unwrap();
    assert_eq!((head_keep, tail_keep, mid_end), (1, 5, 7));
    let mut blocks = Vec::new();
    let mut i = 0;
    while i < messages.len() {
        if messages[i]["role"] == "assistant" {
            let start = i;
            i += 1;
            while i < messages.len() && messages[i]["role"] == "user" {
                i += 1;
            }
            blocks.push((start, i - 1));
        } else {
            i += 1;
        }
    }
    for (start, end) in blocks {
        let kept_head = end < head_keep;
        let dropped = start >= head_keep && end < mid_end;
        let kept_tail = start >= mid_end;
        assert!(kept_head || dropped || kept_tail, "tool batch {start}..={end} was split by ({head_keep},{mid_end})");
    }

    // Without a preceding prompt the nominal head cut is between individual batch results.
    let (head, _, _) = compute_compaction_slice(&messages[3..]).unwrap();
    assert_eq!(head, 0);

    // Node and legacy histories share the selection: seed both tables with the same shape.
    let home = Session::new();
    let mut s = home.open();
    let tree_root = s.submit("default", "seeded node prompt").unwrap();
    let legacy_root = legacy(&mut s, "default", "seeded legacy prompt").unwrap();
    seed_history(&s, &tree_root, true, &seeded);
    seed_history(&s, "default", false, &seeded);

    let node_job = s.prepare_manual_compaction(&tree_root).unwrap();
    let legacy_job = s.prepare_manual_compaction(&legacy_root).unwrap();
    assert_eq!(node_job.middle, legacy_job.middle);
    assert_eq!(node_job.middle.first().unwrap()["content"], seeded[1].1);
    assert_eq!(node_job.middle.last().unwrap()["content"], seeded[6].1);
    assert!(node_job.middle.iter().any(|m| m["content"].as_str().is_some_and(|c| c.contains("D"))));

    s.apply_compaction(&legacy_job.task, &legacy_job.snapshot, "seeded legacy summary").unwrap();
    let rows = history_rows(&s, "default", false);
    assert_eq!(rows.len(), seeded.len() - legacy_job.middle.len() + 1);
    assert_eq!(rows[0].1, seeded[0].1);
    assert!(rows[1].1.contains("seeded legacy summary") && rows[1].1.contains("\"dropped_messages\":6"));
    assert_eq!(rows[2].1, seeded[7].1);
    assert_eq!(rows.last().unwrap().1, seeded[11].1);
}

#[test]
fn manual_compaction_snapshot_survives_pending_approval_and_late_tool_result() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit_with_policy("default", "snapshot compaction prompt", None, true).unwrap();
    for (paths, labels) in [
        (vec!["one.rs", "two.rs"], ["page one", "page two"]),
        (vec!["three.rs", "four.rs"], ["page three", "page four"]),
    ] {
        claim(&mut s, &root);
        let actions = paths.iter().map(|path| json!({"op":"read_file","path":path})).collect::<Vec<_>>();
        s.apply_model_output(&root, &tool_batch(actions)).unwrap();
        for label in labels {
            let job = s.claim_tool_job().unwrap().unwrap();
            s.tool_result_op(&job.op_id, Ok(label)).unwrap();
        }
    }
    claim(&mut s, &root);
    let meta = json!({"call_id":"pending-edit", "raw_arguments":"{\"path\":\"notes.txt\"}"});
    s.request_tool_with_meta(&root, &json!({"op":"edit_file","path":"notes.txt","old":"","new":"body"}), Some(&meta))
        .unwrap();
    assert_eq!(s.task(&root).unwrap()["status"], "approval");
    assert_eq!(history_rows(&s, &root, true).len(), 6);

    // The summary is computed asynchronously while the approval is still pending.
    let job = s.prepare_manual_compaction(&root).unwrap();
    assert_eq!(job.middle.len(), 4);
    assert_eq!(s.task(&root).unwrap()["status"], "approval");

    let approval = s.task(&root).unwrap()["approval_id"].as_str().unwrap().to_owned();
    s.approve(&approval, true).unwrap();
    let tool = s.claim_tool_job().unwrap().unwrap();
    assert_eq!(tool.action["op"], "edit_file");
    s.tool_result_op(&tool.op_id, Ok("late edited receipt")).unwrap();
    assert_eq!(s.task(&root).unwrap()["status"], "queued");

    s.apply_compaction(&root, &job.snapshot, "compacted approval snapshot").unwrap();
    let rows = history_rows(&s, &root, true);
    assert_eq!(rows.len(), 4);
    assert!(rows[0].1.contains("snapshot compaction prompt"));
    assert!(rows[1].1.contains("compacted_history") && rows[1].1.contains("compacted approval snapshot"));
    assert!(rows[2].1.contains("edit_file"));
    assert_eq!(rows[2].2, Some(meta.to_string()));
    assert!(rows[3].1.contains("late edited receipt"));
    assert!(!rows.iter().any(|r| r.1.contains("page one")));
    let turn = claim(&mut s, &root);
    assert!(chat(&turn).contains("late edited receipt") && !chat(&turn).contains("page one"));
    finish(&mut s, &root, "compaction snapshot verified");
}

fn grow_compactable_history(s: &mut Store, root: &str) {
    for i in 0..3 {
        claim(s, root);
        s.request_tool(root, &json!({"op":"shell","command":format!("echo {i}")})).unwrap();
        let job = s.claim_tool_job().unwrap().unwrap();
        s.tool_result_op(&job.op_id, Ok("step ok")).unwrap();
    }
}

#[test]
fn stale_compaction_work_never_rewrites_history_or_reservations() {
    let home = Session::new();
    let mut s = home.open();

    // Automatic compaction cancelled mid-flight: no summary may land.
    let root = s.submit("default", "stale auto prompt").unwrap();
    grow_compactable_history(&mut s, &root);
    claim(&mut s, &root);
    let auto = s.prepare_compaction(&root).unwrap().unwrap();
    s.cancel(&root).unwrap();
    let after_cancel = history_rows(&s, &root, true);
    assert!(!s.apply_compaction(&root, &auto.snapshot, "late auto summary").unwrap());
    assert_eq!(history_rows(&s, &root, true), after_cancel);

    // Manual compaction whose task stopped: no summary may land and no reservation may leak.
    let stopped = s.submit("default", "stale manual prompt").unwrap();
    grow_compactable_history(&mut s, &stopped);
    let manual = s.prepare_manual_compaction(&stopped).unwrap();
    s.cancel(&stopped).unwrap();
    let after_cancel = history_rows(&s, &stopped, true);
    assert!(!s.apply_compaction(&stopped, &manual.snapshot, "late manual summary").unwrap());
    assert_eq!(history_rows(&s, &stopped, true), after_cancel);
    let reserved: bool =
        s.db.query_row("SELECT model_reserved=1 FROM tasks WHERE id=?1", [&stopped], |r| r.get(0)).unwrap();
    assert!(!reserved, "a discarded manual compaction must release its own reservation");

    // Another generation dominates: its reservation and history stay untouched.
    let moved = s.submit("default", "other generation prompt").unwrap();
    grow_compactable_history(&mut s, &moved);
    let manual = s.prepare_manual_compaction(&moved).unwrap();
    s.recover().unwrap();
    let new_manual = s.prepare_manual_compaction(&moved).unwrap();
    assert_eq!(manual.middle, new_manual.middle);
    let during = history_rows(&s, &moved, true);
    assert!(!s.apply_compaction(&moved, &manual.snapshot, "obsolete manual").unwrap());
    assert_eq!(history_rows(&s, &moved, true), during);
    assert!(s.claim().unwrap().is_none());
    assert!(s.apply_compaction(&moved, &new_manual.snapshot, "current manual").unwrap());

    grow_compactable_history(&mut s, &moved);
    claim(&mut s, &moved);
    let auto = s.prepare_compaction(&moved).unwrap().unwrap();
    s.recover().unwrap();
    claim(&mut s, &moved);
    let new_auto = s.prepare_compaction(&moved).unwrap().unwrap();
    assert_eq!(auto.middle, new_auto.middle);
    let during = history_rows(&s, &moved, true);
    assert!(!s.apply_compaction(&moved, &auto.snapshot, "obsolete auto").unwrap());
    assert_eq!(history_rows(&s, &moved, true), during);
    assert!(s.claim().unwrap().is_none());
    assert!(s.apply_compaction(&moved, &new_auto.snapshot, "current auto").unwrap());
    assert!(chat(&claim(&mut s, &moved)).contains("current auto"));
}

#[test]
fn legacy_compaction_replaces_only_snapshot_range_and_keeps_meta_and_later_appends() {
    let home = Session::new();
    let mut s = home.open();
    let task = legacy(&mut s, "default", "legacy seed prompt").unwrap();
    let seeded: Vec<(String, String)> = (0..10)
        .map(|i| ((if i % 2 == 0 { "user" } else { "assistant" }).to_string(), format!("legacy message {i}")))
        .collect();
    seed_history(&s, "default", false, &seeded);
    let tail_meta = json!({"origin":"tail"}).to_string();
    s.db.execute("UPDATE messages SET meta=?1 WHERE agent='default' AND content='legacy message 6'", [&tail_meta])
        .unwrap();

    let job = s.prepare_manual_compaction(&task).unwrap();
    assert_eq!(job.middle.len(), 4);
    let late_meta = json!({"origin":"late"}).to_string();
    s.db.execute(
        "INSERT INTO messages(agent,role,content,meta) VALUES ('default','user','late legacy tool result',?1)",
        [&late_meta],
    )
    .unwrap();
    s.apply_compaction(&task, &job.snapshot, "legacy snapshot summary").unwrap();

    let rows = history_rows(&s, "default", false);
    assert_eq!(rows.len(), seeded.len() - job.middle.len() + 2);
    assert_eq!(rows[0].1, "legacy message 0");
    assert!(rows[1].1.contains("legacy snapshot summary") && rows[1].1.contains("\"dropped_messages\":4"));
    for dropped in ["legacy message 1", "legacy message 2", "legacy message 3", "legacy message 4"] {
        assert!(!rows.iter().any(|r| r.1 == dropped), "{dropped} should have been summarized away");
    }
    for kept in 5..=9 {
        assert!(rows.iter().any(|r| r.1 == format!("legacy message {kept}")), "message {kept} should be kept");
    }
    assert_eq!(rows.iter().find(|r| r.1 == "legacy message 6").unwrap().2.as_deref(), Some(tail_meta.as_str()));
    assert_eq!(rows.last().unwrap().1, "late legacy tool result");
    assert_eq!(rows.last().unwrap().2.as_deref(), Some(late_meta.as_str()));
}

#[test]
fn overlapping_legacy_compactions_preserve_the_winning_checkpoint_and_requeue_auto() {
    let home = Session::new();
    let mut s = home.open();
    let a = legacy(&mut s, "default", "auto").unwrap();
    let b = legacy(&mut s, "default", "manual").unwrap();
    seed_history(&s, "default", false, &batch_boundary_history());
    claim(&mut s, &a);
    let auto = s.prepare_compaction(&a).unwrap().unwrap();
    let manual = s.prepare_manual_compaction(&b).unwrap();
    assert!(s.apply_compaction(&b, &manual.snapshot, "winning checkpoint").unwrap());
    let winning = history_rows(&s, "default", false);
    assert!(!s.apply_compaction(&a, &auto.snapshot, "obsolete").unwrap());
    assert_eq!(history_rows(&s, "default", false), winning);
    assert!(chat(&claim(&mut s, &a)).contains("winning checkpoint"));
}

#[test]
fn evidence_pages_reconstruct_oversized_multibyte_action_and_result() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit_root("default", "large evidence", None, false, true).unwrap();
    let op = id();
    let mut command = String::from("echo ");
    while command.len() < 2 * 1024 * 1024 {
        command.push_str("é\"\\\n\t");
    }
    let action = json!({"op":"shell", "command":command});
    let mut result = String::new();
    while result.len() < 9 * 1024 * 1024 {
        result.push_str("🦀é\"\\\n\t\0<&>");
    }
    s.db.execute(
        "INSERT INTO operations(id,task,action,state,ok,result,round) VALUES (?1,?2,?3,'done',1,?4,1)",
        params![op, root, action.to_string(), result],
    )
    .unwrap();

    let first = s.evidence_page(&root, None).unwrap();
    let stable = first["next"].as_str().expect("oversized evidence must continue").to_owned();
    assert_eq!(
        s.evidence_page(&root, Some(&stable)).unwrap(),
        s.evidence_page(&root, Some(&stable)).unwrap(),
        "the same opaque cursor must resume deterministically"
    );

    let mut cursor = None;
    let mut action_text = String::new();
    let mut result_text = String::new();
    let mut pages = 0usize;
    loop {
        let page = s.evidence_page(&root, cursor.as_deref()).unwrap();
        let wire = serde_json::to_vec(&page).unwrap();
        assert!(wire.len() <= EVIDENCE_PAGE_BYTES, "page grew to {} bytes", wire.len());
        assert_eq!(page["id"], root);
        assert_eq!(page["root"], root);
        assert_eq!(page["round"], 1);
        for entry in page["entries"].as_array().unwrap() {
            assert_eq!(entry["op"], op);
            assert_eq!(entry["task"], root);
            assert_eq!(entry["root"], root);
            assert_eq!(entry["round"], 1);
            assert_eq!(entry["ok"], true);
            if let Some(fragment) = entry.get("action").and_then(Value::as_object) {
                action_text.push_str(fragment["text"].as_str().unwrap());
            }
            if let Some(fragment) = entry.get("result").and_then(Value::as_object) {
                result_text.push_str(fragment["text"].as_str().unwrap());
            }
        }
        pages += 1;
        assert!(pages < 100, "evidence pagination did not terminate");
        cursor = page["next"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
        assert!(!cursor.as_deref().unwrap().contains(root.as_str()), "cursor should be opaque");
        assert!(!cursor.as_deref().unwrap().contains(op.as_str()), "cursor should be opaque");
    }
    assert!(pages > 8, "expected many pages, got {pages}");
    assert_eq!(action_text, action.to_string());
    assert_eq!(serde_json::from_str::<Value>(&action_text).unwrap(), action);
    assert_eq!(result_text, result);
    assert!(s.evidence_page(&root, Some("not-a-cursor")).is_err());

    // The short status projection keeps the receipt but not the unbounded payload.
    let status = s.task(&root).unwrap();
    assert!(serde_json::to_vec(&status).unwrap().len() < 2 * 1024 * 1024);
    let receipt = &status["evidence"][0];
    assert_eq!(receipt["ok"], true);
    assert_eq!(receipt["action"]["op"], "shell");
    assert_eq!(receipt["result_truncated"], true);
    assert_eq!(receipt["truncated"], true);
    assert!(receipt["result"].as_str().unwrap().ends_with('…'));
    assert_eq!(status["status_truncated"], true);
}

#[test]
fn evidence_page_identifies_verify_retries_with_durable_task_root_and_round() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit_root("default", "checked work", Some("exact command"), false, true).unwrap();
    let action = json!({"op":"verify", "command":"exact command"});
    let mut ids = Vec::new();
    for (ok, result) in [(false, "first failure"), (true, "second success")] {
        let op = id();
        ids.push(op.clone());
        s.db.execute(
            "INSERT INTO operations(id,task,action,state,ok,result,round) VALUES (?1,?2,?3,'done',?4,?5,1)",
            params![op, root, action.to_string(), ok, result],
        )
        .unwrap();
    }
    let page = s.evidence_page(&root, None).unwrap();
    let entries = page["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    let mut seen = Vec::new();
    for entry in entries {
        assert_eq!(entry["task"], root);
        assert_eq!(entry["root"], root);
        assert_eq!(entry["round"], 1);
        seen.push(entry["op"].as_str().unwrap().to_owned());
        let action_text = entry["action"]["text"].as_str().unwrap();
        assert_eq!(serde_json::from_str::<Value>(action_text).unwrap(), action);
    }
    assert_eq!(seen, ids);
    assert_ne!(seen[0], seen[1]);
    assert_eq!(page["next"], Value::Null);
    assert_eq!(page["complete"], true);
}

#[test]
fn evidence_cursor_keeps_original_verify_owner_and_round_after_continuation() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit_root("default", "first", None, false, true).unwrap();
    claim(&mut s, &root);
    handoff(&mut s, &root, &[("worker", "work")]).unwrap();
    let leaf = turn(&mut s).task;
    finish(&mut s, &leaf, "ready");
    s.continue_tree(&leaf, "second", Some("same check"), false, &ModelSettings::default()).unwrap();
    claim(&mut s, &leaf);
    finish(&mut s, &leaf, "ready again");
    assert_eq!(s.claim_tool().unwrap().unwrap().0, leaf);
    let large = "😀\0".repeat(EVIDENCE_PAYLOAD_BYTES / 3);
    s.tool_result(&leaf, Ok(&large)).unwrap();
    let first = s.evidence_page(&root, None).unwrap();
    let c = first["next"].as_str().unwrap();
    let second = s.evidence_page(&root, Some(c)).unwrap();
    assert!(s.evidence_page(&leaf, Some(c)).is_err());
    let receipt = &s.task(&root).unwrap()["evidence"][0];
    assert_eq!(receipt["round"], 2);
    assert_eq!(receipt["task"], leaf);
    assert_eq!(receipt["id"], second["entries"][0]["op"]);
    s.continue_tree(&leaf, "third", Some("same check"), false, &ModelSettings::default()).unwrap();
    assert_eq!(s.evidence_page(&root, Some(c)).unwrap(), second);
    assert_eq!(second["round"], 2);
    assert_eq!(second["entries"][0]["root"], root);
    assert_eq!(second["next"], Value::Null);
    let reconstructed = first["entries"][0]["result"]["text"].as_str().unwrap().to_owned()
        + second["entries"][0]["result"]["text"].as_str().unwrap();
    assert!(reconstructed == large);
    let fresh = s.evidence_page(&root, None).unwrap();
    assert_eq!(fresh["round"], 3);
    assert_eq!(fresh["entries"], json!([]));
}

#[test]
fn observation_masking_compresses_old_large_tool_outputs_without_splitting_pairs() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit("default", "mask test").unwrap();
    let mut turn_now = claim(&mut s, &root);

    // Emit 8 turns with large (>2 KiB) outputs (6 single + 1 batch + 1 tail).
    let big_ok = "line_data_".repeat(300); // 3000 bytes
    let big_err = format!(
        "header error info {}\n...middle {}\nfinal root cause traceback line",
        "a".repeat(500),
        "b".repeat(2000)
    );
    for idx in 0..8 {
        if idx == 1 {
            let batch_out = ModelOutput {
                actions: vec![
                    crate::model::ModelAction {
                        action: json!({"op":"read_file","path":"batch_a.rs"}),
                        call_id: Some("b1".into()),
                        fc_id: None,
                        raw_arguments: None,
                    },
                    crate::model::ModelAction {
                        action: json!({"op":"read_file","path":"batch_b.rs"}),
                        call_id: Some("b2".into()),
                        fc_id: None,
                        raw_arguments: None,
                    },
                ],
                commentary: None,
                reasoning_summary: None,
                meta: None,
                usage: None,
            };
            s.apply_model_output(&root, &batch_out).unwrap();
            let j1 = s.claim_tool_job().unwrap().unwrap();
            let j2 = s.claim_tool_job().unwrap().unwrap();
            s.tool_result_op(&j1.op_id, Ok(&big_ok)).unwrap();
            s.tool_result_op(&j2.op_id, Err(&big_err)).unwrap();
        } else {
            s.request_tool(&root, &json!({"op":"read_file","path":format!("f{idx}.rs")})).unwrap();
            let _ = s.claim_tool().unwrap().unwrap();
            if idx == 2 {
                s.tool_result(&root, Err(&big_err)).unwrap();
            } else {
                s.tool_result(&root, Ok(&big_ok)).unwrap();
            }
        }
        turn_now = claim(&mut s, &root);
    }

    assert!(has_maskable_observations(&turn_now.messages));
    assert!(s.apply_observation_masking(&root).unwrap());
    // Re-applying immediately is idempotent -> returns false when nothing remains maskable.
    turn_now = claim(&mut s, &root);
    assert!(!has_maskable_observations(&turn_now.messages));
    assert!(!s.apply_observation_masking(&root).unwrap());

    // Old single & batch entries are masked while preserving failure tails; tail entries stay full.
    let joined = chat(&turn_now);
    assert!(joined.contains("[masked read_file (batch_a.rs) output"));
    assert!(joined.contains("[masked failed read_file (batch_b.rs) output"));
    assert!(joined.contains("final root cause traceback line"));
    assert!(joined.contains("[masked failed read_file (f2.rs) output"));
    // Recent tail message (f7.rs) stays unmasked at full length.
    let f7_pos = turn_now.messages.iter().rposition(|m| m["content"].as_str().unwrap().contains("f7.rs")).unwrap();
    let f7_res = turn_now.messages[f7_pos + 1]["content"].as_str().unwrap();
    assert!(!f7_res.contains("[masked "));
}

#[test]
fn multi_pattern_execution_nudges_and_tail_reminders_fire_cleanly() {
    // 1. Consecutive edit failures -> advice to re-read LINE:HASH and use edit_lines.
    let edit_fails = vec![
        json!({"role":"assistant","content":r#"{"op":"edit_file","path":"a.rs","old":"x","new":"y"}"#}),
        json!({"role":"user","content":r#"{"tool":"edit_file","ok":false,"result":"not found"}"#}),
        json!({"role":"assistant","content":r#"{"op":"apply_patch","patch":"..."}"#}),
        json!({"role":"user","content":r#"{"tool":"apply_patch","ok":false,"result":"hunk failed"}"#}),
    ];
    assert!(execution_nudge(&edit_fails).unwrap().contains("edit_lines"));

    // 2. Consecutive shell failures -> inspect diagnostics & root cause.
    let shell_fails = vec![
        json!({"role":"assistant","content":r#"{"op":"shell","command":"cargo test a"}"#}),
        json!({"role":"user","content":r#"{"tool":"shell","ok":false,"result":"fail"}"#}),
        json!({"role":"assistant","content":r#"{"op":"shell","command":"cargo test b"}"#}),
        json!({"role":"user","content":r#"{"tool":"shell","ok":false,"result":"fail"}"#}),
        json!({"role":"assistant","content":r#"{"op":"shell","command":"cargo test c"}"#}),
        json!({"role":"user","content":r#"{"tool":"shell","ok":false,"result":"fail"}"#}),
    ];
    assert!(execution_nudge(&shell_fails).unwrap().contains("root cause"));

    // 3. Batch duplicate probe loop -> fires "repeated similar".
    let batch_dup = vec![
        json!({"role":"assistant","content":r#"{"batch":[{"op":"read_file","path":"a.rs"}]}"#}),
        json!({"role":"user","content":r#"{"batch_results":[{"tool":"read_file","ok":true,"result":"1:00|a"}]}"#}),
        json!({"role":"assistant","content":r#"{"batch":[{"op":"read_file","path":"a.rs"}]}"#}),
        json!({"role":"user","content":r#"{"batch_results":[{"tool":"read_file","ok":true,"result":"1:00|a"}]}"#}),
    ];
    assert!(execution_nudge(&batch_dup).unwrap().contains("repeated similar"));

    // 4. Tail reminder on unverified edit, cleared by passing shell.
    let mut edited = vec![
        json!({"role":"assistant","content":r#"{"op":"edit_lines","path":"a.rs","edits":[{"mode":"replace","start":"1:00","content":"b"}]}"#}),
        json!({"role":"user","content":r#"{"tool":"edit_lines","ok":true,"result":"Updated"}"#}),
    ];
    assert!(execution_nudge(&edited).unwrap().contains("without a subsequent passing check"));
    edited.push(json!({"role":"assistant","content":r#"{"op":"shell","command":"cargo test"}"#}));
    edited.push(json!({"role":"user","content":r#"{"tool":"shell","ok":true,"result":"ok"}"#}));
    assert!(execution_nudge(&edited).is_none());
}

#[test]
fn pre_completion_check_bounces_once_after_failed_shell_then_allows_second_finish() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit("default", "verify bounce").unwrap();
    claim(&mut s, &root);

    // Run a failing shell command, then try to call `finish`.
    s.request_tool(&root, &json!({"op":"shell","command":"cargo test"})).unwrap();
    let _ = s.claim_tool().unwrap().unwrap();
    s.tool_result(&root, Err("1 test failed")).unwrap();
    claim(&mut s, &root);
    finish(&mut s, &root, "claiming done prematurely");

    // Task must NOT settle on the first finish; instead it gets a one-shot pre_completion_check bounce.
    assert_eq!(s.task(&root).unwrap()["status"], "queued");
    let after_bounce = claim(&mut s, &root);
    let last_msg = after_bounce.messages.last().unwrap()["content"].as_str().unwrap();
    assert!(last_msg.contains("pre_completion_check"));

    // Calling `finish` a second time settles cleanly (allows honest blocker reporting).
    finish(&mut s, &root, "blocked on test failure");
    assert_eq!(s.task(&root).unwrap()["status"], "done");
    assert_eq!(s.task(&root).unwrap()["result"], "blocked on test failure");
}

#[test]
fn check_repair_receives_bounded_prior_leaf_results_and_prior_attempts_without_private_history() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit_checked("default", "build feature", Some("cargo test")).unwrap();
    claim(&mut s, &root);
    s.request_tool(&root, &json!({"op":"shell","command":"echo PRIVATE_SHELL_SECRET"})).unwrap();
    let _ = s.claim_tool().unwrap().unwrap();
    s.tool_result(&root, Ok("PRIVATE_OUTPUT_SECRET")).unwrap();
    claim(&mut s, &root);
    handoff(&mut s, &root, &[("worker", "implement")]).unwrap();
    let child = turn(&mut s);
    finish(&mut s, &child.task, "implemented X");

    // Attempt 1 fails -> repair 1 gets prior_leaf_results, no prior_attempts yet.
    assert_eq!(s.claim_tool().unwrap().unwrap().0, root);
    s.tool_result(&root, Err("fail attempt 1 marker")).unwrap();
    let repair1 = turn(&mut s);
    let ctx1: Value = serde_json::from_str(repair1.messages[0]["content"].as_str().unwrap()).unwrap();
    assert_eq!(ctx1["attempt"], 1);
    assert_eq!(ctx1["prior_leaf_results"][0]["result"], "implemented X");
    assert!(ctx1.get("prior_attempts").is_none());
    assert!(!chat(&repair1).contains("PRIVATE_SHELL_SECRET"));
    finish(&mut s, &repair1.task, "attempted fix 1");

    // Attempt 2 fails -> repair 2 gets both prior_leaf_results and prior_attempts tail!
    assert_eq!(s.claim_tool().unwrap().unwrap().0, root);
    s.tool_result(&root, Err("fail attempt 2 marker")).unwrap();
    let repair2 = turn(&mut s);
    let ctx2: Value = serde_json::from_str(repair2.messages[0]["content"].as_str().unwrap()).unwrap();
    assert_eq!(ctx2["attempt"], 2);
    assert_eq!(ctx2["prior_attempts"][0]["attempt"], 1);
    assert!(ctx2["prior_attempts"][0]["tail"].as_str().unwrap().contains("fail attempt 1 marker"));
    assert!(!ctx2["prior_leaf_results"].as_array().unwrap().is_empty());
}

#[test]
fn wb_delete_wakes_waiter_bounds_payloads_and_enforces_user_cas() {
    let home = Session::new();
    let mut s = home.open();
    let root = s.submit("default", "wb fixes").unwrap();
    claim(&mut s, &root);
    handoff(&mut s, &root, &[("writer", "write"), ("waiter", "wait")]).unwrap();
    let writer = turn(&mut s).task;
    let waiter = turn(&mut s).task;

    // 1. User CAS check: expected_version mismatch rejects cleanly without waking waiters or mentions.
    s.apply(&writer, &json!({"op":"wb_write","key":"spec:api","content":"v1"})).unwrap();
    assert_eq!(s.task(&root).unwrap()["whiteboard"].as_array().unwrap().len(), 1);
    let conflict = s.user_wb_write(&root, "spec:api", "set", None, Some("bad"), Some(99), &json!(["@all"])).unwrap();
    assert_eq!(conflict["ok"], false);
    assert_eq!(conflict["conflict"], true);
    let ok_write = s.user_wb_write(&root, "spec:api", "set", None, Some("v2"), Some(1), &Value::Null).unwrap();
    assert_eq!(ok_write["ok"], true);
    assert_eq!(ok_write["version"], 2);

    // 2. Explicit wb_write delete wakes wb_wait(key="spec:") with `deleted_keys: ["spec:api"]`.
    s.apply(&waiter, &json!({"op":"wb_wait","key":"spec:"})).unwrap();
    let _writer_turn = claim(&mut s, &writer);
    s.apply(&writer, &json!({"op":"wb_write","key":"spec:api","mode":"delete"})).unwrap();
    let waiter_resumed = {
        let first = turn(&mut s);
        if first.task == waiter {
            first
        } else {
            claim(&mut s, &waiter)
        }
    };
    let wake_del = waiter_resumed
        .messages
        .iter()
        .find_map(|m| {
            m["content"].as_str().and_then(|c| serde_json::from_str::<Value>(c).ok()).filter(|v| v["woke"] == "updated")
        })
        .expect("expected wake after delete");
    assert_eq!(wake_del["deleted_keys"], json!(["spec:api"]));

    // 3. Large whiteboard entries are bounded (per-entry truncation + 64 KiB cap / omitted_entries) on wake.
    let seq_before = s.whiteboard(&root).unwrap()["seq"].as_u64().unwrap();
    let huge = "Z".repeat(12_000);
    for i in 0..10 {
        s.user_wb_write(&root, &format!("bulk:{i}"), "set", None, Some(&huge), None, &Value::Null).unwrap();
    }
    s.apply(&waiter_resumed.task, &json!({"op":"wb_wait","key":"bulk:","since_seq":seq_before})).unwrap();
    let waiter_bulk = {
        let first = turn(&mut s);
        if first.task == waiter {
            first
        } else {
            claim(&mut s, &waiter)
        }
    };
    let wake_bulk = waiter_bulk
        .messages
        .iter()
        .rev()
        .find_map(|m| {
            m["content"].as_str().and_then(|c| serde_json::from_str::<Value>(c).ok()).filter(|v| v["woke"] == "updated")
        })
        .expect("expected bounded bulk wake");
    let encoded_len = wake_bulk.to_string().len();
    assert!(encoded_len < 72 * 1024, "wake payload too large: {encoded_len}");
    assert!(wake_bulk["omitted_entries"].as_u64().unwrap_or(0) > 0);
    assert_eq!(wake_bulk["entries"][0]["content_truncated"], true);
}
