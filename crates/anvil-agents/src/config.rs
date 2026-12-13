//! Pure, string-in/string-out edits of agent MCP configuration files.
//!
//! Only the `anvil` server entry (`mcpServers.anvil`, `servers.anvil`,
//! `mcp.servers.anvil` in JSON, or `mcp_servers.anvil` in TOML) is ever
//! touched: every other key, server, setting and (TOML) comment is preserved.
//! A document that cannot be parsed is reported as an error and never rewritten.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Serialize;
use serde_json::{Map, Value};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table};

use crate::error::{AgentError, Result};

/// Key of the anvil entry inside the servers table.
pub const SERVER_KEY: &str = "anvil";
pub const JSON_SERVERS_KEY: &str = "mcpServers";
pub const VSCODE_SERVERS_KEY: &str = "servers";
pub const OPENCODE_SERVERS_KEY: &str = "mcp";
pub const OPENCODE_NESTED_SERVERS_KEY: &str = "servers";
pub const TOML_SERVERS_KEY: &str = "mcp_servers";

/// Shape of a JSON MCP configuration document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JsonLayout {
    /// Standard `{ "mcpServers": { "anvil": { "command": "...", "args": [...], "env": {...} } } }`.
    #[default]
    McpServers,
    /// VS Code `{ "servers": { "anvil": { "type": "stdio", "command": "...", "args": [...], "env": {...} } } }`.
    Servers,
    /// OpenCode `{ "mcp": { "servers": { "anvil": { "type": "local", "command": ["...", "mcp"], "environment": {...} } } } }`.
    OpenCode,
    /// GitHub Copilot CLI `~/.copilot/mcp-config.json`:
    /// `{ "mcpServers": { "anvil": { "type": "local", "command": "...", "args": [...], "env": {...}, "tools": ["*"] } } }`.
    /// `tools` is only added when absent, so a user's restriction is kept.
    CopilotCli,
}

impl JsonLayout {
    fn servers_key(self) -> &'static str {
        match self {
            JsonLayout::McpServers | JsonLayout::CopilotCli => JSON_SERVERS_KEY,
            JsonLayout::Servers => VSCODE_SERVERS_KEY,
            JsonLayout::OpenCode => OPENCODE_SERVERS_KEY,
        }
    }

    fn env_key(self) -> &'static str {
        match self {
            JsonLayout::OpenCode => "environment",
            JsonLayout::McpServers | JsonLayout::Servers | JsonLayout::CopilotCli => "env",
        }
    }

    /// Advice for a JSON file that does not parse.
    fn parse_hint(self) -> &'static str {
        match self {
            JsonLayout::McpServers | JsonLayout::CopilotCli => {
                "it may contain comments or trailing commas (JSONC), which anvil does not edit: fix it, or add the `anvil` entry by hand from `anvil agents print-config`"
            }
            JsonLayout::Servers => {
                "it may contain comments or trailing commas (JSONC), which anvil does not edit: fix it, or add the `anvil` entry by hand from `anvil agents print-config --format vscode`"
            }
            JsonLayout::OpenCode => {
                "it may contain comments or trailing commas (JSONC), which anvil does not edit: fix it, or add the `anvil` entry by hand from `anvil agents print-config --format opencode`"
            }
        }
    }
}

/// Advice for a TOML file that does not parse.
const TOML_PARSE_HINT: &str = "fix or move it and retry";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ConfigFormat {
    Json,
    Toml,
}

impl ConfigFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            ConfigFormat::Json => "JSON",
            ConfigFormat::Toml => "TOML",
        }
    }
}

/// The MCP server entry anvil registers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpEntry {
    /// Absolute path of `ANVIL_HOME/bin/anvil(.exe)`.
    pub command: String,
    pub args: Vec<String>,
    /// Environment variables injected into the MCP server process (e.g. `ANVIL_HOME`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Emit `"type": "stdio"` (Claude Code CLI).
    pub stdio_type: bool,
}

impl McpEntry {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            args: vec!["mcp".into()],
            env: BTreeMap::new(),
            stdio_type: false,
        }
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    pub fn with_stdio_type(mut self) -> Self {
        self.stdio_type = true;
        self
    }

    /// The entry as a JSON object (`type` first when present).
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        if self.stdio_type {
            obj.insert("type".into(), Value::from("stdio"));
        }
        obj.insert("command".into(), Value::from(self.command.as_str()));
        obj.insert("args".into(), Value::from(self.args.clone()));
        if !self.env.is_empty() {
            let mut env_obj = Map::new();
            for (k, v) in &self.env {
                env_obj.insert(k.clone(), Value::from(v.as_str()));
            }
            obj.insert("env".into(), Value::Object(env_obj));
        }
        Value::Object(obj)
    }

    /// The entry rendered for OpenCode's `opencode.json` (`type: "local"`, `command: [...]`, `environment: {...}`).
    pub fn to_opencode_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("type".into(), Value::from("local"));
        let mut cmd = Vec::with_capacity(1 + self.args.len());
        cmd.push(Value::from(self.command.as_str()));
        cmd.extend(self.args.iter().map(|a| Value::from(a.as_str())));
        obj.insert("command".into(), Value::Array(cmd));
        if !self.env.is_empty() {
            let mut env_obj = Map::new();
            for (k, v) in &self.env {
                env_obj.insert(k.clone(), Value::from(v.as_str()));
            }
            obj.insert("environment".into(), Value::Object(env_obj));
        }
        Value::Object(obj)
    }

    /// The entry rendered for Copilot CLI's `mcp-config.json` (`type: "local"`, `tools: ["*"]`).
    pub fn to_copilot_cli_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("type".into(), Value::from("local"));
        if let Value::Object(base) = self.to_json() {
            obj.extend(base.into_iter().filter(|(k, _)| k != "type"));
        }
        obj.insert("tools".into(), Value::from(vec!["*"]));
        Value::Object(obj)
    }

    fn to_layout_json(&self, layout: JsonLayout) -> Value {
        match layout {
            JsonLayout::OpenCode => self.to_opencode_json(),
            JsonLayout::CopilotCli => self.to_copilot_cli_json(),
            JsonLayout::McpServers | JsonLayout::Servers => self.to_json(),
        }
    }
}

