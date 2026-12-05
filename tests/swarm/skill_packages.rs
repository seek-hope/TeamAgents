use super::{field, finish, handoff, Call, Lab};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, ErrorKind, Write},
    os::unix::net::UnixListener,
    path::Path,
    thread,
    time::{Duration, Instant},
};

fn install(dir: &Path, description: &str, body: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("SKILL.md"), format!("---\nname: guide\ndescription: {description}\n---\n{body}\n")).unwrap();
}

fn listed<'a>(catalog: &'a Value, dir: &Path) -> &'a Value {
    let path = dir.join("SKILL.md");
    catalog["skills"].as_array().unwrap().iter().find(|s| s["path"].as_str() == path.to_str()).unwrap()
}

#[test]
fn nested_discovery_preserves_both_installs_and_resolves_the_selected_package() {
    let lab = Lab::new_with(&[("TEAMAGENTS_SKILLS_DIRS", "")], true);
    // The CLI workspace is one directory below the Git root. Disable global discovery so
    // the outer installation can only have been found by walking its repo ancestors.
    fs::create_dir(lab.tmp.0.join(".git")).unwrap();
    let outer = lab.tmp.0.join(".agents/skills/guide");
    let inner = lab.ws.join(".agents/skills/guide");
    install(&outer, "Repository guide", "OUTER_INSTRUCTIONS");
    install(&inner, "Component guide", "INNER_INSTRUCTIONS");
    let catalog = lab.json(&["skills"]);
    assert_eq!(catalog["skills"].as_array().unwrap().len(), 2);
    let outer_entry = listed(&catalog, &outer);
    let inner_entry = listed(&catalog, &inner);
    assert_eq!(outer_entry["scope"], "repo");
    assert_ne!(outer_entry["id"], inner_entry["id"]);

    for (selector, expected, other) in [
        ("guide", "INNER_INSTRUCTIONS", "OUTER_INSTRUCTIONS"),
        (field(outer_entry, "id"), "OUTER_INSTRUCTIONS", "INNER_INSTRUCTIONS"),
    ] {
        let exec = lab.client(&["exec", &format!("Apply ${selector}.")]);
        let call = lab.call();
        let root = call.id.clone();
        assert!(call.contains(expected), "missing selected body for {selector}");
        assert!(!call.contains(other), "loaded the other installation");
        call.reply(json!({"op":"read_skill", "name":selector}));
        let loaded = lab.next(&root);
        loaded.observed("read_skill", expected);
        loaded.reply(finish("done"));
        assert_eq!(exec.json()["status"], "done");
    }
}

fn assert_requires_invocation(call: &Call, round: u32) {
    assert!(
        call.records()
            .any(|r| r["round"] == round && r["protocol_error"].as_str().is_some_and(|s| s.contains("explicit"))),
        "{:?}",
        call.messages
    );
}

