//! Connectors from the MCP integrations the user installed with
//! `brok integration` (brokspace/brok#87, brok ADR 0047).
//!
//! brok.yml holds the integrations and the user's trust record holds their
//! approval; brok-agent never reads either itself. It asks brok
//! (`brok -C <workspace> integration list --json`) and keeps only the
//! integrations that are **approved** on this machine **and** switched on in
//! the user's own `agent-exec.json`:
//!
//! ```json
//! { "connectors": { "tickets": { "enabled": true, "read_only_tools": ["search_issues"] } } }
//! ```
//!
//! Read-only by default: the publisher's tool list says nothing about what a
//! tool changes, so a tool counts as read-only only when the user lists it in
//! `read_only_tools` (and brok pinned it in `integrations.lock`). Only those
//! tools are handed to an agent; every other tool is denied by the agent's own
//! permission system.
//!
//! An agent reaches the server the way `brok setup agents` writes it: a stdio
//! server through `brok -C <workspace> integration exec <name>` (which checks
//! the approval again and resolves secrets at start, so no value is in the
//! entry), a remote one by URL with `Authorization: Bearer ${VAR}` when the
//! token comes from `VAR`. The agent's environment is clean, so `VAR` must be
//! in the provider's `env_pass`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};

use super::connector::{
    ConnectorAvailability, ConnectorError, ConnectorKind, ToolConnector, ToolInvocation, ToolOutput, ToolSpec,
};

/// What the user switches on for one integration, in `agent-exec.json`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectorEntry {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub read_only_tools: BTreeSet<String>,
}

/// One row of `brok integration list --json`.
#[derive(Debug, Clone, Deserialize)]
pub struct Row {
    pub name: String,
    pub transport: String,
    pub url: Option<String>,
    #[serde(default)]
    pub approved: bool,
    #[serde(default)]
    pub tools: Vec<String>,
    /// The variable a remote token comes from (brok 0.36+).
    #[serde(default)]
    pub token_env: Option<String>,
}

/// An installed, approved integration as a connector.
#[derive(Debug, Clone)]
pub struct IntegrationConnector {
    name: String,
    server: Value,
    tools: Vec<ToolSpec>,
    secrets: Vec<String>,
}

impl IntegrationConnector {
    /// Refused when the row cannot be handed over (not approved, an unknown
    /// transport, a remote one with no URL).
    pub fn new(row: &Row, entry: &ConnectorEntry, brok: &Path, workspace: &Path) -> Result<Self, String> {
        if !row.approved {
            return Err(format!("`{}` is waiting for `brok trust`", row.name));
        }
        let token = row.token_env.as_deref().filter(|v| is_env_name(v));
        let server = match row.transport.as_str() {
            "stdio" => json!({
                "type": "stdio",
                "command": brok,
                "args": ["-C", workspace, "integration", "exec", row.name],
            }),
            kind @ ("http" | "sse") => {
                let url = row.url.as_deref().filter(|u| u.starts_with("https://") || u.starts_with("http://"));
                let url = url.ok_or_else(|| format!("`{}` has no usable URL", row.name))?;
                let mut server = json!({ "type": kind, "url": url });
                if let Some(var) = token {
                    server["headers"] = json!({ "Authorization": format!("Bearer ${{{var}}}") });
                }
                server
            }
            other => return Err(format!("`{}` uses the unknown transport `{other}`", row.name)),
        };
        let tools = row
            .tools
            .iter()
            .map(|name| ToolSpec {
                name: name.clone(),
                description: String::new(),
                read_only: entry.read_only_tools.contains(name),
                network: true,
            })
            .collect();
        Ok(IntegrationConnector {
            name: row.name.clone(),
            server,
            tools,
            secrets: token.map(str::to_owned).into_iter().collect(),
        })
    }
}

fn is_env_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 128 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

impl ToolConnector for IntegrationConnector {
    fn id(&self) -> &str {
        &self.name
    }

    fn kind(&self) -> ConnectorKind {
        ConnectorKind::Mcp
    }

    fn tools(&self) -> Vec<ToolSpec> {
        self.tools.clone()
    }

    fn required_secrets(&self) -> Vec<String> {
        self.secrets.clone()
    }

    fn availability(&self) -> BoxFuture<'_, ConnectorAvailability> {
        Box::pin(async { ConnectorAvailability::Ready })
    }

    fn mcp_server(&self) -> Option<Value> {
        Some(self.server.clone())
    }

    fn invoke<'a>(&'a self, _call: &'a ToolInvocation) -> BoxFuture<'a, Result<ToolOutput, ConnectorError>> {
        // Only an agent calls these tools, through the server it is given.
        Box::pin(async { Err(ConnectorError::Unavailable("an integration is only reached by an agent".into())) })
    }
}

/// Parses `brok integration list --json`.
pub fn parse_list(text: &str) -> Result<Vec<Row>, String> {
    #[derive(Deserialize)]
    struct List {
        integrations: Vec<Row>,
    }
    serde_json::from_str::<List>(text).map(|list| list.integrations).map_err(|e| format!("unexpected output: {e}"))
}

