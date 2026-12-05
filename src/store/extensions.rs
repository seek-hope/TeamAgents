use super::*;

pub(super) const MIGRATE: &str = "
-- Before V12 this field, if present, came from model output and conveyed no authority.
UPDATE operations SET action=json_remove(action,'$.server_revision')
WHERE state IN ('approval','ready') AND json_extract(action,'$.op')='mcp_call'
  AND json_type(action,'$.server_revision') IS NOT NULL;
CREATE TABLE IF NOT EXISTS skill_grants (
    task TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, skill_id TEXT NOT NULL,
    PRIMARY KEY(task,skill_id)
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS inherit_skill_grants AFTER INSERT ON tasks WHEN NEW.parent IS NOT NULL BEGIN
    INSERT INTO skill_grants(task,skill_id) SELECT NEW.id,skill_id FROM skill_grants WHERE task=NEW.parent;
END;";

pub(super) fn grant(db: &Connection, task: &str, ids: &[String]) -> Result<()> {
    for id in ids {
        db.execute("INSERT OR IGNORE INTO skill_grants(task,skill_id) VALUES (?1,?2)", params![task, id]).db()?;
    }
    Ok(())
}

pub(super) fn grants(db: &Connection, task: &str) -> Result<Vec<String>> {
    let mut q = db.prepare("SELECT skill_id FROM skill_grants WHERE task=?1 ORDER BY skill_id").db()?;
    let rows = q.query_map([task], |r| r.get(0)).db()?;
    rows.collect::<rusqlite::Result<_>>().db()
}

impl Store {
    /// Bind the durable operation separately from the provider's original tool-call history.
    pub(super) fn bind_tool(&self, task: &str, action: &Value) -> Result<Value> {
        let mut bound = action.clone();
        match field(action, "op")? {
            "mcp_call" => {
                if action.get("server_revision").is_some() {
                    return Err("server_revision is assigned by the daemon".into());
                }
                bound["server_revision"] =
                    json!(crate::mcp_binding::for_call(field(action, "server")?, field(action, "tool")?)?);
            }
            "read_skill" | "run_skill_script" => {
                let workspace = self.workspace.as_deref().ok_or("skill actions require a bound workspace")?;
                bound["name"] = json!(crate::context::authorize_skill(
                    workspace,
                    field(action, "name")?,
                    &grants(&self.db, task)?
                )?);
            }
            _ => {}
        }
        Ok(bound)
    }
}
