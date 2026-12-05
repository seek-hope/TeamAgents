use super::{git_root_ancestor, skill_files, skill_metadata::SkillEntry, xdg_config_root};
use crate::{fs_util, Result};
use std::{
    collections::BTreeSet,
    env,
    fs::{self, File},
    path::{Path, PathBuf},
};

struct Root {
    base: PathBuf,
    relative: PathBuf,
    scope: &'static str,
}

impl Root {
    fn new(base: &Path, relative: &Path, scope: &'static str) -> Self {
        Self { base: base.to_owned(), relative: relative.to_owned(), scope }
    }
}

fn repo_roots(workspace: &Path) -> Vec<Root> {
    let mut roots = Vec::new();
    let base = git_root_ancestor(workspace).unwrap_or_else(|| workspace.to_owned());
    for ancestor in workspace.ancestors() {
        let Ok(relative) = ancestor.strip_prefix(&base) else { break };
        for suffix in [".teamagents/skills", ".agents/skills"] {
            roots.push(Root::new(&base, &relative.join(suffix), "repo"));
        }
    }
    roots
}

fn roots(workspace: &Path) -> Vec<Root> {
    let mut roots = repo_roots(workspace);
    if let Some(raw) = env::var_os("TEAMAGENTS_SKILLS_DIRS") {
        // Explicit paths replace non-repository discovery and keep tests/installations hermetic.
        for path in env::split_paths(&raw).filter(|p| !p.as_os_str().is_empty()) {
            roots.push(Root::new(&workspace.join(path), Path::new(""), "global"));
        }
    } else {
        if let Some(home) = env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_absolute()) {
            for suffix in [".teamagents/skills", ".agents/skills", ".codex/skills"] {
                roots.push(Root::new(&home, Path::new(suffix), "global"));
            }
        }
        if let Some(cfg) = xdg_config_root() {
            roots.push(Root::new(&cfg, Path::new("teamagents/skills"), "global"));
        }
        roots.push(Root::new(Path::new("/etc"), Path::new("codex/skills"), "admin"));
    }
    confine_roots(&mut roots, workspace);
    roots
}

fn confine_roots(roots: &mut [Root], workspace: &Path) {
    let repo = git_root_ancestor(workspace).unwrap_or_else(|| workspace.to_owned());
    for root in roots {
        let path = root.base.join(&root.relative);
        if let Ok(relative) = path.strip_prefix(&repo) {
            root.base = repo.clone();
            root.relative = relative.to_owned();
            root.scope = "repo";
        }
    }
}

// An installation may itself be a symlink. Resolve that one installation boundary,
// then re-open the physical directory without following links. Project installations
// must stay under the repository's pinned base on its mount.
fn package(root: &Root, base: &File, dir: &File, name: &std::ffi::OsStr) -> Result<(File, PathBuf)> {
    if fs_util::reserved(Path::new(name)) {
        return Err("reserved package".into());
    }
    let installed = root.base.join(&root.relative).join(name);
    let child = fs_util::fd_path(dir).join(name);
    if fs::symlink_metadata(&child).map_err(|e| e.to_string())?.is_symlink() {
        let target = child.canonicalize().map_err(|e| e.to_string())?;
        let bundle = if root.scope == "repo" {
            let rel = target.strip_prefix(&root.base).map_err(|_| "skill link escapes repository")?;
            skill_files::subdir(base, rel)?
        } else {
            skill_files::open_base(&target)?
        };
        Ok((bundle, target))
    } else {
        skill_files::subdir(dir, Path::new(name)).map(|bundle| (bundle, installed))
    }
}