/// The `brok` program: `$BROK_BIN`, else `brok` on `PATH`.
pub fn brok_program() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("BROK_BIN").map(PathBuf::from).filter(|p| p.is_absolute() && p.is_file()) {
        return Some(path);
    }
    std::env::split_paths(&std::env::var_os("PATH")?).map(|dir| dir.join("brok")).find(|p| p.is_file())
}

/// Builds the connectors switched on in `entries` from what brok reports for
/// `workspace`. Each one that cannot be used is skipped with a reason.
pub fn connectors(
    entries: &BTreeMap<String, ConnectorEntry>,
    workspace: &Path,
) -> (Vec<IntegrationConnector>, Vec<(String, String)>) {
    let wanted: Vec<_> = entries.iter().filter(|(_, entry)| entry.enabled).collect();
    if wanted.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let skip_all = |why: String| wanted.iter().map(|(name, _)| ((*name).clone(), why.clone())).collect();
    let Some(brok) = brok_program() else { return (Vec::new(), skip_all("`brok` is not on PATH".into())) };
    let rows = match list(&brok, workspace) {
        Ok(rows) => rows,
        Err(why) => return (Vec::new(), skip_all(why)),
    };
    from_rows(&rows, &wanted, &brok, workspace)
}

fn from_rows(
    rows: &[Row],
    wanted: &[(&String, &ConnectorEntry)],
    brok: &Path,
    workspace: &Path,
) -> (Vec<IntegrationConnector>, Vec<(String, String)>) {
    let mut built = Vec::new();
    let mut skipped = Vec::new();
    for (name, entry) in wanted {
        match rows.iter().find(|row| &row.name == *name) {
            None => skipped.push(((*name).clone(), "not installed with `brok integration add`".into())),
            Some(row) => match IntegrationConnector::new(row, entry, brok, workspace) {
                Ok(connector) => built.push(connector),
                Err(why) => skipped.push(((*name).clone(), why)),
            },
        }
    }
    (built, skipped)
}

fn list(brok: &Path, workspace: &Path) -> Result<Vec<Row>, String> {
    let mut child = std::process::Command::new(brok)
        .arg("-C")
        .arg(workspace)
        .args(["integration", "list", "--json"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run brok: {e}"))?;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(status)) => return Err(format!("`brok integration list` failed ({status})")),
            Ok(None) if std::time::Instant::now() > deadline => {
                let _ = child.kill();
                return Err("`brok integration list` did not answer in time".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(e.to_string()),
        }
    }
    let mut text = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take().expect("piped"), &mut text).map_err(|e| e.to_string())?;
    parse_list(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = r#"{"integrations":[
        {"name":"tickets","source":"registry","version":"1","transport":"http","url":"https://mcp.example.com/mcp",
         "command":null,"approved":true,"locked":true,"tools":["search_issues","create_issue"],"token_env":"TICKETS_TOKEN"},
        {"name":"db","source":"manual","version":null,"transport":"stdio","url":null,"command":"db-mcp",
         "approved":true,"locked":true,"tools":["query"]},
        {"name":"new","source":"manual","transport":"stdio","approved":false,"tools":["x"]}]}"#;

    fn entry(tools: &[&str]) -> ConnectorEntry {
        ConnectorEntry { enabled: true, read_only_tools: tools.iter().map(|t| (*t).to_owned()).collect() }
    }

    #[test]
    fn only_approved_enabled_integrations_become_connectors_with_user_marked_read_only_tools() {
        let rows = parse_list(LIST).unwrap();
        let (tickets, db, new, gone) = (entry(&["search_issues"]), entry(&[]), entry(&["x"]), entry(&[]));
        let names = ["tickets".to_owned(), "db".to_owned(), "new".to_owned(), "gone".to_owned()];
        let wanted = vec![(&names[0], &tickets), (&names[1], &db), (&names[2], &new), (&names[3], &gone)];
        let (built, skipped) = from_rows(&rows, &wanted, Path::new("/usr/bin/brok"), Path::new("/w"));
        assert_eq!(built.len(), 2);
        assert_eq!(skipped.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["new", "gone"]);
        let tickets = &built[0];
        assert_eq!(
            tickets.mcp_server().unwrap(),
            json!({ "type": "http", "url": "https://mcp.example.com/mcp",
                    "headers": { "Authorization": "Bearer ${TICKETS_TOKEN}" } })
        );
        let read_only: Vec<_> = tickets.tools().into_iter().filter(|t| t.read_only).map(|t| t.name).collect();
        assert_eq!(read_only, ["search_issues"]);
        assert_eq!(tickets.required_secrets(), ["TICKETS_TOKEN"]);
        let db = &built[1];
        assert_eq!(db.mcp_server().unwrap()["args"], json!(["-C", "/w", "integration", "exec", "db"]));
        assert!(db.tools().iter().all(|t| !t.read_only), "nothing is read-only unless the user says so");
    }

    #[test]
    fn a_connector_with_no_read_only_tool_is_not_handed_over() {
        let rows = parse_list(LIST).unwrap();
        let mut registry = super::super::connector::ConnectorRegistry::empty();
        let db = IntegrationConnector::new(&rows[1], &entry(&[]), Path::new("/b"), Path::new("/w")).unwrap();
        registry.register(std::sync::Arc::new(db)).unwrap();
        assert!(registry.hand("db").unwrap_err().contains("read_only_tools"));
        assert!(parse_list("not json").is_err());
    }
}
