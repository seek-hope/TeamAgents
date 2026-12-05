use super::*;
use std::{
    os::unix::{fs::symlink, net::UnixListener},
    path::Path,
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path = env::temp_dir().join(format!("teamagents-skills-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn skill(&self, path: &str, name: &str, body: &str) -> PathBuf {
        let dir = self.0.join(path);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), format!("---\nname: {name}\ndescription: {name} summary\n---\n{body}\n"))
            .unwrap();
        dir
    }
    fn roots(&self) -> Vec<Root> {
        repo_roots(&self.0)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn yaml_manifest_and_implicit_policy_select_exact_duplicate() {
    let f = Fixture::new();
    fs::create_dir(f.0.join(".git")).unwrap();
    f.skill(".agents/skills/a", "demo", "FAR");
    let near = f.skill("sub/.agents/skills/a", "demo", "NEAR");
    fs::write(
        near.join("SKILL.md"),
        "---\r\nname: demo\r\ndescription: >-\r\n  nested: text\r\n  stays folded\r\n---\r\nNEAR\r\n",
    )
    .unwrap();
    fs::create_dir(near.join("agents")).unwrap();
    fs::write(near.join("agents/openai.yaml"), "interface:\n  display_name: 'Demo: tool'\n  default_prompt: Use $demo.\npolicy:\n  allow_implicit_invocation: false\ndependencies:\n  tools:\n    - type: mcp\n      value: tickets\n    - type: mcp\n      value: docs\n").unwrap();
    let roots = repo_roots(&f.0.join("sub"));
    let catalog = entries(&roots);
    assert_eq!(catalog.len(), 2);
    let (near, far) = (&catalog[0], &catalog[1]);
    assert_ne!(near.id, far.id);
    assert_eq!(near.description, "nested: text stays folded");
    assert_eq!(near.interface.display_name.as_deref(), Some("Demo: tool"));
    assert_eq!(near.dependencies.tools.len(), 2);
    let index = descriptions(&catalog).unwrap();
    assert!(index.contains(&far.id));
    assert!(!index.contains(&near.description));
    assert!(!index.contains("FAR"));
    assert!(authorize(&roots, "demo", &[]).is_err());
    assert!(authorize(&roots, &near.id, std::slice::from_ref(&far.id)).is_err());
    assert_eq!(authorize(&roots, &far.id, &[]).unwrap().0.id, far.id);
    let prompt = format!("Use (${}) then $demo, ${}. $missing", far.id, near.id);
    for index in [true, false] {
        let round = collect_round(&roots, &prompt, index, &["tickets".into()]).unwrap();
        assert_eq!(round.activated, vec![far.id.clone(), near.id.clone()]);
        let text = round.explicit.unwrap();
        assert!(text.find("FAR").unwrap() < text.find("NEAR").unwrap());
        assert_eq!(text.matches("NEAR").count(), 1);
        assert!(text.contains("\"tickets\": enabled"));
        assert!(text.contains("\"docs\": unavailable"));
        assert!(text.contains("teamagents mcp"));
        assert_eq!(authorize(&roots, "demo", &round.activated).unwrap().0.id, near.id);
    }
    let none = collect_round(&roots, r"x$demo, \$demo, $$demo, $demo-other, $demo@wrong", false, &[]).unwrap();
    assert!(none.activated.is_empty());
    assert!(none.explicit.is_none());
}

#[test]
fn rejects_malformed_frontmatter_and_unsafe_optional_policy() {
    let f = Fixture::new();
    let good = f.skill(".agents/skills/good", "good", "data");
    let broken = f.skill(".agents/skills/bad", "bad", "data");
    fs::create_dir(broken.join("agents")).unwrap();
    for doc in [
        "name: bad",
        "---\nname: bad\n---\n",
        "---\nname: [bad]\ndescription: text\n---",
        "---\nname: bad\ndescription: okay",
    ] {
        fs::write(broken.join("SKILL.md"), doc).unwrap();
        assert_eq!(entries(&f.roots()).len(), 1);
    }
    f.skill(".agents/skills/bad", "bad", "data");
    fs::write(broken.join("agents/openai.yaml"), "policy:\n  allow_implicit_invocation: uncertain").unwrap();
    assert_eq!(entries(&f.roots()).len(), 1);
    fs::remove_file(broken.join("agents/openai.yaml")).unwrap();
    symlink(good.join("SKILL.md"), broken.join("agents/openai.yaml")).unwrap();
    assert_eq!(entries(&f.roots()).len(), 1);
}

#[test]
fn trusted_install_links_and_confined_repository_links() {
    let f = Fixture::new();
    let outside = Fixture::new();
    let real = f.skill("bundles/demo", "demo", "inside");
    let other = outside.skill("bundle", "other", "outside");
    let installs = f.0.join(".agents/skills");
    fs::create_dir_all(&installs).unwrap();
    symlink(&real, installs.join("within")).unwrap();
    symlink(&real, installs.join("same-physical-skill")).unwrap();
    symlink(&other, installs.join("escaping")).unwrap();
    let in_workspace = f.roots();
    let original = entries(&in_workspace);
    assert_eq!(original.len(), 1);
    let mut overrides = [Root::new(&installs, Path::new(""), "global")];
    confine_roots(&mut overrides, &f.0);
    assert_eq!(entries(&overrides), original);
    let user_install = outside.0.join("user-skills");
    fs::create_dir_all(&user_install).unwrap();
    symlink(&real, user_install.join("installed")).unwrap();
    let user = [Root::new(&user_install, Path::new(""), "global")];
    assert_eq!(entries(&user)[0].id, original[0].id);
    let (entry, fd) = authorize(&in_workspace, "demo", &[]).unwrap();
    fs::rename(&real, real.with_file_name("moved")).unwrap();
    symlink(&other, &real).unwrap();
    assert!(skill_files::read_text(&fd, "SKILL.md", 4096).unwrap().contains("inside"));
    assert!(resolve(&in_workspace, &entry.id).is_err());
}

#[test]
fn relative_reads_preserve_text_and_reject_unsafe_files() {
    let f = Fixture::new();
    let pkg = f.skill(".agents/skills/demo", "demo", "data");
    let fd = authorize(&f.roots(), "demo", &[]).unwrap().1;
    fs::create_dir(pkg.join("refs")).unwrap();
    fs::write(pkg.join("refs/sample"), "  content\n").unwrap();
    assert_eq!(read_open_skill(&fd, Some("refs/sample")).unwrap(), "  content\n");
    symlink("refs", pkg.join("link")).unwrap();
    symlink("sample", pkg.join("refs/link")).unwrap();
    assert_eq!(read_skill_resource(&f.0, "demo", "refs/sample").unwrap(), "  content\n");
    fs::hard_link(pkg.join("refs/sample"), pkg.join("alias")).unwrap();
    fs::write(pkg.join("nul"), b"a\0b").unwrap();
    fs::write(pkg.join("binary"), [0xff]).unwrap();
    let limit = skill_files::TEXT_LIMIT;
    fs::write(pkg.join("max"), "x".repeat(limit)).unwrap();
    fs::write(pkg.join("big"), "x".repeat(limit + 1)).unwrap();
    let _listener = UnixListener::bind(pkg.join("socket")).unwrap();
    assert_eq!(read_open_skill(&fd, Some("max")).unwrap().len(), limit);
    for path in [
        "",
        "/etc/passwd",
        "refs/../SKILL.md",
        "./SKILL.md",
        "refs//sample",
        ".git/config",
        ".TEAMAGENTS-AUTH/key",
        "refs/link",
        "link/sample",
        "alias",
        "refs/sample",
        "socket",
        "nul",
        "binary",
        "big",
        "refs",
        "refs/",
    ] {
        assert!(read_open_skill(&fd, Some(path)).is_err(), "accepted {path:?}");
    }
}

#[test]
fn explicit_overflow_returns_error_without_partial_grants() {
    let f = Fixture::new();
    let mut request = String::new();
    for i in 0..5 {
        let name = format!("doc{i}");
        f.skill(&format!(".agents/skills/{name}"), &name, &"x".repeat(120 * 1024));
        request.push_str(&format!(" ${name}"));
    }
    assert!(collect_round(&f.roots(), &request, false, &[]).is_err());
}