/// `Some(new_text)` if the document must change, `None` if it is already up to date.
pub type Edit = Option<String>;

fn invalid(path: &Path, format: ConfigFormat, message: impl ToString, hint: &'static str) -> AgentError {
    AgentError::InvalidConfig {
        path: path.to_path_buf(),
        format: format.as_str(),
        message: message.to_string(),
        hint,
    }
}

fn structure(path: &Path, message: impl Into<String>) -> AgentError {
    AgentError::UnexpectedStructure {
        path: path.to_path_buf(),
        message: message.into(),
    }
}

// ---------------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------------

fn parse_json_root(path: &Path, text: Option<&str>, layout: JsonLayout) -> Result<Map<String, Value>> {
    let text = text.unwrap_or("");
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(structure(path, "the top-level JSON value is not an object")),
        Err(e) => Err(invalid(path, ConfigFormat::Json, e, layout.parse_hint())),
    }
}

fn render_json(map: Map<String, Value>) -> String {
    let mut text = serde_json::to_string_pretty(&Value::Object(map)).expect("JSON values always serialize");
    text.push('\n');
    text
}

/// Insert or update `mcpServers.anvil`. Extra keys a user added to the anvil
/// entry (`disabled`, extra `env` keys, ...) are kept; `command`/`args`/`type`
/// and anvil's own `env` entries are enforced.
pub fn json_upsert(path: &Path, text: Option<&str>, entry: &McpEntry) -> Result<Edit> {
    json_upsert_with_layout(path, text, entry, JsonLayout::McpServers)
}

fn extract_command(entry: &Value) -> String {
    match entry.get("command") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr.first().and_then(Value::as_str).unwrap_or_default().to_string(),
        _ => String::new(),
    }
}

fn upsert_server_entry(servers: &mut Map<String, Value>, desired: Value, env_key: &str, layout: JsonLayout) {
    match servers.get_mut(SERVER_KEY) {
        Some(Value::Object(existing)) => {
            for (k, v) in desired.as_object().expect("entry is an object") {
                if k == env_key {
                    if let Some(desired_env) = v.as_object() {
                        match existing.get_mut(env_key) {
                            Some(Value::Object(existing_env)) => {
                                for (ek, ev) in desired_env {
                                    if existing_env.get(ek) != Some(ev) {
                                        existing_env.insert(ek.clone(), ev.clone());
                                    }
                                }
                            }
                            _ => {
                                existing.insert(k.clone(), v.clone());
                            }
                        }
                        continue;
                    }
                }
                // Copilot CLI: a user's own `tools` restriction wins over anvil's `["*"]`.
                if layout == JsonLayout::CopilotCli && k == "tools" && existing.contains_key(k) {
                    continue;
                }
                if existing.get(k) != Some(v) {
                    existing.insert(k.clone(), v.clone());
                }
            }
        }
        _ => {
            servers.insert(SERVER_KEY.into(), desired);
        }
    }
}

/// Insert or update `<servers_key>.anvil` using the given [`JsonLayout`].
pub fn json_upsert_with_layout(path: &Path, text: Option<&str>, entry: &McpEntry, layout: JsonLayout) -> Result<Edit> {
    let servers_key = layout.servers_key();
    let env_key = layout.env_key();
    let original = parse_json_root(path, text, layout)?;
    let mut root = original.clone();
    let desired = entry.to_layout_json(layout);
    if layout == JsonLayout::OpenCode {
        let mcp = root
            .entry(OPENCODE_SERVERS_KEY)
            .or_insert_with(|| Value::Object(Map::new()));
        let Value::Object(mcp) = mcp else {
            return Err(structure(path, format!("`{OPENCODE_SERVERS_KEY}` is not an object")));
        };
        let servers = mcp
            .entry(OPENCODE_NESTED_SERVERS_KEY)
            .or_insert_with(|| Value::Object(Map::new()));
        let Value::Object(servers) = servers else {
            return Err(structure(
                path,
                format!("`{OPENCODE_SERVERS_KEY}.{OPENCODE_NESTED_SERVERS_KEY}` is not an object"),
            ));
        };
        upsert_server_entry(servers, desired, env_key, layout);
    } else {
        let servers = root.entry(servers_key).or_insert_with(|| Value::Object(Map::new()));
        let Value::Object(servers) = servers else {
            return Err(structure(path, format!("`{servers_key}` is not an object")));
        };
        upsert_server_entry(servers, desired, env_key, layout);
    }
    let changed = text.is_none_or(|t| t.trim().is_empty()) || root != original;
    Ok(changed.then(|| render_json(root)))
}