#[test]
fn explicit_only_grant_reaches_children_and_expires_after_the_reviewed_round() {
    let lab = Lab::new_with(&[("TEAMAGENTS_SKILLS_DIRS", "")], true);
    let pkg = lab.ws.join(".teamagents/skills/guide");
    install(&pkg, "Restricted fixture guide", "RESTRICTED_INSTRUCTIONS");
    fs::create_dir(pkg.join("agents")).unwrap();
    fs::write(pkg.join("agents/openai.yaml"), "policy:\n  allow_implicit_invocation: false\n").unwrap();
    fs::create_dir(pkg.join("references")).unwrap();
    fs::write(pkg.join("references/record.txt"), "reference-data-83").unwrap();
    fs::create_dir(pkg.join("scripts")).unwrap();
    fs::write(
        pkg.join("scripts/record.sh"),
        "set -eu\nprintf '%s' \"$1\" > recorded.txt\nprintf 'recorded %s' \"$1\"\n",
    )
    .unwrap();
    let catalog = lab.json(&["skills"]);
    let entry = listed(&catalog, &pkg);
    assert_eq!(entry["allow_implicit_invocation"], false);
    let skill = field(entry, "id");
    let resource = json!({"op":"read_skill", "name":skill, "path":"references/record.txt"});
    let argument = "two words; literal";
    let script = json!({"op":"run_skill_script", "name":skill, "path":"scripts/record.sh", "args":[argument]});
    let marker = lab.ws.join("recorded.txt");

    let first = lab.client(&["exec", "Check available instructions."]);
    let call = lab.call();
    let root = call.id.clone();
    assert!(!call.contains("Restricted fixture guide") && !call.contains("RESTRICTED_INSTRUCTIONS"));
    call.reply(resource.clone());
    let denied = lab.next(&root);
    assert_requires_invocation(&denied, 1);
    assert!(!denied.contains("reference-data-83"));
    denied.reply(finish("waiting for selection"));
    assert_eq!(first.json()["status"], "done");

    let second = lab.client(&["continue", &root, "--review", "Use $guide to record the result."]);
    let selected = lab.next(&root);
    assert!(selected.contains("RESTRICTED_INSTRUCTIONS"));
    selected.reply(handoff("delegate reading and recording", &[("recorder", "Record the result.")]));
    let child = lab.call();
    let leaf = child.id.clone();
    assert_eq!(lab.status(&leaf)["parent"], root);
    child.reply(resource);
    let loaded = lab.next(&leaf);
    loaded.observed("read_skill", "reference-data-83");
    loaded.reply(script.clone());
    let approval = lab.pending(&leaf, &script);
    assert!(!marker.exists());
    lab.json(&["approve", &approval]);
    let executed = lab.next(&leaf);
    executed.observed("run_skill_script", &format!("recorded {argument}"));
    assert_eq!(fs::read_to_string(&marker).unwrap(), argument);
    executed.reply(finish("recorded"));
    let result = second.json();
    assert_eq!(result["continuation_node"], leaf);
    assert_eq!(result["round"], 2);

    fs::remove_file(&marker).unwrap();
    let third = lab.client(&["continue", &root, "Summarize the result."]);
    lab.next(&leaf).reply(script);
    let denied = lab.next(&leaf);
    assert_requires_invocation(&denied, 3);
    assert!(!marker.exists());
    denied.reply(finish("summary"));
    assert_eq!(third.json()["round"], 3);
}

#[test]
fn old_daemon_receives_only_hello_for_skill_selections_but_accepts_literal_dollar_text() {
    let mut lab = Lab::new_with(&[("TEAMAGENTS_SKILLS_DIRS", "")], true);
    let pkg = lab.ws.join(".agents/skills/guide");
    install(&pkg, "Wire test", "WIRE_INSTRUCTIONS");
    let catalog = lab.json(&["skills"]);
    let exact = format!("Use ${}", field(listed(&catalog, &pkg), "id"));
    // A second socket serves this same workspace with the last protocol version lacking skill packages.
    lab.session = lab.tmp.0.join("old-session");
    fs::create_dir(&lab.session).unwrap();
    let listener = UnixListener::bind(lab.session.join("swarm.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let literal = r"Expand $HOME, ${guide}, $$guide and \$guide.";
    for (args, selected) in [
        (vec!["exec", "--detach", "Use $guide"], true),
        (vec!["continue", "root", "--detach", &exact], true),
        (vec!["exec", "--detach", literal], false),
    ] {
        let client = lab.client(&args);
        let deadline = Instant::now() + super::LIMIT;
        let socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => thread::sleep(super::POLL),
                Err(e) => panic!("expected client hello for {args:?}: {e}"),
            }
        };
        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut wire = BufReader::new(socket);
        let mut line = String::new();
        wire.read_line(&mut line).unwrap();
        let hello: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(hello["body"], json!({"op":"hello"}));
        writeln!(wire.get_mut(), "{}", json!({"value":{"protocol":3,"provider":"api","codex_v1":true}})).unwrap();
        line.clear();
        let bytes = wire.read_line(&mut line).unwrap();
        if selected {
            assert_eq!(bytes, 0, "old daemon received the mutation: {line}");
            let out = client.output();
            assert!(!out.status.success());
            assert!(String::from_utf8_lossy(&out.stderr).contains("predates explicit skill selection"));
        } else {
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["body"]["op"], "submit");
            assert_eq!(request["body"]["text"], literal);
            writeln!(wire.get_mut(), "{}", json!({"value":{"id":"root"}})).unwrap();
            assert_eq!(client.json()["id"], "root");
        }
    }
}