// Visit in resolution order. Keep only the requested package descriptor alive across the
// scan. Rendering a large catalog must not require a file descriptor per installed skill.
fn visit(roots: &[Root], mut consume: impl FnMut(SkillEntry, File, String) -> bool) {
    let mut seen = BTreeSet::new();
    let mut packages = BTreeSet::new();
    // Share limits across every scope and every parse attempt (including bad files).
    let mut read_budget = 16 * 1024 * 1024;
    let mut wire_budget = 512 * 1024;
    let mut candidates = 4096;
    let mut rows = 0;
    for root in roots.iter().take(256) {
        let path = root.base.join(&root.relative);
        if !seen.insert(path.clone()) {
            continue;
        }
        let Ok(base) = skill_files::open_base(&root.base) else { continue };
        let Ok(dir) = skill_files::subdir(&base, &root.relative) else { continue };
        let Ok(children) = fs::read_dir(fs_util::fd_path(&dir)) else { continue };
        let mut names: Vec<_> = children.take(candidates + 1).filter_map(|e| e.ok().map(|e| e.file_name())).collect();
        if names.len() > candidates {
            break;
        }
        candidates -= names.len();
        names.sort_unstable();
        for name in names {
            let Ok((bundle, physical)) = package(root, &base, &dir, &name) else { continue };
            if !packages.insert(physical.clone()) {
                continue;
            }
            if let Ok((entry, body)) = SkillEntry::load(&bundle, &physical, root.scope, &mut read_budget) {
                let cost = serde_json::to_vec(&entry).expect("serializable catalog entry").len() + 1;
                if rows >= 1024 || cost > wire_budget {
                    return;
                }
                rows += 1;
                wire_budget -= cost;
                if consume(entry, bundle, body) {
                    return;
                }
            }
        }
    }
}

fn entries(roots: &[Root]) -> Vec<SkillEntry> {
    let mut entries = Vec::new();
    visit(roots, |entry, _, _| {
        entries.push(entry);
        false
    });
    // Stable sorting preserves lookup precedence among entries with the same name.
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

pub(crate) fn discover_skills(workspace: &Path) -> Vec<SkillEntry> {
    entries(&roots(workspace))
}

fn resolve(roots: &[Root], selector: &str) -> Result<(SkillEntry, File, String)> {
    let mut result = None;
    visit(roots, |entry, dir, body| {
        if entry.name == selector || entry.id == selector {
            result = Some((entry, dir, body));
            true
        } else {
            false
        }
    });
    result.ok_or_else(|| format!("unknown skill {selector:?}"))
}

pub(crate) fn authorized_skill_dir(workspace: &Path, name: &str, activated: &[String]) -> Result<File> {
    authorize(&roots(workspace), name, activated).map(|(_, dir)| dir)
}

pub(crate) fn read_open_skill(dir: &File, relative: Option<&str>) -> Result<String> {
    match relative.unwrap_or("SKILL.md") {
        "SKILL.md" => {
            let raw = skill_files::read_text(dir, "SKILL.md", skill_files::TEXT_LIMIT)?;
            let manifest = super::skill_metadata::load_dependencies(dir)?;
            Ok(manifest.instructions(raw, &crate::mcp::configured_server_names()))
        }
        path => skill_files::read_text(dir, path, skill_files::TEXT_LIMIT),
    }
}

#[cfg(test)]
pub(crate) fn read_skill_resource(workspace: &Path, name: &str, relative: &str) -> Result<String> {
    read_open_skill(&authorized_skill_dir(workspace, name, &[])?, Some(relative))
}

fn authorize(roots: &[Root], name: &str, activated: &[String]) -> Result<(SkillEntry, File)> {
    let (entry, dir, _) = resolve(roots, name)?;
    if entry.allow_implicit_invocation || activated.contains(&entry.id) {
        Ok((entry, dir))
    } else {
        Err(format!("skill {} requires explicit user invocation with ${}", entry.name, entry.id))
    }
}

pub(crate) fn authorize_skill(workspace: &Path, name: &str, activated: &[String]) -> Result<String> {
    authorize(&roots(workspace), name, activated).map(|(entry, _)| entry.id)
}

fn selectors(prompt: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut seen = BTreeSet::new();
    for (start, _) in prompt.match_indices('$') {
        if prompt[..start].chars().next_back().is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '\\')) {
            continue;
        }
        let token = &prompt[start + 1..];
        let end = token.find(|c: char| !c.is_alphanumeric() && !matches!(c, '-' | '_' | '@')).unwrap_or(token.len());
        let selector = &token[..end];
        if !selector.is_empty() && seen.insert(selector) {
            tokens.push(selector);
        }
    }
    tokens
}