/// Remove `mcpServers.anvil` (nothing else).
pub fn json_remove(path: &Path, text: &str) -> Result<Edit> {
    json_remove_with_layout(path, text, JsonLayout::McpServers)
}

/// Remove `<servers_key>.anvil` (nothing else) for the given [`JsonLayout`].
pub fn json_remove_with_layout(path: &Path, text: &str, layout: JsonLayout) -> Result<Edit> {
    let servers_key = layout.servers_key();
    let mut root = parse_json_root(path, Some(text), layout)?;
    let removed = if layout == JsonLayout::OpenCode {
        match root.get_mut(OPENCODE_SERVERS_KEY) {
            Some(Value::Object(mcp)) => match mcp.get_mut(OPENCODE_NESTED_SERVERS_KEY) {
                Some(Value::Object(servers)) => servers.shift_remove(SERVER_KEY).is_some(),
                Some(_) => {
                    return Err(structure(
                        path,
                        format!("`{OPENCODE_SERVERS_KEY}.{OPENCODE_NESTED_SERVERS_KEY}` is not an object"),
                    ))
                }
                None => false,
            },
            Some(_) => return Err(structure(path, format!("`{OPENCODE_SERVERS_KEY}` is not an object"))),
            None => false,
        }
    } else {
        match root.get_mut(servers_key) {
            Some(Value::Object(servers)) => servers.shift_remove(SERVER_KEY).is_some(),
            Some(_) => return Err(structure(path, format!("`{servers_key}` is not an object"))),
            None => false,
        }
    };
    Ok(removed.then(|| render_json(root)))
}

/// `command` of the anvil entry, if one is configured.
pub fn json_inspect(path: &Path, text: &str) -> Result<Option<String>> {
    json_inspect_with_layout(path, text, JsonLayout::McpServers)
}

/// `command` executable of `<servers_key>.anvil`, if one is configured.
pub fn json_inspect_with_layout(path: &Path, text: &str, layout: JsonLayout) -> Result<Option<String>> {
    let servers_key = layout.servers_key();
    let root = parse_json_root(path, Some(text), layout)?;
    if layout == JsonLayout::OpenCode {
        let mcp = match root.get(OPENCODE_SERVERS_KEY) {
            None => return Ok(None),
            Some(Value::Object(mcp)) => mcp,
            Some(_) => return Err(structure(path, format!("`{OPENCODE_SERVERS_KEY}` is not an object"))),
        };
        let servers = match mcp.get(OPENCODE_NESTED_SERVERS_KEY) {
            None => return Ok(None),
            Some(Value::Object(servers)) => servers,
            Some(_) => {
                return Err(structure(
                    path,
                    format!("`{OPENCODE_SERVERS_KEY}.{OPENCODE_NESTED_SERVERS_KEY}` is not an object"),
                ))
            }
        };
        return Ok(servers.get(SERVER_KEY).map(extract_command));
    }
    let servers = match root.get(servers_key) {
        None => return Ok(None),
        Some(Value::Object(servers)) => servers,
        Some(_) => return Err(structure(path, format!("`{servers_key}` is not an object"))),
    };
    Ok(servers.get(SERVER_KEY).map(extract_command))
}

// ---------------------------------------------------------------------------
// TOML (Codex), via toml_edit to keep comments and formatting
// ---------------------------------------------------------------------------

fn parse_toml(path: &Path, text: &str) -> Result<DocumentMut> {
    text.parse::<DocumentMut>()
        .map_err(|e| invalid(path, ConfigFormat::Toml, e.to_string().trim(), TOML_PARSE_HINT))
}

fn string_array(items: &[String]) -> Array {
    items.iter().map(String::as_str).collect()
}

fn inline_env_table(env: &BTreeMap<String, String>) -> InlineTable {
    let mut tbl = InlineTable::new();
    for (k, v) in env {
        tbl.insert(k, v.as_str().into());
    }
    tbl
}

/// Insert or update `[mcp_servers.anvil]`, preserving everything else.
pub fn toml_upsert(path: &Path, text: Option<&str>, entry: &McpEntry) -> Result<Edit> {
    let original = text.unwrap_or("");
    let mut doc = parse_toml(path, original)?;
    let root = doc.as_table_mut();
    if !root.contains_key(TOML_SERVERS_KEY) {
        let mut servers = Table::new();
        servers.set_implicit(true); // no bare `[mcp_servers]` header
        root.insert(TOML_SERVERS_KEY, Item::Table(servers));
    }
    let servers = root
        .get_mut(TOML_SERVERS_KEY)
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| structure(path, format!("`{TOML_SERVERS_KEY}` is not a table")))?;

    let args = string_array(&entry.args);
    match servers.get_mut(SERVER_KEY).and_then(Item::as_table_like_mut) {
        Some(existing) => {
            if existing.get("command").and_then(Item::as_str) != Some(entry.command.as_str()) {
                existing.insert("command", toml_edit::value(entry.command.as_str()));
            }
            let current: Option<Vec<&str>> = existing
                .get("args")
                .and_then(Item::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect());
            if current != Some(entry.args.iter().map(String::as_str).collect()) {
                existing.insert("args", toml_edit::value(args));
            }
            if !entry.env.is_empty() {
                match existing.get_mut("env").and_then(Item::as_table_like_mut) {
                    Some(existing_env) => {
                        for (k, v) in &entry.env {
                            if existing_env.get(k).and_then(Item::as_str) != Some(v.as_str()) {
                                existing_env.insert(k, toml_edit::value(v.as_str()));
                            }
                        }
                    }
                    None => {
                        existing.insert("env", toml_edit::value(inline_env_table(&entry.env)));
                    }
                }
            }
        }
        None => {
            let mut table = Table::new();
            table.insert("command", toml_edit::value(entry.command.as_str()));
            table.insert("args", toml_edit::value(args));
            if !entry.env.is_empty() {
                table.insert("env", toml_edit::value(inline_env_table(&entry.env)));
            }
            servers.insert(SERVER_KEY, Item::Table(table));
        }
    }
    let mut rendered = doc.to_string();
    if !rendered.is_empty() && !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    Ok((text.is_none() || rendered != original).then_some(rendered))
}

