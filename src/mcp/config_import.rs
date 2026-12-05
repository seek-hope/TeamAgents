//! Explicit import of the `[mcp_servers]` section from a user-selected, trusted Codex file.
use super::config::{
    config_path, open_config_file, read_bounded, update_config_at, valid_server_name, validate_spec, McpServerSpec,
};
use crate::Result;
use std::{collections::BTreeMap, path::Path};

fn import_into(source: &Path, destination: &Path) -> Result<Vec<String>> {
    let bytes = read_bounded(open_config_file(source).map_err(|e| format!("open trusted Codex config: {e}"))?)?;
    // TOML diagnostics quote source lines (including secrets). Never forward those diagnostics.
    let mut doc: toml::Table = std::str::from_utf8(&bytes)
        .map_err(|_| "Codex config must be UTF-8")?
        .parse()
        .map_err(|_| "invalid Codex TOML")?;
    let Some(toml::Value::Table(servers)) = doc.remove("mcp_servers") else {
        return Err("expected [mcp_servers] in the selected Codex config".into());
    };
    if servers.is_empty() {
        return Err("[mcp_servers] has no servers to import".into());
    }
    let mut validated = BTreeMap::new();
    for (name, value) in servers {
        valid_server_name(&name)?;
        let toml::Value::Table(mut fields) = value else {
            return Err(format!("expected a table for MCP server {name:?}"));
        };
        if ["env", "http_headers", "bearer_token", "oauth_client_secret", "client_secret"]
            .iter()
            .any(|k| fields.contains_key(*k))
        {
            return Err(format!("MCP server {name:?}: inline env, HTTP headers and credentials cannot be imported. Use env_vars, env_http_headers or bearer_token_env_var."));
        }
        if fields.contains_key("transport") {
            return Err(format!("unexpected transport field for MCP server {name:?}"));
        }
        let transport = match (fields.contains_key("command"), fields.contains_key("url")) {
            (true, false) => "stdio",
            (false, true) => "http",
            _ => return Err(format!("MCP server {name:?} requires exactly one command or URL")),
        };
        fields.insert("transport".into(), transport.into());
        if let Some(var) = fields.remove("bearer_token_env_var") {
            if fields.insert("bearer_token_env".into(), var).is_some() {
                return Err("duplicate MCP bearer token reference".into());
            }
        }
        if let Some(toml::Value::String(cwd)) = fields.get_mut("cwd") {
            if !cwd.is_empty() && Path::new(cwd).is_relative() {
                let parent = std::path::absolute(source).map_err(|e| e.to_string())?;
                let absolute = parent.parent().ok_or("invalid source path")?.join(&*cwd);
                *cwd = absolute.into_os_string().into_string().map_err(|_| "MCP cwd must be UTF-8")?;
            }
        }
        let spec: McpServerSpec = toml::Value::Table(fields).try_into().map_err(|_| {
            format!(
                "MCP server {name:?}: unsupported field, type, or timeout. Check the trusted file before importing."
            )
        })?;
        validate_spec(&name, &spec)?;
        validated.insert(name, spec);
    }
    update_config_at(destination, |cfg| {
        if let Some(name) = validated.keys().find(|n| cfg.servers.contains_key(*n)) {
            return Err(format!("MCP server {name:?} already exists. Import would replace it."));
        }
        let names = validated.keys().cloned().collect();
        cfg.servers.extend(validated);
        Ok(names)
    })
}

