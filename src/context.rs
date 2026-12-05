//! Workspace context discovery: hierarchical AGENTS.md, local skills, git diff/status, and @file index.
use crate::Result;
use std::{
    collections::BTreeSet,
    env,
    fs::{self, File},
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
};

mod skill_files;
mod skill_metadata;
mod skills;
pub(crate) use skill_metadata::SkillEntry;
pub(crate) use skills::{authorize_skill, authorized_skill_dir, discover_skills, explicit_skill_ids, read_open_skill};

const INSTRUCTIONS_LIMIT: usize = 64 * 1024;
const DIFF_LIMIT: usize = 256 * 1024;

fn read_bounded_regular(path: &Path, limit: usize) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.nlink() != 1 || meta.len() > limit as u64 {
        return None;
    }
    let f = File::open(path).ok()?;
    let mut raw = Vec::new();
    f.take(limit as u64 + 1).read_to_end(&mut raw).ok()?;
    if raw.len() > limit {
        return None;
    }
    let text = String::from_utf8(raw).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn xdg_config_root() -> Option<PathBuf> {
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute()) {
        return Some(xdg);
    }
    env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_absolute()).map(|h| h.join(".config"))
}

fn git_root_ancestor(workspace: &Path) -> Option<PathBuf> {
    workspace.ancestors().find(|dir| dir.join(".git").exists()).map(Path::to_path_buf)
}

/// Discover global (`teamagents/AGENTS.md`) and repo (`AGENTS.override.md` / `AGENTS.md`) instructions.
pub(crate) fn discover_instructions(workspace: &Path) -> Vec<(String, String)> {
    let global_path = if let Some(explicit) = env::var_os("TEAMAGENTS_GLOBAL_INSTRUCTIONS_FILE") {
        let p = PathBuf::from(explicit);
        (!p.as_os_str().is_empty()).then_some(p)
    } else {
        xdg_config_root().map(|cfg| cfg.join("teamagents/AGENTS.md"))
    };
    instructions_from(workspace, global_path.as_deref())
}

fn instructions_from(workspace: &Path, global_path: Option<&Path>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut total = 0;
    if let Some(path) = global_path {
        if let Some(text) = read_bounded_regular(path, INSTRUCTIONS_LIMIT) {
            total += text.len();
            out.push((path.display().to_string(), text));
        }
    }

    let Ok(canon_ws) = workspace.canonicalize() else {
        return out;
    };
    let stop_at = git_root_ancestor(&canon_ws);
    let mut dirs: Vec<&Path> = Vec::new();
    for anc in canon_ws.ancestors() {
        dirs.push(anc);
        if stop_at.as_deref() == Some(anc) || anc.parent().is_none() {
            break;
        }
        if stop_at.is_none() {
            break;
        }
    }
    dirs.reverse();

    for dir in dirs {
        let picked = ["AGENTS.override.md", "AGENTS.md"].into_iter().find_map(|name| {
            let p = dir.join(name);
            read_bounded_regular(&p, INSTRUCTIONS_LIMIT).map(|txt| (p, txt))
        });
        let Some((path, text)) = picked else {
            continue;
        };
        if total + text.len() > INSTRUCTIONS_LIMIT {
            let avail = INSTRUCTIONS_LIMIT.saturating_sub(total);
            if avail > 64 {
                let end = text.floor_char_boundary(avail);
                out.push((path.display().to_string(), format!("{}\n[... truncated ...]", &text[..end])));
            }
            break;
        }
        total += text.len();
        let label = path
            .strip_prefix(&canon_ws)
            .ok()
            .filter(|r| !r.as_os_str().is_empty())
            .map(|r| r.display().to_string())
            .unwrap_or_else(|| path.display().to_string());
        out.push((label, text));
    }
    out
}

fn valid_git_ref(raw: &str) -> Result<&str> {
    let t = raw.trim();
    if t.is_empty() || t.starts_with('-') || t.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        return Err(format!("invalid git revision {raw:?}"));
    }
    Ok(t)
}