/// Remove `[mcp_servers.anvil]` (nothing else).
pub fn toml_remove(path: &Path, text: &str) -> Result<Edit> {
    let mut doc = parse_toml(path, text)?;
    let removed = match doc.as_table_mut().get_mut(TOML_SERVERS_KEY) {
        None => false,
        Some(item) => item
            .as_table_like_mut()
            .ok_or_else(|| structure(path, format!("`{TOML_SERVERS_KEY}` is not a table")))?
            .remove(SERVER_KEY)
            .is_some(),
    };
    Ok(removed.then(|| doc.to_string()))
}

pub fn toml_inspect(path: &Path, text: &str) -> Result<Option<String>> {
    let doc = parse_toml(path, text)?;
    let servers = match doc.get(TOML_SERVERS_KEY) {
        None => return Ok(None),
        Some(item) => item
            .as_table_like()
            .ok_or_else(|| structure(path, format!("`{TOML_SERVERS_KEY}` is not a table")))?,
    };
    Ok(servers
        .get(SERVER_KEY)
        .map(|e| e.get("command").and_then(Item::as_str).unwrap_or_default().to_string()))
}

// ---------------------------------------------------------------------------
// Format dispatch
// ---------------------------------------------------------------------------

pub fn upsert(format: ConfigFormat, path: &Path, text: Option<&str>, entry: &McpEntry) -> Result<Edit> {
    upsert_with_layout(format, JsonLayout::McpServers, path, text, entry)
}

pub fn upsert_with_layout(
    format: ConfigFormat,
    layout: JsonLayout,
    path: &Path,
    text: Option<&str>,
    entry: &McpEntry,
) -> Result<Edit> {
    match format {
        ConfigFormat::Json => json_upsert_with_layout(path, text, entry, layout),
        ConfigFormat::Toml => toml_upsert(path, text, entry),
    }
}

pub fn remove(format: ConfigFormat, path: &Path, text: &str) -> Result<Edit> {
    remove_with_layout(format, JsonLayout::McpServers, path, text)
}

pub fn remove_with_layout(format: ConfigFormat, layout: JsonLayout, path: &Path, text: &str) -> Result<Edit> {
    match format {
        ConfigFormat::Json => json_remove_with_layout(path, text, layout),
        ConfigFormat::Toml => toml_remove(path, text),
    }
}

pub fn inspect(format: ConfigFormat, path: &Path, text: &str) -> Result<Option<String>> {
    inspect_with_layout(format, JsonLayout::McpServers, path, text)
}

pub fn inspect_with_layout(
    format: ConfigFormat,
    layout: JsonLayout,
    path: &Path,
    text: &str,
) -> Result<Option<String>> {
    match format {
        ConfigFormat::Json => json_inspect_with_layout(path, text, layout),
        ConfigFormat::Toml => toml_inspect(path, text),
    }
}

/// Stand-alone snippet for any MCP client (`anvil agents print-config`).
pub fn generic_snippet(format: ConfigFormat, entry: &McpEntry) -> String {
    generic_snippet_with_layout(format, JsonLayout::McpServers, entry)
}

