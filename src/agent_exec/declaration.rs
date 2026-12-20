//! How a user declares agent-execution providers, and the registry built from
//! the declarations. Nothing reads a configuration file yet: this is the shape
//! `/work` (brokspace/brok#77) will parse from the user's settings.
//!
//! ```yaml
//! agent_exec:
//!   providers:
//!     claude:
//!       kind: claude          # claude | codex | gemini | qwen | command
//!       enabled: true         # off unless set: a declared provider is not even probed
//!       path: /usr/local/bin/claude   # optional except for command: PATH is searched
//!       env_pass: [ANTHROPIC_API_KEY] # names only; the environment is otherwise clean
//!       edit: true            # offer `edit` mode (claude, codex, command); off unless set
//!     reviewer:
//!       kind: command
//!       enabled: true
//!       path: /opt/tools/reviewer     # required, absolute
//!       version_args: [--version]
//!       modes: { read-only: ["--root={scope}", "--json"] }
//!       output: events                # events | text
//!       tools: [read, search]
//!       scope: enforced               # enforced | advisory (default advisory)
//!       reports_tokens: false
//! ```
//!
//! A declaration names a program the user trusts to run as them. It must come
//! from the user's own configuration (or be approved with `brok trust`, as a
//! `kind: cli` model provider is), never from a repository's `brok.yml` alone:
//! a repository must not be able to start a program on the machine.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use super::adapters::{self, OutputFormat, Template};
use super::{Mode, ProviderRegistry, ScopeSupport, ToolClass};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Claude,
    Codex,
    Gemini,
    Qwen,
    Command,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    kind: Kind,
    /// Off unless the user turns it on.
    #[serde(default)]
    enabled: bool,
    path: Option<PathBuf>,
    #[serde(default)]
    env_pass: Vec<String>,
    #[serde(default)]
    allow_untested_version: bool,
    /// Offers `edit` mode. Off unless set; see [`super::edit`].
    #[serde(default)]
    edit: bool,
    #[serde(default)]
    version_args: Vec<String>,
    #[serde(default)]
    modes: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    model_args: Vec<String>,
    #[serde(default)]
    resume_args: Vec<String>,
    output: Option<String>,
    tools: Option<Vec<String>>,
    scope: Option<String>,
    #[serde(default)]
    reports_tokens: bool,
}

/// The declared providers, validated in form but not yet built.
#[derive(Debug, Clone, Default)]
pub struct Declarations {
    entries: BTreeMap<String, Entry>,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A variable name: upper case letters, digits and `_`, and not one of the
/// runtime's own (`BROK_*`, which hold the bus token).
fn valid_variable(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && !name.starts_with("BROK_")
}

impl Declarations {
    /// Parses the `providers` map. Unknown keys, bad names and bad variable
    /// names are errors: a typo must not silently turn something on or off.
    pub fn from_value(value: &Value) -> Result<Declarations, String> {
        let entries: BTreeMap<String, Entry> =
            serde_json::from_value(value.clone()).map_err(|e| format!("agent_exec providers: {e}"))?;
        for (name, entry) in &entries {
            if !valid_name(name) {
                return Err(format!("`{name}` is not a valid provider name (lower case letters, digits and -)"));
            }
            if let Some(bad) = entry.env_pass.iter().find(|variable| !valid_variable(variable)) {
                return Err(format!("`{name}`: `{bad}` is not a variable name that can be passed on"));
            }
            if entry.edit && matches!(entry.kind, Kind::Gemini | Kind::Qwen) {
                return Err(format!("`{name}`: edit mode is offered for claude, codex and command providers only"));
            }
            if entry.modes.contains_key("edit") && !entry.edit {
                return Err(format!("`{name}`: declaring an `edit` mode needs `edit: true`"));
            }
            if entry.kind == Kind::Command {
                if entry.path.is_none() {
                    return Err(format!("`{name}`: a command provider needs an absolute `path`"));
                }
            } else if !entry.modes.is_empty()
                || entry.output.is_some()
                || entry.tools.is_some()
                || entry.scope.is_some()
            {
                return Err(format!("`{name}`: only `kind: command` takes modes, output, tools and scope"));
            }
        }
        Ok(Declarations { entries })
    }