fn run_git(workspace: &Path, args: &[&str]) -> std::result::Result<String, String> {
    let out = Command::new("git").arg("-C").arg(workspace).args(args).output().map_err(|e| format!("run git: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn bound_diff_text(mut text: String) -> String {
    if text.len() > DIFF_LIMIT {
        let end = text.floor_char_boundary(DIFF_LIMIT);
        text.truncate(end);
        text.push_str("\n[... diff truncated at 256 KiB ...]\n");
    }
    text
}

pub(crate) fn git_diff_summary(workspace: &Path, base: Option<&str>, commit: Option<&str>) -> Result<String> {
    if let Some(c) = commit {
        let rev = valid_git_ref(c)?;
        let text = run_git(workspace, &["show", "--stat", "--patch", rev])?;
        return Ok(bound_diff_text(text));
    }
    if let Some(b) = base {
        let rev = valid_git_ref(b)?;
        let range = format!("{rev}...HEAD");
        let diff = run_git(workspace, &["diff", &range])?;
        return Ok(bound_diff_text(diff));
    }
    let status = run_git(workspace, &["status", "--short"])?;
    let diff = if run_git(workspace, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_ok() {
        run_git(workspace, &["diff", "HEAD"])?
    } else {
        // Before the first commit the index and working tree can each contain changes.
        let staged = run_git(workspace, &["diff", "--cached"])?;
        let unstaged = run_git(workspace, &["diff"])?;
        format!("{staged}{unstaged}")
    };
    if status.trim().is_empty() && diff.trim().is_empty() {
        return Ok("Working tree is clean (no uncommitted changes).".into());
    }
    let mut out = String::new();
    if !status.trim().is_empty() {
        out.push_str("# git status --short\n");
        out.push_str(&status);
        out.push('\n');
    }
    if !diff.trim().is_empty() {
        out.push_str(&diff);
    }
    Ok(bound_diff_text(out))
}

fn git_branch_snapshot(workspace: &Path) -> Option<String> {
    workspace.canonicalize().ok().and_then(|c| git_root_ancestor(&c))?;
    let branch = run_git(workspace, &["rev-parse", "--abbrev-ref", "HEAD"]).ok()?;
    let status = run_git(workspace, &["status", "--porcelain"]).unwrap_or_default();
    let changed = status.lines().filter(|l| !l.trim().is_empty()).count();
    Some(format!("branch={} (dirty files: {changed})", branch.trim()))
}

pub(crate) fn workspace_file_index(workspace: &Path, max_files: usize) -> Vec<String> {
    let mut files = BTreeSet::new();
    let Ok(canon) = workspace.canonicalize() else {
        return Vec::new();
    };
    let mut stack = vec![(canon.clone(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 10 || files.len() >= max_files {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if files.len() >= max_files {
                break;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if matches!(name_str.as_ref(), ".git" | ".teamagents-auth" | "node_modules") {
                continue;
            }
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if name_str == "target" && p.join("CACHEDIR.TAG").is_file() {
                    continue;
                }
                stack.push((p, depth + 1));
            } else if meta.is_file() {
                if let Ok(rel) = p.strip_prefix(&canon) {
                    files.insert(rel.to_string_lossy().into_owned());
                }
            }
        }
    }
    files.into_iter().collect()
}

fn top_level_layout_and_markers(workspace: &Path) -> (Vec<String>, Vec<&'static str>) {
    const MARKERS: &[&str] = &[
        "Cargo.toml",
        "pyproject.toml",
        "setup.py",
        "package.json",
        "Makefile",
        "justfile",
        "go.mod",
        "CMakeLists.txt",
        "pom.xml",
        "build.gradle",
        "pytest.ini",
    ];
    let mut entries = BTreeSet::new();
    if let Ok(rd) = fs::read_dir(workspace) {
        for entry in rd.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with(".teamagents-")
                || matches!(name_str.as_ref(), ".git" | "node_modules" | "__pycache__" | ".venv" | "venv")
            {
                continue;
            }
            let is_dir = entry.metadata().map(|m| m.is_dir()).unwrap_or(false);
            let label = if is_dir { format!("{name_str}/") } else { name_str.into_owned() };
            entries.insert(label);
            if entries.len() >= 40 {
                break;
            }
        }
    }
    let detected = MARKERS.iter().copied().filter(|m| workspace.join(m).is_file()).collect();
    (entries.into_iter().collect(), detected)
}

fn assemble_root_context(
    workspace: &Path,
    mcp_servers: &[String],
    prompt: &str,
    include_host: bool,
) -> Result<(Option<String>, Vec<String>)> {
    let instructions = if include_host { discover_instructions(workspace) } else { instructions_from(workspace, None) };
    #[cfg(test)]
    let round = if include_host {
        skills::round(workspace, prompt, true, mcp_servers)?
    } else {
        skills::repo_round(workspace, prompt, true, mcp_servers)?
    };
    #[cfg(not(test))]
    let round = {
        let _ = include_host;
        skills::round(workspace, prompt, true, mcp_servers)?
    };
    let available = skills::descriptions(&round.catalog);
    let git_info = git_branch_snapshot(workspace);
    let (layout, markers) = top_level_layout_and_markers(workspace);

    if instructions.is_empty()
        && available.is_none()
        && round.explicit.is_none()
        && git_info.is_none()
        && mcp_servers.is_empty()
        && layout.is_empty()
    {
        return Ok((None, round.activated));
    }

    let mut sections = Vec::new();
    let mut meta_lines =
        vec![format!("OS: {}/{}", env::consts::OS, env::consts::ARCH), format!("Workspace: {}", workspace.display())];
    if let Some(git) = git_info {
        meta_lines.push(format!("Git: {git}"));
    }
    if !markers.is_empty() {
        meta_lines.push(format!("Detected project files: {}", markers.join(", ")));
    }
    if !layout.is_empty() {
        meta_lines.push(format!("Top-level layout: {}", layout.join(", ")));
    }
    if !mcp_servers.is_empty() {
        meta_lines.push(format!("Configured MCP servers (use mcp_list / mcp_call): {}", mcp_servers.join(", ")));
    }
    sections.push(format!("<environment_context>\n{}\n</environment_context>", meta_lines.join("\n")));

    sections.extend(available);
    sections.extend(round.explicit);

    for (source, body) in instructions {
        sections.push(format!("<instructions source=\"{source}\">\n{body}\n</instructions>"));
    }

    Ok((Some(sections.join("\n\n")), round.activated))
}

/// Assemble the root context and the matching durable grants from the same catalog pass.
pub(crate) fn build_root_context_prefix(
    workspace: &Path,
    mcp_servers: &[String],
    prompt: &str,
) -> Result<(Option<String>, Vec<String>)> {
    assemble_root_context(workspace, mcp_servers, prompt, true)
}

pub(crate) fn build_continue_context(workspace: &Path, prompt: &str) -> Result<(Option<String>, Vec<String>)> {
    if !prompt.contains('$') {
        return Ok((None, Vec::new()));
    }
    let round = skills::round(workspace, prompt, false, &crate::mcp::configured_server_names())?;
    Ok((round.explicit, round.activated))
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let p = env::temp_dir().join(format!("teamagents-ctx-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn discovers_hierarchical_agents_md() {
        let root = Temp::new();
        fs::create_dir(root.0.join(".git")).unwrap();
        let ws = root.0.join("apps/web");
        fs::create_dir_all(&ws).unwrap();
        fs::write(root.0.join("AGENTS.md"), "root rule\n").unwrap();
        fs::write(root.0.join("apps/AGENTS.md"), "apps default\n").unwrap();
        fs::write(root.0.join("apps/AGENTS.override.md"), "apps override\n").unwrap();
        let instr = instructions_from(&ws, None);
        let texts: Vec<&str> = instr.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(texts, vec!["root rule", "apps override"]);
    }

    #[test]
    fn builds_static_environment_snapshot_with_layout_and_markers() {
        let ws = Temp::new();
        assert!(assemble_root_context(&ws.0, &[], "hi", false).unwrap().0.is_none());
        fs::create_dir(ws.0.join("src")).unwrap();
        fs::write(ws.0.join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();
        let (ctx, _) = assemble_root_context(&ws.0, &[], "hi", false).unwrap();
        let ctx = ctx.unwrap();
        assert!(ctx.contains("OS: ") && ctx.contains("Detected project files: Cargo.toml") && ctx.contains("src/"));
    }
}