pub(crate) fn import_codex(source: &Path) -> Result<Vec<String>> {
    import_into(source, &config_path()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::load_config_at;
    use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, time::Duration};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("teamagents-import-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
        fn import(&self, text: &str) -> Result<Vec<String>> {
            let source = self.0.join("config.toml");
            fs::write(&source, text).unwrap();
            import_into(&source, &self.0.join("mcp.json"))
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn legacy_and_codex_config_round_trip_without_starting_servers() {
        let f = Fixture::new();
        let path = f.0.join("mcp.json");
        fs::write(&path, r#"{"servers":{"legacy":{"transport":"stdio","command":"/does/not/exist"}}}"#).unwrap();
        let before = load_config_at(&path).unwrap();
        let legacy = before.servers["legacy"].settings();
        assert!(legacy.enabled && legacy.allows_tool("anything") && !legacy.required);
        assert_eq!(legacy.startup_timeout(), Duration::from_secs(30));
        let imported = f
            .import(
                r#"
model = "ignore-me"
[mcp_servers.web]
url = "https://mcp.example.org"
bearer_token_env_var = "BEARER_TOKEN"
env_http_headers = { X-Tenant = "TENANT" }
enabled = false
[mcp_servers.docs]
command = "/does/not/exist"
args = ["--docs"]
cwd = "docs"
env_vars = ["LANG"]
required = true
enabled_tools = ["a", "b"]
disabled_tools = ["b"]
startup_timeout_sec = 0.5
tool_timeout_sec = 40
"#,
            )
            .unwrap();
        assert_eq!(imported, ["docs", "web"]);
        let after = load_config_at(&path).unwrap();
        assert_eq!(after.servers["legacy"], before.servers["legacy"]);
        let McpServerSpec::Stdio { cwd, settings, .. } = &after.servers["docs"] else { panic!() };
        assert_eq!(cwd.as_ref(), Some(&f.0.join("docs")));
        assert!(settings.required && settings.allows_tool("a"));
        assert!(!settings.allows_tool("b") && !settings.allows_tool("c"));
        assert_eq!(settings.startup_timeout(), Duration::from_millis(500));
        assert_eq!(settings.tool_timeout(), Duration::from_secs(40));
        let McpServerSpec::Http { bearer_token_env, env_http_headers, settings, .. } = &after.servers["web"] else {
            panic!()
        };
        assert_eq!(bearer_token_env.as_deref(), Some("BEARER_TOKEN"));
        assert_eq!(env_http_headers["X-Tenant"], "TENANT");
        assert!(!settings.enabled && !settings.allows_tool("a"));
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["version"], 2);
        assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn daemon_registry_must_be_a_regular_file_outside_its_workspace() {
        use std::{
            ffi::CString,
            os::unix::{ffi::OsStrExt, fs::symlink},
        };
        let f = Fixture::new();
        let workspace = f.0.join("workspace");
        fs::create_dir(&workspace).unwrap();
        let local = workspace.join("mcp.json");
        fs::write(&local, "{}").unwrap();
        let outside = f.0.join("mcp.json");
        let load = |p: &Path| super::super::config::load_for_workspace(p, Some(&workspace));
        assert!(load(&outside).unwrap().servers.is_empty());
        assert!(load(&local).is_err());
        fs::hard_link(&local, &outside).unwrap();
        assert!(load(&outside).is_err());
        fs::remove_file(&outside).unwrap();
        symlink(&local, &outside).unwrap();
        assert!(load(&outside).is_err());
        fs::remove_file(&outside).unwrap();
        let alias = f.0.join("alias");
        symlink(&workspace, &alias).unwrap();
        assert!(load(&alias.join("mcp.json")).is_err());
        fs::write(&outside, "{}").unwrap();
        assert!(load(&outside).is_ok());
        fs::remove_file(&outside).unwrap();
        let name = CString::new(outside.as_os_str().as_bytes()).unwrap();
        // SAFETY: name is a NUL-terminated path in the private test directory.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(load(&outside).is_err());
        assert!(load_config_at(&outside).is_err());
        assert!(import_into(&outside, &f.0.join("new.json")).is_err());
    }

    #[test]
    fn failed_imports_are_atomic_and_errors_hide_input() {
        let f = Fixture::new();
        f.import("[mcp_servers.existing]\ncommand = '/bin/true'").unwrap();
        let path = f.0.join("mcp.json");
        let original = fs::read(&path).unwrap();
        for bad in [
            "[mcp_servers.s]\ncommand='safe'\nenv={X='sk-test-secret'}",
            "[mcp_servers.s]\nurl='https://host'\nhttp_headers={X='sk-test-secret'}",
            "[mcp_servers.s]\nurl='https://host'\nbearer_token_env_var='sk-test-secret'",
            "[mcp_servers.s]\nurl='https://host'\nenv_http_headers={X='sk-test-secret'}",
            "[mcp_servers.s]\nurl='https://u:sk-test-secret@host'",
            "[mcp_servers.s]\nurl='https://host/?access_token=sk-test-secret'",
            "[mcp_servers.s]\ncommand='safe'\nsk-test-secret='raw'",
            "[mcp_servers.s]\nurl='https://host'\ncommand='safe'",
            "[mcp_servers.s]\ncommand='safe'\nrequired='sk-test-secret'",
            "[mcp_servers.s]\nurl='https://host'\nenv_http_headers={Host='X'}",
            "[mcp_servers.s]\nurl='https://host'\nenv_http_headers={X='A',x='B'}",
            "[mcp_servers.s]\nurl='https://host'\nstartup_timeout_sec=nan",
            "[mcp_servers.s]\ncommand='safe'\nstartup_timeout_sec=-1",
            "[mcp_servers.s]\ncommand='safe'\ntool_timeout_sec=0",
            "[mcp_servers.existing]\ncommand='replacement'",
            "[mcp_servers.s]\ncommand = 'unfinished-sk-test-secret",
        ] {
            let err = f.import(&format!("[mcp_servers.aaa]\ncommand = '/also/never/run'\n{bad}")).unwrap_err();
            assert!(!err.contains("sk-test-secret"));
            assert_eq!(fs::read(&path).unwrap(), original);
        }
    }
}