/// Used when negotiating protocol features before submitting the assignment. Grant
/// decisions use `collect_round` to bind against the content actually sent to the model.
pub(crate) fn explicit_skill_ids(workspace: &Path, prompt: &str) -> Vec<String> {
    let mut wanted: BTreeSet<_> = selectors(prompt).into_iter().collect();
    let mut ids = Vec::new();
    if !wanted.is_empty() {
        visit(&roots(workspace), |entry, _, _| {
            let by_name = wanted.remove(entry.name.as_str());
            let by_id = wanted.remove(entry.id.as_str());
            if by_name || by_id {
                ids.push(entry.id);
            }
            wanted.is_empty()
        });
    }
    ids
}

#[derive(Default)]
pub(super) struct Round {
    pub catalog: Vec<SkillEntry>,
    pub activated: Vec<String>,
    pub explicit: Option<String>,
}

fn collect_round(roots: &[Root], prompt: &str, index: bool, mcp_servers: &[String]) -> Result<Round> {
    let mut round = Round::default();
    let requested = selectors(prompt);
    if !index && requested.is_empty() {
        return Ok(round);
    }
    let mut remaining: BTreeSet<_> = requested.iter().copied().collect();
    let mut selected = std::collections::BTreeMap::new();
    let mut aliases = std::collections::BTreeMap::new();
    let mut bytes = 0;
    const EXPLICIT_LIMIT: usize = 512 * 1024;
    visit(roots, |entry, _, body| {
        let by_name = remaining.remove(&entry.name[..]);
        let by_id = remaining.remove(&entry.id[..]);
        if by_name || by_id {
            let body = entry.dependencies.instructions(body, mcp_servers);
            bytes += body.len();
            if bytes > EXPLICIT_LIMIT {
                return true;
            }
            if by_name {
                aliases.insert(entry.name.clone(), entry.id.clone());
            }
            selected.insert(entry.id.clone(), body);
        }
        if index {
            round.catalog.push(entry);
        }
        !index && remaining.is_empty()
    });
    if bytes > EXPLICIT_LIMIT {
        return Err("explicit skill instructions exceed 512 KiB per assignment".into());
    }
    let mut sections = Vec::new();
    for token in requested {
        let id = aliases.get(token).map(String::as_str).unwrap_or(token);
        if let Some(body) = selected.remove(id) {
            sections.push(format!("<invoked_skill id=\"{id}\">\n{body}\n</invoked_skill>"));
            round.activated.push(id.to_owned());
        }
    }
    round.explicit = (!sections.is_empty()).then(|| sections.join("\n\n"));
    round.catalog.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(round)
}

pub(super) fn round(workspace: &Path, prompt: &str, index: bool, mcp_servers: &[String]) -> Result<Round> {
    collect_round(&roots(workspace), prompt, index, mcp_servers)
}

#[cfg(test)]
pub(super) fn repo_round(workspace: &Path, prompt: &str, index: bool, mcp_servers: &[String]) -> Result<Round> {
    collect_round(&repo_roots(workspace), prompt, index, mcp_servers)
}

pub(super) fn descriptions(catalog: &[SkillEntry]) -> Option<String> {
    let mut list = String::new();
    // Annotate shadowed entries with their exact selector; a bare name always selects
    // the nearest install, even when that install is explicit-only.
    let mut prev = "";
    for entry in catalog {
        let shadowed = prev == entry.name;
        prev = &entry.name;
        if !entry.allow_implicit_invocation {
            continue;
        }
        let selector = if shadowed { &entry.id } else { &entry.name };
        let description = entry.description.split_whitespace().collect::<Vec<_>>().join(" ");
        let line = format!("- {selector} ({}): {description}\n", entry.scope);
        if list.len() + line.len() > 128 * 1024 {
            list.push_str("[skill index truncated]\n");
            break;
        }
        list.push_str(&line);
    }
    (!list.is_empty()).then(|| format!("<available_skills>\nCall `read_skill` with the listed selector when its description applies:\n{list}</available_skills>"))
}

#[cfg(test)]
#[path = "skill_tests.rs"]
mod tests;