/// Stand-alone snippet using a specific [`JsonLayout`] (e.g. VS Code `servers` or OpenCode `mcp.servers`).
pub fn generic_snippet_with_layout(format: ConfigFormat, layout: JsonLayout, entry: &McpEntry) -> String {
    match format {
        ConfigFormat::Json => {
            let mut servers = Map::new();
            let rendered = if layout == JsonLayout::Servers {
                entry.clone().with_stdio_type().to_layout_json(layout)
            } else {
                entry.to_layout_json(layout)
            };
            servers.insert(SERVER_KEY.into(), rendered);
            let mut root = Map::new();
            if layout == JsonLayout::OpenCode {
                let mut mcp = Map::new();
                mcp.insert(OPENCODE_NESTED_SERVERS_KEY.into(), Value::Object(servers));
                root.insert(OPENCODE_SERVERS_KEY.into(), Value::Object(mcp));
            } else {
                root.insert(layout.servers_key().into(), Value::Object(servers));
            }
            render_json(root)
        }
        ConfigFormat::Toml => toml_upsert(Path::new("snippet.toml"), None, entry)
            .expect("an empty document is valid TOML")
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = r"C:\Users\Eve\AppData\Local\anvil\bin\anvil.exe";

    fn p() -> &'static Path {
        Path::new("config")
    }

    #[test]
    fn json_upsert_preserves_everything_else() {
        let text = r#"{
  "apiKey": "sk-secret",
  "baseURL": "https://example.invalid/v1",
  "model": "m",
  "hooks": {"preToolUse": [{"command": "echo hi"}]},
  "mcpServers": {"other": {"command": "node", "args": ["x.js"]}}
}"#;
        let entry = McpEntry::new(EXE);
        let new = json_upsert(p(), Some(text), &entry).unwrap().unwrap();
        let v: Value = serde_json::from_str(&new).unwrap();
        assert_eq!(v["apiKey"], "sk-secret");
        assert_eq!(v["baseURL"], "https://example.invalid/v1");
        assert_eq!(v["hooks"]["preToolUse"][0]["command"], "echo hi");
        assert_eq!(v["mcpServers"]["other"]["args"][0], "x.js");
        assert_eq!(v["mcpServers"]["anvil"]["command"], EXE);
        assert_eq!(v["mcpServers"]["anvil"]["args"], serde_json::json!(["mcp"]));
        assert!(v["mcpServers"]["anvil"].get("type").is_none());
        // Key order is preserved.
        let keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["apiKey", "baseURL", "model", "hooks", "mcpServers"]);

        // Idempotent.
        assert_eq!(json_upsert(p(), Some(&new), &entry).unwrap(), None);
        assert_eq!(json_inspect(p(), &new).unwrap().as_deref(), Some(EXE));

        // Removal restores the other servers.
        let removed = json_remove(p(), &new).unwrap().unwrap();
        let v: Value = serde_json::from_str(&removed).unwrap();
        assert!(v["mcpServers"].get("anvil").is_none());
        assert!(v["mcpServers"].get("other").is_some());
        assert_eq!(v["apiKey"], "sk-secret");
        assert_eq!(json_remove(p(), &removed).unwrap(), None);
        assert_eq!(json_inspect(p(), &removed).unwrap(), None);
    }

    #[test]
    fn json_updates_stale_entry_but_keeps_user_keys() {
        let text = r#"{"mcpServers":{"anvil":{"command":"/old/anvil","args":["mcp"],"env":{"X":"1"}}}}"#;
        let entry = McpEntry::new("/new/anvil").with_stdio_type();
        let new = json_upsert(p(), Some(text), &entry).unwrap().unwrap();
        let v: Value = serde_json::from_str(&new).unwrap();
        assert_eq!(v["mcpServers"]["anvil"]["command"], "/new/anvil");
        assert_eq!(v["mcpServers"]["anvil"]["type"], "stdio");
        assert_eq!(v["mcpServers"]["anvil"]["env"]["X"], "1");
    }

    #[test]
    fn json_new_or_empty_file() {
        let entry = McpEntry::new("/a/anvil");
        for text in [None, Some(""), Some("  \n")] {
            let new = json_upsert(p(), text, &entry).unwrap().unwrap();
            let v: Value = serde_json::from_str(&new).unwrap();
            assert_eq!(
                v,
                serde_json::json!({"mcpServers": {"anvil": {"command": "/a/anvil", "args": ["mcp"]}}})
            );
        }
    }

    #[test]
    fn json_rejects_corrupt_or_unexpected_documents() {
        let entry = McpEntry::new("/a/anvil");
        let err = json_upsert(p(), Some("{\"apiKey\": \"x\","), &entry).unwrap_err();
        assert!(matches!(err, AgentError::InvalidConfig { format: "JSON", .. }), "{err}");
        assert!(err.to_string().contains("left untouched"));
        assert!(matches!(
            json_upsert(p(), Some("[1, 2]"), &entry).unwrap_err(),
            AgentError::UnexpectedStructure { .. }
        ));
        assert!(matches!(
            json_upsert(p(), Some(r#"{"mcpServers": []}"#), &entry).unwrap_err(),
            AgentError::UnexpectedStructure { .. }
        ));
        assert!(json_remove(p(), "{oops").is_err());
        assert!(json_remove(p(), r#"{"mcpServers": 1}"#).is_err());
        assert!(json_inspect(p(), r#"{"mcpServers": 1}"#).is_err());
        assert_eq!(json_inspect(p(), r#"{"other": 1}"#).unwrap(), None);
    }

    const CODEX: &str = r#"# Codex configuration
model = "gpt-5" # inline comment

[mcp_servers.docs]
command = "npx"   # keep spacing
args = ["-y", "docs-mcp"]

# trailing section
[profiles.fast]
model = "mini"
"#;

    #[test]
    fn toml_upsert_preserves_comments_and_sections() {
        let entry = McpEntry::new(EXE);
        let new = toml_upsert(p(), Some(CODEX), &entry).unwrap().unwrap();
        // Every original line is kept verbatim and in order; the new table is
        // grouped with its sibling `[mcp_servers.docs]`.
        let mut new_lines = new.lines();
        for line in CODEX.lines() {
            assert!(new_lines.any(|l| l == line), "line {line:?} lost or reordered:\n{new}");
        }
        assert!(
            new.find("[mcp_servers.anvil]").unwrap() < new.find("[profiles.fast]").unwrap(),
            "{new}"
        );
        let doc: DocumentMut = new.parse().unwrap();
        assert_eq!(doc["mcp_servers"]["anvil"]["command"].as_str(), Some(EXE));
        assert_eq!(doc["mcp_servers"]["anvil"]["args"][0].as_str(), Some("mcp"));
        assert_eq!(doc["mcp_servers"]["docs"]["command"].as_str(), Some("npx"));
        assert!(!new.contains("\n[mcp_servers]\n"), "no bare header: {new}");

        assert_eq!(toml_upsert(p(), Some(&new), &entry).unwrap(), None, "idempotent");
        assert_eq!(toml_inspect(p(), &new).unwrap().as_deref(), Some(EXE));

        // Update in place.
        let moved = toml_upsert(p(), Some(&new), &McpEntry::new("/new/anvil"))
            .unwrap()
            .unwrap();
        assert_eq!(moved.matches("[mcp_servers.anvil]").count(), 1);
        assert!(moved.contains("/new/anvil") && !moved.contains(EXE));
        assert!(moved.contains("# inline comment") && moved.contains("# keep spacing"));

        let removed = toml_remove(p(), &new).unwrap().unwrap();
        assert_eq!(removed, CODEX, "removal restores the original document");
        assert_eq!(toml_remove(p(), &removed).unwrap(), None);
    }

    #[test]
    fn toml_new_file_and_inline_tables() {
        let entry = McpEntry::new("/a/anvil");
        let new = toml_upsert(p(), None, &entry).unwrap().unwrap();
        assert_eq!(new, "[mcp_servers.anvil]\ncommand = \"/a/anvil\"\nargs = [\"mcp\"]\n");

        let inline = "mcp_servers = { other = { command = \"x\" } }\n";
        let new = toml_upsert(p(), Some(inline), &entry).unwrap().unwrap();
        let doc: DocumentMut = new.parse().unwrap();
        assert_eq!(doc["mcp_servers"]["anvil"]["command"].as_str(), Some("/a/anvil"));
        assert_eq!(doc["mcp_servers"]["other"]["command"].as_str(), Some("x"));
    }

    #[test]
    fn toml_rejects_corrupt_documents() {
        let entry = McpEntry::new("/a/anvil");
        let err = toml_upsert(p(), Some("model = \"x\"\n[mcp_servers\n"), &entry).unwrap_err();
        assert!(matches!(err, AgentError::InvalidConfig { format: "TOML", .. }), "{err}");
        assert!(matches!(
            toml_upsert(p(), Some("mcp_servers = 3\n"), &entry).unwrap_err(),
            AgentError::UnexpectedStructure { .. }
        ));
    }

    #[test]
    fn windows_paths_round_trip_in_toml() {
        let entry = McpEntry::new(EXE).with_env("ANVIL_HOME", r"C:\Users\Eve\AppData\Local\anvil");
        let text = generic_snippet(ConfigFormat::Toml, &entry);
        assert_eq!(toml_inspect(p(), &text).unwrap().as_deref(), Some(EXE));
        let doc: DocumentMut = text.parse().unwrap();
        assert_eq!(
            doc["mcp_servers"]["anvil"]["env"]["ANVIL_HOME"].as_str(),
            Some(r"C:\Users\Eve\AppData\Local\anvil")
        );
        let json = generic_snippet(ConfigFormat::Json, &entry);
        assert_eq!(json_inspect(p(), &json).unwrap().as_deref(), Some(EXE));
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            v["mcpServers"]["anvil"]["env"]["ANVIL_HOME"],
            r"C:\Users\Eve\AppData\Local\anvil"
        );
    }

    #[test]
    fn json_upsert_merges_env_preserving_user_vars() {
        let text =
            r#"{"mcpServers":{"anvil":{"command":"/old/anvil","args":["mcp"],"env":{"X":"1","ANVIL_HOME":"/old"}}}}"#;
        let entry = McpEntry::new("/new/bin/anvil")
            .with_env("ANVIL_HOME", "/new")
            .with_stdio_type();
        let new = json_upsert(p(), Some(text), &entry).unwrap().unwrap();
        let v: Value = serde_json::from_str(&new).unwrap();
        assert_eq!(v["mcpServers"]["anvil"]["command"], "/new/bin/anvil");
        assert_eq!(v["mcpServers"]["anvil"]["env"]["X"], "1");
        assert_eq!(v["mcpServers"]["anvil"]["env"]["ANVIL_HOME"], "/new");
        assert_eq!(json_upsert(p(), Some(&new), &entry).unwrap(), None, "idempotent");
    }

    #[test]
    fn toml_upsert_merges_env_preserving_user_vars() {
        let text = "[mcp_servers.anvil]\ncommand = \"/old/anvil\"\nargs = [\"mcp\"]\nenv = { X = \"1\", ANVIL_HOME = \"/old\" }\n";
        let entry = McpEntry::new("/new/bin/anvil").with_env("ANVIL_HOME", "/new");
        let new = toml_upsert(p(), Some(text), &entry).unwrap().unwrap();
        let doc: DocumentMut = new.parse().unwrap();
        assert_eq!(doc["mcp_servers"]["anvil"]["command"].as_str(), Some("/new/bin/anvil"));
        assert_eq!(doc["mcp_servers"]["anvil"]["env"]["X"].as_str(), Some("1"));
        assert_eq!(doc["mcp_servers"]["anvil"]["env"]["ANVIL_HOME"].as_str(), Some("/new"));
        assert_eq!(toml_upsert(p(), Some(&new), &entry).unwrap(), None, "idempotent");

        // Sub-table syntax `[mcp_servers.anvil.env]` is also merged cleanly.
        let subtable = "[mcp_servers.anvil]\ncommand = \"/new/bin/anvil\"\nargs = [\"mcp\"]\n\n[mcp_servers.anvil.env]\nFOO = \"bar\"\n";
        let merged = toml_upsert(p(), Some(subtable), &entry).unwrap().unwrap();
        let doc: DocumentMut = merged.parse().unwrap();
        assert_eq!(doc["mcp_servers"]["anvil"]["env"]["FOO"].as_str(), Some("bar"));
        assert_eq!(doc["mcp_servers"]["anvil"]["env"]["ANVIL_HOME"].as_str(), Some("/new"));
        assert_eq!(toml_upsert(p(), Some(&merged), &entry).unwrap(), None, "idempotent");
    }

    #[test]
    fn vscode_servers_and_opencode_mcp_layouts_round_trip() {
        let entry = McpEntry::new(EXE).with_env("ANVIL_HOME", r"C:\anvil");

        // VS Code uses `servers` + `type: "stdio"`.
        let vscode_entry = entry.clone().with_stdio_type();
        let orig_vs = r#"{"inputs": [], "servers": {"other": {"type": "stdio", "command": "x"}}}"#;
        let updated_vs = json_upsert_with_layout(p(), Some(orig_vs), &vscode_entry, JsonLayout::Servers)
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&updated_vs).unwrap();
        assert_eq!(v["inputs"], serde_json::json!([]));
        assert_eq!(v["servers"]["other"]["command"], "x");
        assert_eq!(v["servers"]["anvil"]["type"], "stdio");
        assert_eq!(v["servers"]["anvil"]["command"], EXE);
        assert_eq!(v["servers"]["anvil"]["env"]["ANVIL_HOME"], r"C:\anvil");
        assert_eq!(
            json_inspect_with_layout(p(), &updated_vs, JsonLayout::Servers)
                .unwrap()
                .as_deref(),
            Some(EXE)
        );
        assert_eq!(
            json_upsert_with_layout(p(), Some(&updated_vs), &vscode_entry, JsonLayout::Servers).unwrap(),
            None
        );
        let removed_vs = json_remove_with_layout(p(), &updated_vs, JsonLayout::Servers)
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&removed_vs).unwrap();
        assert!(v["servers"].get("anvil").is_none());
        assert_eq!(v["servers"]["other"]["command"], "x");

        // OpenCode uses `mcp.servers` + `type: "local"` + `command: [...]` + `environment`.
        let orig_oc = r#"{"$schema": "https://opencode.ai/config.json", "mcp": {"enabled": true, "servers": {"anvil": {"type": "local", "command": ["/old", "mcp"], "enabled": false, "environment": {"EXTRA": "1"}}}}}"#;
        let updated_oc = json_upsert_with_layout(p(), Some(orig_oc), &entry, JsonLayout::OpenCode)
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&updated_oc).unwrap();
        assert_eq!(v["$schema"], "https://opencode.ai/config.json");
        assert_eq!(v["mcp"]["enabled"], true);
        assert_eq!(v["mcp"]["servers"]["anvil"]["type"], "local");
        assert_eq!(v["mcp"]["servers"]["anvil"]["enabled"], false);
        assert_eq!(v["mcp"]["servers"]["anvil"]["command"], serde_json::json!([EXE, "mcp"]));
        assert_eq!(v["mcp"]["servers"]["anvil"]["environment"]["EXTRA"], "1");
        assert_eq!(v["mcp"]["servers"]["anvil"]["environment"]["ANVIL_HOME"], r"C:\anvil");
        assert_eq!(
            json_inspect_with_layout(p(), &updated_oc, JsonLayout::OpenCode)
                .unwrap()
                .as_deref(),
            Some(EXE)
        );
        assert_eq!(
            json_upsert_with_layout(p(), Some(&updated_oc), &entry, JsonLayout::OpenCode).unwrap(),
            None
        );
        let removed_oc = json_remove_with_layout(p(), &updated_oc, JsonLayout::OpenCode)
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&removed_oc).unwrap();
        assert!(v["mcp"]["servers"].get("anvil").is_none());
        assert_eq!(v["mcp"]["enabled"], true);
        assert_eq!(v["$schema"], "https://opencode.ai/config.json");
    }

    #[test]
    fn opencode_servers_round_trip() {
        let entry = McpEntry::new(EXE).with_env("ANVIL_HOME", r"C:\anvil");

        // Fresh document and print-config emit OpenCode `mcp.servers.anvil`.
        let fresh = json_upsert_with_layout(p(), None, &entry, JsonLayout::OpenCode)
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&fresh).unwrap();
        assert_eq!(v["mcp"]["servers"]["anvil"]["type"], "local");
        assert_eq!(v["mcp"]["servers"]["anvil"]["command"], serde_json::json!([EXE, "mcp"]));
        assert_eq!(v["mcp"]["servers"]["anvil"]["environment"]["ANVIL_HOME"], r"C:\anvil");
        assert!(v["mcp"].get("anvil").is_none());
        assert_eq!(
            json_inspect_with_layout(p(), &fresh, JsonLayout::OpenCode)
                .unwrap()
                .as_deref(),
            Some(EXE)
        );
        assert_eq!(
            json_upsert_with_layout(p(), Some(&fresh), &entry, JsonLayout::OpenCode).unwrap(),
            None
        );

        let snippet: Value = serde_json::from_str(&generic_snippet_with_layout(
            ConfigFormat::Json,
            JsonLayout::OpenCode,
            &entry,
        ))
        .unwrap();
        assert_eq!(snippet["mcp"]["servers"]["anvil"]["type"], "local");
        assert_eq!(
            snippet["mcp"]["servers"]["anvil"]["command"],
            serde_json::json!([EXE, "mcp"])
        );

        // Existing `mcp.servers` keeps sibling servers, top-level keys, and extra fields on `anvil`.
        let orig = r#"{"$schema": "https://opencode.ai/config.json", "mcp": {"timeout": 5000, "servers": {"brave": {"type": "local", "command": ["npx"]}, "anvil": {"type": "local", "command": ["/old", "mcp"], "disabled": true, "environment": {"EXTRA": "1"}}}}}"#;
        let updated = json_upsert_with_layout(p(), Some(orig), &entry, JsonLayout::OpenCode)
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&updated).unwrap();
        assert_eq!(v["mcp"]["timeout"], 5000);
        assert_eq!(v["mcp"]["servers"]["brave"]["command"], serde_json::json!(["npx"]));
        assert_eq!(v["mcp"]["servers"]["anvil"]["disabled"], true);
        assert_eq!(v["mcp"]["servers"]["anvil"]["command"], serde_json::json!([EXE, "mcp"]));
        assert_eq!(v["mcp"]["servers"]["anvil"]["environment"]["EXTRA"], "1");
        assert_eq!(v["mcp"]["servers"]["anvil"]["environment"]["ANVIL_HOME"], r"C:\anvil");

        // Removal removes `mcp.servers.anvil` only.
        let removed = json_remove_with_layout(p(), &updated, JsonLayout::OpenCode)
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&removed).unwrap();
        assert!(v["mcp"]["servers"].get("anvil").is_none());
        assert_eq!(v["mcp"]["servers"]["brave"]["command"], serde_json::json!(["npx"]));

        // Scalar keys under `mcp` (like `enabled: true`) still create `mcp.servers.anvil`.
        let scalar = r#"{"mcp": {"enabled": true}}"#;
        let with_servers = json_upsert_with_layout(p(), Some(scalar), &entry, JsonLayout::OpenCode)
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&with_servers).unwrap();
        assert_eq!(v["mcp"]["enabled"], true);
        assert_eq!(v["mcp"]["servers"]["anvil"]["command"], serde_json::json!([EXE, "mcp"]));
    }

    #[test]
    fn copilot_cli_layout_has_type_local_and_keeps_user_tools() {
        let entry = McpEntry::new(EXE).with_env("ANVIL_HOME", r"C:\anvil");
        let orig = r#"{"mcpServers": {"playwright": {"type": "local", "command": "npx", "tools": ["*"]}}}"#;
        let new = json_upsert_with_layout(p(), Some(orig), &entry, JsonLayout::CopilotCli)
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&new).unwrap();
        assert_eq!(v["mcpServers"]["playwright"]["command"], "npx");
        assert_eq!(
            v["mcpServers"]["anvil"],
            serde_json::json!({"type": "local", "command": EXE, "args": ["mcp"], "env": {"ANVIL_HOME": r"C:\anvil"}, "tools": ["*"]})
        );
        let keys: Vec<_> = v["mcpServers"]["anvil"].as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["type", "command", "args", "env", "tools"]);
        assert_eq!(
            json_upsert_with_layout(p(), Some(&new), &entry, JsonLayout::CopilotCli).unwrap(),
            None,
            "idempotent"
        );
        assert_eq!(
            json_inspect_with_layout(p(), &new, JsonLayout::CopilotCli)
                .unwrap()
                .as_deref(),
            Some(EXE)
        );

        // An entry written by an older anvil (no type/tools) is completed; a user's
        // `tools` restriction is kept.
        let old = r#"{"mcpServers": {"anvil": {"command": "/old/anvil", "args": ["mcp"], "tools": ["cc_build"]}}}"#;
        let new = json_upsert_with_layout(p(), Some(old), &entry, JsonLayout::CopilotCli)
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&new).unwrap();
        assert_eq!(v["mcpServers"]["anvil"]["type"], "local");
        assert_eq!(v["mcpServers"]["anvil"]["command"], EXE);
        assert_eq!(v["mcpServers"]["anvil"]["tools"], serde_json::json!(["cc_build"]));

        let removed = json_remove_with_layout(p(), &new, JsonLayout::CopilotCli)
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&removed).unwrap(),
            serde_json::json!({"mcpServers": {}})
        );
    }

    #[test]
    fn jsonc_parse_errors_suggest_print_config() {
        let entry = McpEntry::new(EXE);
        let jsonc = "{\n  // my servers\n  \"servers\": {},\n}\n";
        for (layout, format) in [
            (JsonLayout::Servers, "--format vscode"),
            (JsonLayout::OpenCode, "--format opencode"),
            (JsonLayout::McpServers, "print-config`"),
        ] {
            let err = json_upsert_with_layout(p(), Some(jsonc), &entry, layout)
                .unwrap_err()
                .to_string();
            assert!(err.contains("JSONC") && err.contains("left untouched"), "{err}");
            assert!(err.contains(format), "{err}");
        }
        let err = toml_upsert(p(), Some("[x\n"), &entry).unwrap_err().to_string();
        assert!(!err.contains("JSONC") && err.contains("left untouched"), "{err}");
    }
}