    /// Names of the declared providers that are switched on.
    pub fn enabled(&self) -> Vec<String> {
        self.entries.iter().filter(|(_, entry)| entry.enabled).map(|(name, _)| name.clone()).collect()
    }
}

/// What [`build`] made.
pub struct Built {
    pub registry: ProviderRegistry,
    /// Providers that are switched on but cannot be built, with the reason.
    pub skipped: Vec<(String, String)>,
}

fn template(entry: &Entry) -> Result<Template, String> {
    let mut args = BTreeMap::new();
    for (mode, list) in &entry.modes {
        let mode = Mode::parse(mode).ok_or_else(|| format!("`{mode}` is not a mode (read-only, plan or edit)"))?;
        args.insert(mode, list.clone());
    }
    let tools = match &entry.tools {
        None => BTreeSet::from([ToolClass::Read, ToolClass::Search]),
        Some(names) => names
            .iter()
            .map(|name| ToolClass::parse(name).ok_or_else(|| format!("`{name}` is not a tool class")))
            .collect::<Result<_, _>>()?,
    };
    Ok(Template {
        version_args: entry.version_args.clone(),
        args,
        model_args: entry.model_args.clone(),
        resume_args: entry.resume_args.clone(),
        output: match entry.output.as_deref() {
            None | Some("text") => OutputFormat::Text,
            Some("events") => OutputFormat::Events,
            Some(other) => return Err(format!("`output` is `{other}`: use text or events")),
        },
        tools,
        scope: match entry.scope.as_deref() {
            None | Some("advisory") => ScopeSupport::Advisory,
            Some("enforced") => ScopeSupport::Enforced,
            Some(other) => return Err(format!("`scope` is `{other}`: use enforced or advisory")),
        },
        reports_tokens: entry.reports_tokens,
    })
}

fn program(entry: &Entry, workspace: &Path) -> Result<PathBuf, String> {
    let program = match (&entry.path, entry.kind) {
        (Some(path), _) if !path.is_absolute() => return Err(format!("`path` {} must be absolute", path.display())),
        (Some(path), _) => path.clone(),
        (None, Kind::Command) => return Err("a command provider needs a `path`".into()),
        (None, _) => crate::cli::on_path(name_of(entry.kind))
            .ok_or_else(|| format!("`{}` is not on PATH", name_of(entry.kind)))?,
    };
    if !program.is_file() {
        return Err(format!("{} is not a file", program.display()));
    }
    if crate::cli::canonical(&program).starts_with(crate::cli::canonical(workspace)) {
        return Err(format!(
            "{} is inside the workspace: only a program installed outside it is run",
            program.display()
        ));
    }
    Ok(program)
}

fn name_of(kind: Kind) -> &'static str {
    match kind {
        Kind::Claude => "claude",
        Kind::Codex => "codex",
        Kind::Gemini => "gemini",
        Kind::Qwen => "qwen",
        Kind::Command => "command",
    }
}

/// Builds the providers that are switched on. Nothing is started: a program is
/// only looked up. With no declaration, or none enabled, the registry is empty
/// and the agent behaves as it always did.
pub fn build(declarations: &Declarations, workspace: &Path) -> Built {
    let mut built = Built { registry: ProviderRegistry::empty(), skipped: Vec::new() };
    for (name, entry) in declarations.entries.iter().filter(|(_, entry)| entry.enabled) {
        let provider = program(entry, workspace).and_then(|program| match entry.kind {
            Kind::Claude => {
                Ok(adapters::claude_with(program, entry.env_pass.clone(), entry.allow_untested_version, entry.edit))
            }
            Kind::Codex => {
                Ok(adapters::codex_with(program, entry.env_pass.clone(), entry.allow_untested_version, entry.edit))
            }
            Kind::Gemini => Ok(adapters::gemini(program, entry.env_pass.clone(), entry.allow_untested_version)),
            Kind::Qwen => Ok(adapters::qwen(program, entry.env_pass.clone(), entry.allow_untested_version)),
            Kind::Command => {
                template(entry).and_then(|template| adapters::command(name, program, template, entry.env_pass.clone()))
            }
        });
        match provider {
            Ok(provider) => {
                if let Err(why) = built.registry.register(Arc::new(provider)) {
                    built.skipped.push((name.clone(), why));
                }
            }
            Err(why) => built.skipped.push((name.clone(), why)),
        }
    }
    built
}

