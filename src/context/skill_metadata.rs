//! Descriptive skill metadata. Unknown extension fields are ignored and no dependency is installed or contacted.
use serde::{Deserialize, Serialize};
use std::{fs::File, path::Path};

use super::skill_files::{exists, read_budgeted, subdir, TEXT_LIMIT};
use crate::Result;

fn enabled() -> bool {
    true
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SkillInterface {
    pub display_name: Option<String>,
    pub short_description: Option<String>,
    pub icon_small: Option<String>,
    pub icon_large: Option<String>,
    pub brand_color: Option<String>,
    pub default_prompt: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SkillDependency {
    #[serde(rename = "type")]
    pub kind: String,
    pub value: String,
    pub description: Option<String>,
    pub transport: Option<String>,
    pub url: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SkillDependencies {
    pub tools: Vec<SkillDependency>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Manifest {
    interface: SkillInterface,
    dependencies: SkillDependencies,
    policy: Policy,
}

#[derive(Deserialize)]
struct Policy {
    #[serde(default = "enabled")]
    allow_implicit_invocation: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self { allow_implicit_invocation: true }
    }
}

#[derive(Deserialize)]
struct Frontmatter {
    name: String,
    description: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SkillEntry {
    pub name: String,
    pub description: String,
    pub path: String,
    pub scope: String,
    #[serde(default)]
    pub id: String,
    #[serde(default = "enabled")]
    pub allow_implicit_invocation: bool,
    #[serde(default)]
    pub interface: SkillInterface,
    #[serde(default)]
    pub dependencies: SkillDependencies,
}

impl SkillDependencies {
    pub(super) fn instructions(&self, mut body: String, enabled_servers: &[String]) -> String {
        for dep in &self.tools {
            if dep.kind == "mcp" {
                let status = if enabled_servers.contains(&dep.value) {
                    "enabled; inspect available tools with mcp_list"
                } else {
                    "unavailable; ask the user to configure or enable this server with `teamagents mcp`"
                };
                body.push_str(&format!("\nDeclared MCP dependency {:?}: {status}.\n", dep.value));
            }
        }
        body
    }
}

fn load_manifest(dir: &File, remaining: &mut usize) -> Result<Manifest> {
    let mut manifest = Manifest::default();
    if exists(dir, "agents")? {
        let agents = subdir(dir, Path::new("agents"))?;
        if exists(&agents, "openai.yaml")? {
            let text = read_budgeted(&agents, "openai.yaml", 32 * 1024, remaining)?;
            manifest = serde_yaml_ng::from_str(&text).map_err(|_| "invalid agents/openai.yaml")?;
        }
    }
    Ok(manifest)
}

pub(super) fn load_dependencies(dir: &File) -> Result<SkillDependencies> {
    let mut remaining = 32 * 1024;
    Ok(load_manifest(dir, &mut remaining)?.dependencies)
}

impl SkillEntry {
    pub(super) fn load(dir: &File, path: &Path, scope: &str, remaining: &mut usize) -> Result<(Self, String)> {
        let raw = read_budgeted(dir, "SKILL.md", TEXT_LIMIT, remaining)?;
        // Keep the YAML's indentation, including block-scalar content. Only a column-zero
        // delimiter ends the header. `lines` consumes either LF or CRLF.
        let mut lines = raw.trim_start_matches('\u{feff}').lines();
        if lines.next().map(str::trim_end) != Some("---") {
            return Err("SKILL.md requires YAML frontmatter".into());
        }
        let mut yaml = String::new();
        loop {
            let line = lines.next().ok_or("unclosed SKILL.md frontmatter")?;
            if line.trim_end() == "---" {
                break;
            }
            yaml.push_str(line);
            yaml.push('\n');
        }
        let front: Frontmatter = serde_yaml_ng::from_str(&yaml).map_err(|_| "invalid SKILL.md frontmatter")?;
        let name = front.name;
        if name.is_empty() || name.len() > 64 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        {
            return Err("invalid skill name".into());
        }
        let description = front.description.trim().to_owned();
        if description.is_empty() || description.chars().count() > 1024 {
            return Err("skills need a description of 1 to 1024 characters".into());
        }
        let manifest = load_manifest(dir, remaining)?;
        let path = path.join("SKILL.md");
        let path = path.to_str().ok_or("skill path must be UTF-8")?.to_owned();
        let digest = ring::digest::digest(&ring::digest::SHA256, path.as_bytes());
        let tag = u64::from_be_bytes(digest.as_ref()[..8].try_into().unwrap());
        Ok((
            Self {
                id: format!("{name}@{tag:016x}"),
                name,
                description,
                path,
                scope: scope.to_owned(),
                allow_implicit_invocation: manifest.policy.allow_implicit_invocation,
                interface: manifest.interface,
                dependencies: manifest.dependencies,
            },
            raw,
        ))
    }
}