#[cfg(all(test, unix))]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::agent_exec::runner::tests::script;

    fn parse(value: Value) -> Result<Declarations, String> {
        Declarations::from_value(&value)
    }

    #[test]
    fn nothing_declared_or_enabled_builds_an_empty_registry() {
        let dir = tempfile::tempdir().unwrap();
        let none = parse(json!({})).unwrap();
        assert!(build(&none, dir.path()).registry.is_empty());
        let off = parse(json!({ "claude": { "kind": "claude", "path": "/bin/sh" } })).unwrap();
        assert!(off.enabled().is_empty(), "a declared provider is off unless enabled");
        let built = build(&off, dir.path());
        assert!(built.registry.is_empty() && built.skipped.is_empty());
    }

    #[test]
    fn unknown_keys_bad_names_and_secret_looking_variables_are_refused() {
        assert!(parse(json!({ "claude": { "kind": "claude", "enable": true } })).is_err(), "a typo is an error");
        assert!(parse(json!({ "Claude": { "kind": "claude" } })).is_err());
        assert!(parse(json!({ "x": { "kind": "aider" } })).is_err());
        assert!(parse(json!({ "x": { "kind": "claude", "env_pass": ["BROK_TOKEN"] } })).is_err());
        assert!(
            parse(json!({ "x": { "kind": "claude", "env_pass": ["ANTHROPIC_API_KEY=sk-123"] } })).is_err(),
            "names only"
        );
        assert!(parse(json!({ "x": { "kind": "claude", "modes": { "read-only": ["--x"] } } })).is_err());
        assert!(parse(json!({ "x": { "kind": "command" } })).is_err(), "a command needs a path");
        assert!(parse(json!({ "x": { "kind": "claude", "env_pass": ["ANTHROPIC_API_KEY"] } })).is_ok());
        assert!(parse(json!({ "x": { "kind": "gemini", "edit": true } })).is_err(), "no edit for gemini");
        assert!(
            parse(json!({ "x": { "kind": "command", "path": "/x", "modes": { "edit": ["{scope}"] } } })).is_err(),
            "an edit template needs edit: true"
        );
        assert!(parse(json!({ "x": { "kind": "codex", "edit": true } })).is_ok());
    }

    #[test]
    fn enabled_providers_are_built_and_unusable_ones_are_skipped_with_a_reason() {
        let dir = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        let program = script(tools.path(), "reviewer", "echo hi");
        let workspace_program = script(dir.path(), "inside", "echo hi");
        let declared = parse(json!({
            "reviewer": { "kind": "command", "enabled": true, "path": program, "modes": { "read-only": ["--root={scope}"] }, "scope": "enforced" },
            "inside": { "kind": "command", "enabled": true, "path": workspace_program, "modes": { "read-only": ["{scope}"] } },
            "missing": { "kind": "claude", "enabled": true, "path": dir.path().join("nope") },
            "relative": { "kind": "codex", "enabled": true, "path": "bin/codex" },
            "bad": { "kind": "command", "enabled": true, "path": program, "modes": { "read-only": ["--yolo"] } },
            "disabled": { "kind": "claude", "path": program },
        }))
        .unwrap();
        let built = build(&declared, dir.path());
        assert_eq!(built.registry.ids(), vec!["reviewer".to_owned()]);
        let reasons: BTreeMap<_, _> = built.skipped.iter().cloned().collect();
        assert!(reasons["inside"].contains("inside the workspace"), "{reasons:?}");
        assert!(reasons["missing"].contains("not a file") && reasons["relative"].contains("absolute"), "{reasons:?}");
        assert!(reasons["bad"].contains("yolo"), "{reasons:?}");
        assert!(!reasons.contains_key("disabled"));
    }
}
