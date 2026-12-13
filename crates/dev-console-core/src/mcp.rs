//! Local MCP server definitions, and syncing them into the agent tools that run them.
//!
//! Dev Console keeps one list of MCP servers in its data directory (`mcp-servers.json`, written
//! atomically, mode 0600) and can copy the enabled ones into the config of Claude Code
//! (`~/.claude.json`'s `mcpServers`), OpenCode (`opencode.json`'s `mcp`) and Codex
//! (`~/.codex/config.toml`'s `[mcp_servers.<name>]`). Each tool's other servers, and every other
//! key in its config, are left exactly as they were: JSON maps are merged, and the Codex file is
//! edited by removing only the tables this list owns and appending fresh ones, so comments and
//! formatting elsewhere survive.
//!
//! Disabling a definition and syncing removes its entry from the tools. Deleting a definition
//! only removes it from Dev Console's own list: the tools' existing entries are left alone, so a
//! sync never has to guess which of a tool's servers came from here.
//!
//! A definition never holds a secret value. `env` is for plain values; `secret_env` maps an
//! environment variable to the *name* of a secret in the Dev Console vault. The value is read
//! from the unlocked vault when the server starts. The config invokes Dev Console by name so the
//! stored list and every preview can be shown, logged or backed up safely. Previews always mask
//! both bound and plain values as [`MASK`].
//!
//! Nothing here logs or returns a secret value: [`SyncOutcome`] says which servers were written
//! and where, never what they contain.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{AppError, AppResult};
use crate::models::Kind;
use crate::vault::VaultService;

/// The file in Dev Console's data directory that holds the definitions.
pub const FILE_NAME: &str = "mcp-servers.json";
/// What a preview shows instead of any environment value.
pub const MASK: &str = "••••••";

const STORE_VERSION: u32 = 1;

/// One local MCP server definition.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServer {
    #[serde(default)]
    pub id: String,
    /// The name the agent tools see, and the key of the config entry.
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment values that are not secret.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Environment variable name -> the name of a secret in the Dev Console vault. Never a value.
    #[serde(default)]
    pub secret_env: BTreeMap<String, String>,
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoreFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    servers: Vec<McpServer>,
}

/// The definitions file. A path is carried so tests and the CLI can use their own copy without
/// touching the real data directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpStore {
    path: PathBuf,
}

impl McpStore {
    pub fn at(path: impl Into<PathBuf>) -> McpStore {
        McpStore { path: path.into() }
    }

    /// The real store in Dev Console's data directory.
    pub fn default_path() -> AppResult<McpStore> {
        Ok(McpStore::at(crate::paths::data_dir()?.join(FILE_NAME)))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> AppResult<Vec<McpServer>> {
        load_from(&self.path)
    }

    pub fn save(&self, servers: &[McpServer]) -> AppResult<()> {
        save_to(&self.path, servers)
    }

    /// Adds a definition, or replaces the one with the same id. An empty id gets a new one, and
    /// two definitions may not share a name.
    pub fn upsert(&self, mut server: McpServer) -> AppResult<McpServer> {
        validate(&server)?;
        let mut servers = self.load()?;
        if server.id.trim().is_empty() {
            server.id = uuid::Uuid::new_v4().to_string();
        }
        if servers
            .iter()
            .any(|other| other.id != server.id && other.name == server.name)
        {
            return Err(AppError::Validation(format!(
                "an MCP server named “{}” already exists",
                server.name
            )));
        }
        match servers.iter_mut().find(|other| other.id == server.id) {
            Some(existing) => *existing = server.clone(),
            None => servers.push(server.clone()),
        }
        self.save(&servers)?;
        Ok(server)
    }

    pub fn delete(&self, id: &str) -> AppResult<()> {
        let mut servers = self.load()?;
        let before = servers.len();
        servers.retain(|server| server.id != id);
        if servers.len() == before {
            return Err(AppError::NotFound);
        }
        self.save(&servers)
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> AppResult<()> {
        let mut servers = self.load()?;
        let server = servers
            .iter_mut()
            .find(|server| server.id == id)
            .ok_or(AppError::NotFound)?;
        server.enabled = enabled;
        self.save(&servers)
    }
}

/// Reads the definitions, treating a missing or empty file as an empty list.
pub fn load_from(path: &Path) -> AppResult<Vec<McpServer>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(AppError::Other(format!(
                "cannot read {}: {error}",
                path.display()
            )))
        }
    };
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let value: Value = serde_json::from_str(&text).map_err(|error| {
        AppError::Validation(format!(
            "{} is not a valid MCP server file: {error}",
            path.display()
        ))
    })?;
    // Accept a bare array as well, so a hand-written file still loads.
    let servers = match value {
        Value::Array(_) => serde_json::from_value(value),
        other => serde_json::from_value::<StoreFile>(other).map(|file| file.servers),
    };
    servers.map_err(|error| {
        AppError::Validation(format!(
            "{} does not describe MCP servers: {error}",
            path.display()
        ))
    })
}

/// Writes the definitions atomically and privately.
pub fn save_to(path: &Path, servers: &[McpServer]) -> AppResult<()> {
    for server in servers {
        validate(server)?;
    }
    let file = StoreFile {
        version: STORE_VERSION,
        servers: servers.to_vec(),
    };
    let mut text = serde_json::to_string_pretty(&file)?;
    text.push('\n');
    crate::paths::write_private_atomic(path, text.as_bytes())
}

/// Checks what an agent tool will be asked to run.
pub fn validate(server: &McpServer) -> AppResult<()> {
    if server.name.trim().is_empty() {
        return Err(AppError::Validation("an MCP server needs a name".into()));
    }
    if !server
        .name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(AppError::Validation(
            "the MCP server name may use letters, numbers, -, _ and . only".into(),
        ));
    }
    if server.command.trim().is_empty() {
        return Err(AppError::Validation(
            "an MCP server needs a command to run".into(),
        ));
    }
    for variable in server.env.keys().chain(server.secret_env.keys()) {
        if !valid_variable(variable) {
            return Err(AppError::Validation(format!(
                "“{variable}” is not an environment variable name"
            )));
        }
    }
    for (variable, secret) in &server.secret_env {
        if secret.trim().is_empty() {
            return Err(AppError::Validation(format!(
                "{variable} is bound to no vault secret"
            )));
        }
    }
    Ok(())
}

fn valid_variable(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `KEY=value, OTHER=value` or one pair per line. Used by the editor fields and the CLI.
pub fn parse_pairs(text: &str) -> AppResult<BTreeMap<String, String>> {
    let mut pairs = BTreeMap::new();
    for piece in text.split(['\n', ',']) {
        let piece = piece.trim();
        if piece.is_empty() {
            continue;
        }
        let (key, value) = piece
            .split_once('=')
            .ok_or_else(|| AppError::Validation(format!("“{piece}” is not KEY=value")))?;
        let key = key.trim();
        if key.is_empty() {
            return Err(AppError::Validation(
                "an environment entry has no name before =".into(),
            ));
        }
        if pairs
            .insert(key.to_string(), value.trim().to_string())
            .is_some()
        {
            return Err(AppError::Validation(format!("{key} is listed twice")));
        }
    }
    Ok(pairs)
}

/// The text form [`parse_pairs`] reads.
pub fn format_pairs(pairs: &BTreeMap<String, String>) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The agent tools a sync can target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Claude,
    OpenCode,
    Codex,
}

impl Target {
    pub const ALL: [Target; 3] = [Target::Claude, Target::OpenCode, Target::Codex];

    /// The name `dev-console mcp sync --target` takes.
    pub fn id(self) -> &'static str {
        match self {
            Target::Claude => "claude",
            Target::OpenCode => "opencode",
            Target::Codex => "codex",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Target::Claude => "Claude Code",
            Target::OpenCode => "OpenCode",
            Target::Codex => "Codex",
        }
    }

    pub fn from_id(id: &str) -> Option<Target> {
        Target::ALL.into_iter().find(|target| target.id() == id)
    }

    /// The config this tool reads.
    pub fn path(self) -> AppResult<PathBuf> {
        match self {
            Target::Claude => {
                if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR") {
                    if !dir.is_empty() {
                        return Ok(PathBuf::from(dir).join(".claude.json"));
                    }
                }
                Ok(home()?.join(".claude.json"))
            }
            Target::OpenCode => {
                let base = std::env::var_os("XDG_CONFIG_HOME")
                    .map(PathBuf::from)
                    .filter(|path| !path.as_os_str().is_empty())
                    .unwrap_or_else(|| home().unwrap_or_default().join(".config"));
                Ok(base.join("opencode").join("opencode.json"))
            }
            Target::Codex => {
                let base = std::env::var_os("CODEX_HOME")
                    .map(PathBuf::from)
                    .filter(|path| !path.as_os_str().is_empty())
                    .unwrap_or_else(|| home().unwrap_or_default().join(".codex"));
                Ok(base.join("config.toml"))
            }
        }
    }
}

fn home() -> AppResult<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| AppError::Other("HOME is not set".to_string()))
}

/// One tool's masked preview: what would be written, and which of its own servers stay as they are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetPreview {
    pub target: Target,
    pub path: PathBuf,
    /// The servers this sync writes, with every environment value masked.
    pub block: String,
    /// Servers already in the tool's config that are not part of this list.
    pub kept: Vec<String>,
}

/// A masked preview for one target's real config.
pub fn preview(target: Target, servers: &[McpServer]) -> AppResult<TargetPreview> {
    preview_at(target, &target.path()?, servers)
}

/// A masked preview for config at `path`. Never reads the vault and never returns a secret.
pub fn preview_at(target: Target, path: &Path, servers: &[McpServer]) -> AppResult<TargetPreview> {
    let existing = read_optional(path)?;
    let managed: BTreeSet<&str> = servers.iter().map(|server| server.name.as_str()).collect();
    let mut notes = Vec::new();
    let mut rendered = Vec::new();
    for server in servers {
        validate(server)?;
        if !server.enabled {
            notes.push(format!("Remove {} if present.", server.name));
            continue;
        }
        if !server.secret_env.is_empty() {
            let variables = server
                .env
                .keys()
                .chain(server.secret_env.keys())
                .map(|name| format!("{name}={MASK}"))
                .collect::<Vec<_>>()
                .join(", ");
            notes.push(format!("{} runtime environment: {variables}", server.name));
        }
        let masked = server
            .env
            .keys()
            .map(|key| (key.clone(), MASK.to_string()))
            .collect();
        rendered.push(config_entry(server, masked)?);
    }
    let (mut block, kept) = match target {
        Target::Claude | Target::OpenCode => {
            let wrapper = wrapper_key(target);
            merged_json(existing.as_deref(), wrapper, target, &rendered, servers)?;
            let entries: Map<String, Value> = rendered
                .iter()
                .map(|item| (item.name.clone(), json_entry(target, item)))
                .collect();
            let block = if entries.is_empty() {
                String::new()
            } else {
                serde_json::to_string_pretty(&Value::Object(entries))?
            };
            let kept = existing
                .as_deref()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .and_then(|value| value.get(wrapper).cloned())
                .and_then(|value| value.as_object().cloned())
                .map(|map| kept_names(map.keys(), &managed))
                .unwrap_or_default();
            (block, kept)
        }
        Target::Codex => {
            let block = render_toml(&rendered);
            parse_config(existing.as_deref().unwrap_or_default())?;
            let kept = existing
                .as_deref()
                .map(|text| kept_toml_names(text, &managed))
                .unwrap_or_default();
            (block, kept)
        }
    };
    if !notes.is_empty() {
        if !block.is_empty() {
            block.push_str("\n\n");
        }
        block.push_str(&notes.join("\n"));
    }
    Ok(TargetPreview {
        target,
        path: path.to_path_buf(),
        block,
        kept,
    })
}

/// What one sync did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOutcome {
    pub target: Target,
    pub path: PathBuf,
    /// The enabled servers that are now in the target's config.
    pub synced: Vec<String>,
    /// The tool's other servers, left untouched.
    pub kept: Vec<String>,
    /// The `.bak` copy made before the write, when there was a file and something changed.
    pub backup: Option<PathBuf>,
    /// False when the file already held exactly this content.
    pub changed: bool,
}

fn config_entry(server: &McpServer, env: BTreeMap<String, String>) -> AppResult<Rendered> {
    Ok(if server.secret_env.is_empty() {
        Rendered {
            name: server.name.clone(),
            command: server.command.clone(),
            args: server.args.clone(),
            env,
        }
    } else {
        let launcher = std::env::var_os("APPIMAGE")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute() && path.is_file())
            .or_else(|| std::env::current_exe().ok())
            .ok_or_else(|| AppError::Other("Cannot locate Dev Console".into()))?;
        Rendered {
            name: server.name.clone(),
            command: launcher.to_string_lossy().into_owned(),
            args: vec!["mcp".into(), "run".into(), server.name.clone()],
            env: BTreeMap::new(),
        }
    })
}

/// Writes the enabled definitions into `target`'s real config, reading bound secrets through
/// `lookup`. A missing or locked vault fails before anything is written.
pub fn sync(
    target: Target,
    servers: &[McpServer],
    lookup: &dyn Fn(&str) -> AppResult<Option<String>>,
) -> AppResult<SyncOutcome> {
    sync_at(target, &target.path()?, servers, lookup)
}

/// [`sync`] against an explicit config path, for tests and the CLI's own dry runs.
pub fn sync_at(
    target: Target,
    path: &Path,
    servers: &[McpServer],
    lookup: &dyn Fn(&str) -> AppResult<Option<String>>,
) -> AppResult<SyncOutcome> {
    let mut resolved = Vec::new();
    for server in servers.iter().filter(|server| server.enabled) {
        validate(server)?;
        // Validate before touching the target. A bound server is always launched through
        // Dev Console so rotation works without leaving a token in the config or its backup.
        let env = resolved_env(server, lookup)?;
        resolved.push(config_entry(server, env)?);
    }
    let managed: BTreeSet<&str> = servers.iter().map(|server| server.name.as_str()).collect();
    let existing = read_optional(path)?;
    // With nothing to write or remove, a sync must not reformat a config the user owns.
    if resolved.is_empty() && managed.is_empty() {
        let kept = match target {
            Target::Claude | Target::OpenCode => existing
                .as_deref()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .and_then(|value| value.get(wrapper_key(target)).cloned())
                .and_then(|value| value.as_object().cloned())
                .map(|map| kept_names(map.keys(), &managed))
                .unwrap_or_default(),
            Target::Codex => existing
                .as_deref()
                .map(|text| kept_toml_names(text, &managed))
                .unwrap_or_default(),
        };
        return Ok(SyncOutcome {
            target,
            path: path.to_path_buf(),
            synced: Vec::new(),
            kept,
            backup: None,
            changed: false,
        });
    }
    let (text, kept) = match target {
        Target::Claude | Target::OpenCode => {
            let wrapper = wrapper_key(target);
            let text = merged_json(existing.as_deref(), wrapper, target, &resolved, servers)?;
            let kept = existing
                .as_deref()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .and_then(|value| value.get(wrapper).cloned())
                .and_then(|value| value.as_object().cloned())
                .map(|map| kept_names(map.keys(), &managed))
                .unwrap_or_default();
            (text, kept)
        }
        Target::Codex => {
            let text = merged_toml(existing.as_deref(), &resolved, &managed)?;
            let kept = existing
                .as_deref()
                .map(|text| kept_toml_names(text, &managed))
                .unwrap_or_default();
            (text, kept)
        }
    };
    let changed = match existing.as_deref() {
        None => !text.trim().is_empty(),
        Some(previous) if previous == text => false,
        Some(previous) if matches!(target, Target::Claude | Target::OpenCode) => {
            // Reformatting-only differences are not a change: leave the user's file as it is.
            match (
                serde_json::from_str::<Value>(previous),
                serde_json::from_str::<Value>(&text),
            ) {
                (Ok(before), Ok(after)) => before != after,
                _ => true,
            }
        }
        Some(_) => true,
    };
    let mut backup = None;
    if changed {
        if let Some(previous) = existing.as_deref() {
            let path = backup_path(path);
            crate::paths::write_private_atomic(&path, previous.as_bytes())?;
            backup = Some(path);
        }
        crate::paths::write_private_atomic(path, text.as_bytes())?;
    }
    Ok(SyncOutcome {
        target,
        path: path.to_path_buf(),
        synced: resolved.iter().map(|item| item.name.clone()).collect(),
        kept,
        backup,
        changed,
    })
}

/// The vault secret a binding names, or `None` when the vault has no such secret. A locked vault
/// is the vault's own error, which callers turn into a sentence.
pub fn vault_secret(vault: &VaultService, name: &str) -> AppResult<Option<String>> {
    vault.read(|file| {
        let mut matches = file.records.iter().filter(|record| {
            record.kind == Kind::Secret && record.name.trim().eq_ignore_ascii_case(name.trim())
        });
        let first = matches.next();
        if matches.next().is_some() {
            return Err(AppError::Validation(format!(
                "More than one vault secret is named “{name}”."
            )));
        }
        Ok(first.map(|record| record.value.clone()))
    })
}

pub fn resolved_env(
    server: &McpServer,
    lookup: &dyn Fn(&str) -> AppResult<Option<String>>,
) -> AppResult<BTreeMap<String, String>> {
    let mut env = server.env.clone();
    for (variable, secret) in &server.secret_env {
        let value = lookup(secret).map_err(|error| match error {
            AppError::Locked => AppError::Validation(
                "the vault is locked; unlock it to sync the bound secrets".into(),
            ),
            other => other,
        })?;
        let Some(value) = value else {
            return Err(AppError::Validation(format!(
                "the vault has no secret named “{secret}” (bound to {variable} on {})",
                server.name
            )));
        };
        if value.is_empty() {
            return Err(AppError::Validation(format!(
                "the vault secret “{secret}” is empty (bound to {variable} on {})",
                server.name
            )));
        }
        env.insert(variable.clone(), value);
    }
    Ok(env)
}

fn read_optional(path: &Path) -> AppResult<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(AppError::Other(format!(
            "cannot read {}: {error}",
            path.display()
        ))),
    }
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".bak");
    PathBuf::from(name)
}

fn wrapper_key(target: Target) -> &'static str {
    match target {
        Target::Claude => "mcpServers",
        Target::OpenCode => "mcp",
        Target::Codex => "mcp_servers",
    }
}

/// One server as the sync will write it, environment values either real or masked.
struct Rendered {
    name: String,
    command: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
}

fn json_entry(target: Target, item: &Rendered) -> Value {
    let mut entry = Map::new();
    match target {
        Target::Claude => {
            entry.insert("command".into(), Value::String(item.command.clone()));
            entry.insert(
                "args".into(),
                Value::Array(item.args.iter().cloned().map(Value::String).collect()),
            );
            if !item.env.is_empty() {
                entry.insert("env".into(), json_env(item));
            }
        }
        Target::OpenCode => {
            // OpenCode's local server: type, one command array, environment and enabled.
            entry.insert("type".into(), Value::String("local".into()));
            let mut command = vec![item.command.clone()];
            command.extend(item.args.iter().cloned());
            entry.insert(
                "command".into(),
                Value::Array(command.into_iter().map(Value::String).collect()),
            );
            if !item.env.is_empty() {
                entry.insert("environment".into(), json_env(item));
            }
            entry.insert("enabled".into(), Value::Bool(true));
        }
        Target::Codex => {}
    }
    Value::Object(entry)
}

fn json_env(item: &Rendered) -> Value {
    Value::Object(
        item.env
            .iter()
            .map(|(key, value)| (key.clone(), Value::String(value.clone())))
            .collect(),
    )
}

fn kept_names<'a>(
    names: impl Iterator<Item = &'a String>,
    managed: &BTreeSet<&str>,
) -> Vec<String> {
    let mut kept: Vec<String> = names
        .filter(|name| !managed.contains(name.as_str()))
        .cloned()
        .collect();
    kept.sort();
    kept
}

/// Merges the managed entries into the tool's JSON object, leaving every other key and every
/// other server alone. A same-named entry keeps keys this sync does not write.
fn merged_json(
    existing: Option<&str>,
    wrapper: &str,
    target: Target,
    resolved: &[Rendered],
    servers: &[McpServer],
) -> AppResult<String> {
    let mut root = match existing.map(str::trim).filter(|text| !text.is_empty()) {
        None => Value::Object(Map::new()),
        Some(text) => serde_json::from_str(text).map_err(|error| {
            AppError::Validation(format!(
                "the {} config is not valid JSON ({error}); nothing was written",
                target.label()
            ))
        })?,
    };
    let object = root.as_object_mut().ok_or_else(|| {
        AppError::Validation(format!(
            "the {} config is not a JSON object; nothing was written",
            target.label()
        ))
    })?;
    if !object.contains_key(wrapper) || object.get(wrapper).is_some_and(Value::is_null) {
        object.insert(wrapper.to_string(), Value::Object(Map::new()));
    }
    let map = object
        .get_mut(wrapper)
        .and_then(Value::as_object_mut)
        .ok_or_else(|| {
            AppError::Validation(format!(
                "“{wrapper}” in the {} config is not an object; nothing was written",
                target.label()
            ))
        })?;
    // A definition that is disabled or gone stops being written; its entry is removed.
    for server in servers.iter().filter(|server| !server.enabled) {
        map.remove(&server.name);
    }
    for item in resolved {
        let fresh = json_entry(target, item);
        match map.get_mut(&item.name).and_then(Value::as_object_mut) {
            Some(existing) => {
                // A removed binding must not survive in a previous config.
                existing.remove(if target == Target::Claude {
                    "env"
                } else {
                    "environment"
                });
                if let Some(keys) = fresh.as_object() {
                    for (key, value) in keys {
                        existing.insert(key.clone(), value.clone());
                    }
                }
            }
            None => {
                map.insert(item.name.clone(), fresh);
            }
        }
    }
    let mut text = serde_json::to_string_pretty(&root)?;
    text.push('\n');
    Ok(text)
}

fn render_toml(items: &[Rendered]) -> String {
    let mut out = String::new();
    for item in items {
        out.push_str(&format!("[mcp_servers.{}]\n", toml_key(&item.name)));
        out.push_str(&format!("command = {}\n", toml_string(&item.command)));
        if !item.args.is_empty() {
            out.push_str(&format!(
                "args = [{}]\n",
                item.args
                    .iter()
                    .map(|arg| toml_string(arg))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !item.env.is_empty() {
            out.push_str(&format!(
                "env = {{ {} }}\n",
                item.env
                    .iter()
                    .map(|(key, value)| format!("{} = {}", toml_key(key), toml_string(value)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        out.push('\n');
    }
    out.trim_end().to_string()
}

fn parse_config(text: &str) -> AppResult<toml_edit::DocumentMut> {
    // TOML parse diagnostics include the original source line, possibly a credential.
    let doc = text.parse::<toml_edit::DocumentMut>().map_err(|_| {
        AppError::Validation("Invalid Codex TOML. Fix the config before syncing.".into())
    })?;
    if doc
        .get("mcp_servers")
        .is_some_and(|item| !item.is_table_like())
    {
        return Err(AppError::Validation(
            "Codex mcp_servers must be a table.".into(),
        ));
    }
    Ok(doc)
}

fn merged_toml(
    existing: Option<&str>,
    resolved: &[Rendered],
    managed: &BTreeSet<&str>,
) -> AppResult<String> {
    let mut doc = parse_config(existing.unwrap_or_default())?;
    if doc.get("mcp_servers").is_none() {
        if resolved.is_empty() {
            return Ok(existing.unwrap_or_default().to_owned());
        }
        let mut table = toml_edit::Table::new();
        table.set_implicit(true);
        doc["mcp_servers"] = toml_edit::Item::Table(table);
    }
    let table = doc["mcp_servers"]
        .as_table_like_mut()
        .expect("checked above");
    for name in managed {
        if !resolved.iter().any(|item| item.name == *name) {
            table.remove(name);
        }
    }
    if !resolved.is_empty() {
        let fresh = parse_config(&render_toml(resolved))?;
        for item in resolved {
            table.insert(&item.name, fresh["mcp_servers"][&item.name].clone());
        }
    }
    let text = doc.to_string();
    parse_config(&text)?;
    Ok(text)
}

fn kept_toml_names(text: &str, managed: &BTreeSet<&str>) -> Vec<String> {
    let Ok(doc) = parse_config(text) else {
        return Vec::new();
    };
    let Some(table) = doc.get("mcp_servers").and_then(|item| item.as_table_like()) else {
        return Vec::new();
    };
    let mut names: Vec<_> = table
        .iter()
        .filter(|(name, _)| !managed.contains(name))
        .map(|(name, _)| name.to_owned())
        .collect();
    names.sort();
    names
}

fn toml_key(key: &str) -> String {
    let bare = !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    if bare {
        key.to_string()
    } else {
        toml_string(key)
    }
}

fn toml_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn server(name: &str) -> McpServer {
        McpServer {
            id: format!("id-{name}"),
            name: name.into(),
            command: "npx".into(),
            args: vec!["-y".into(), format!("@example/{name}")],
            env: BTreeMap::from([("LOG_LEVEL".into(), "info".into())]),
            secret_env: BTreeMap::new(),
            enabled: true,
        }
    }

    #[test]
    fn the_store_round_trips_and_keeps_its_file_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = McpStore::at(dir.path().join("mcp-servers.json"));
        assert!(store.load().unwrap().is_empty());

        let saved = store.upsert(server("files")).unwrap();
        assert!(!saved.id.is_empty());
        assert_eq!(store.load().unwrap(), vec![saved.clone()]);

        // Editing keeps the id; a second definition may not reuse the name.
        let mut edited = saved.clone();
        edited.args.push("--read-only".into());
        store.upsert(edited.clone()).unwrap();
        assert_eq!(store.load().unwrap(), vec![edited.clone()]);
        let mut clash = saved.clone();
        clash.id = String::new();
        assert!(store.upsert(clash).is_err());
        assert_eq!(store.load().unwrap().len(), 1);

        store.set_enabled(&saved.id, false).unwrap();
        assert!(!store.load().unwrap()[0].enabled);
        store.delete(&saved.id).unwrap();
        assert!(store.load().unwrap().is_empty());
        assert!(store.delete("missing").is_err());

        let mode = std::fs::metadata(store.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn definitions_are_validated_before_anything_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let store = McpStore::at(dir.path().join("mcp-servers.json"));
        for broken in [
            McpServer {
                name: String::new(),
                command: "npx".into(),
                ..Default::default()
            },
            McpServer {
                name: "has space".into(),
                command: "npx".into(),
                ..Default::default()
            },
            McpServer {
                name: "ok".into(),
                command: String::new(),
                ..Default::default()
            },
            McpServer {
                name: "ok".into(),
                command: "npx".into(),
                env: BTreeMap::from([("bad name".into(), "x".into())]),
                ..Default::default()
            },
            McpServer {
                name: "ok".into(),
                command: "npx".into(),
                secret_env: BTreeMap::from([("TOKEN".into(), "  ".into())]),
                ..Default::default()
            },
        ] {
            assert!(store.upsert(broken).is_err());
        }
        assert!(!store.path().exists(), "nothing was written");
    }

    #[test]
    fn env_pairs_parse_from_lines_or_commas() {
        let pairs = parse_pairs("A=1, B = two\nC=3").unwrap();
        assert_eq!(
            pairs,
            BTreeMap::from([
                ("A".into(), "1".into()),
                ("B".into(), "two".into()),
                ("C".into(), "3".into())
            ])
        );
        assert_eq!(format_pairs(&pairs), "A=1, B=two, C=3");
        assert!(parse_pairs("NOEQUALS").is_err());
        assert!(parse_pairs("=value").is_err());
        assert!(parse_pairs("A=1, A=2").is_err());
        assert!(parse_pairs("   ").unwrap().is_empty());
    }

    #[test]
    fn a_null_mcp_map_is_treated_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        std::fs::write(
            &path,
            json!({"mcpServers": null, "theme": "dark"}).to_string(),
        )
        .unwrap();
        sync_at(Target::Claude, &path, &[server("files")], &|_| Ok(None)).unwrap();
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["mcpServers"]["files"]["command"], json!("npx"));
        assert_eq!(value["theme"], json!("dark"));
    }

    #[test]
    fn a_config_this_sync_cannot_merge_is_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        for (path, body) in [
            (dir.path().join(".claude.json"), "[]".to_string()),
            (
                dir.path().join("opencode.json"),
                json!({"mcp": "nope"}).to_string(),
            ),
        ] {
            std::fs::write(&path, &body).unwrap();
            let target = if path.ends_with(".claude.json") {
                Target::Claude
            } else {
                Target::OpenCode
            };
            assert!(sync_at(target, &path, &[server("files")], &|_| Ok(None)).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        }
    }

    #[test]
    fn a_sync_with_no_definitions_does_not_reformat_a_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        let original = "{\n  \"z\": 1,\n  \"mcpServers\": {\"theirs\": {\"command\": \"uvx\"}}\n}";
        std::fs::write(&path, original).unwrap();
        let outcome = sync_at(Target::Claude, &path, &[], &|_| Ok(None)).unwrap();
        assert!(!outcome.changed);
        assert_eq!(outcome.kept, ["theirs"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(!backup_path(&path).exists());
    }

    #[test]
    fn claude_json_merges_without_clobbering_other_keys_or_servers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        std::fs::write(
            &path,
            json!({
                "projects": {"/src/api": {"allowedTools": []}},
                "mcpServers": {
                    "theirs": {"command": "uvx", "args": ["their-server"]},
                    "files": {"command": "old", "args": [], "extra": true}
                }
            })
            .to_string(),
        )
        .unwrap();
        let lookup = |_: &str| Ok(None);
        let outcome = sync_at(Target::Claude, &path, &[server("files")], &lookup).unwrap();
        assert_eq!(outcome.synced, ["files"]);
        assert_eq!(outcome.kept, ["theirs"]);
        assert!(outcome.changed);
        assert_eq!(
            outcome.backup.as_deref(),
            Some(backup_path(&path).as_path())
        );

        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        // Unrelated configuration survives.
        assert_eq!(value["projects"]["/src/api"]["allowedTools"], json!([]));
        assert_eq!(value["mcpServers"]["theirs"]["command"], json!("uvx"));
        // The managed entry is replaced, but a key this sync does not write is kept.
        assert_eq!(value["mcpServers"]["files"]["command"], json!("npx"));
        assert_eq!(value["mcpServers"]["files"]["extra"], json!(true));
        assert_eq!(
            value["mcpServers"]["files"]["args"][1],
            json!("@example/files")
        );
        assert_eq!(
            value["mcpServers"]["files"]["env"]["LOG_LEVEL"],
            json!("info")
        );
    }

    #[test]
    fn opencode_json_uses_its_local_server_shape() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.json");
        let outcome = sync_at(Target::OpenCode, &path, &[server("files")], &|_| Ok(None)).unwrap();
        assert!(outcome.changed);
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let entry = &value["mcp"]["files"];
        assert_eq!(entry["type"], json!("local"));
        assert_eq!(entry["command"], json!(["npx", "-y", "@example/files"]));
        assert_eq!(entry["environment"]["LOG_LEVEL"], json!("info"));
        assert_eq!(entry["enabled"], json!(true));
        // A second sync is a no-op.
        let again = sync_at(Target::OpenCode, &path, &[server("files")], &|_| Ok(None)).unwrap();
        assert!(!again.changed);
        assert!(again.backup.is_none());
    }

    #[test]
    fn codex_toml_replaces_only_its_own_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# my codex config\nmodel = \"gpt-6-sol\"\n\n[profiles.fast]\nmodel = \"gpt-6-luna\"\n\n[mcp_servers.files]\ncommand = \"old\"\nargs = []\n\n[mcp_servers.files.env]\nSTALE = \"yes\"\n\n[mcp_servers.theirs]\ncommand = \"uvx\"\n",
        )
        .unwrap();
        let python = McpServer {
            name: "python".into(),
            command: "uvx".into(),
            args: vec!["mcp-server-time".into()],
            env: BTreeMap::new(),
            secret_env: BTreeMap::new(),
            enabled: true,
            ..Default::default()
        };
        let outcome = sync_at(Target::Codex, &path, &[server("files"), python], &|_| {
            Ok(None)
        })
        .unwrap();
        assert_eq!(outcome.synced, ["files", "python"]);
        assert_eq!(outcome.kept, ["theirs"]);
        let text = std::fs::read_to_string(&path).unwrap();
        // Comments, unrelated tables and the other server survive.
        assert!(text.contains("# my codex config"));
        assert!(text.contains("model = \"gpt-6-sol\""));
        assert!(text.contains("[profiles.fast]"));
        assert!(text.contains("[mcp_servers.theirs]"));
        assert!(text.contains("command = \"uvx\""));
        // Our table is fresh: the old command and its stale sub-table are gone.
        assert!(text.contains("[mcp_servers.files]"));
        assert!(text.contains("command = \"npx\""));
        assert!(!text.contains("STALE"));
        assert!(!text.contains("command = \"old\""));
        assert!(text.contains("[mcp_servers.python]"));
        assert_eq!(text.matches("[mcp_servers.files]").count(), 1);
        // A broken TOML file is not replaced or truncated.
        std::fs::write(&path, "not = [valid").unwrap();
        assert!(sync_at(Target::Codex, &path, &[server("files")], &|_| Ok(None)).is_err());
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "not = [valid");
    }

    #[test]
    fn a_disabled_definition_is_removed_from_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        std::fs::write(
            &path,
            json!({"mcpServers": {
                "files": {"command": "npx"},
                "theirs": {"command": "uvx"}
            }})
            .to_string(),
        )
        .unwrap();
        let mut disabled = server("files");
        disabled.enabled = false;
        let outcome = sync_at(Target::Claude, &path, &[disabled], &|_| Ok(None)).unwrap();
        assert!(outcome.synced.is_empty());
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(value["mcpServers"].get("files").is_none());
        assert_eq!(value["mcpServers"]["theirs"]["command"], json!("uvx"));
    }

    #[test]
    fn secret_bindings_use_the_runtime_launcher_and_are_masked_in_previews() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        let mut bound = server("files");
        bound.secret_env = BTreeMap::from([("API_KEY".into(), "proxy-token".into())]);
        let outcome = sync_at(Target::Claude, &path, &[bound.clone()], &|name| {
            assert_eq!(name, "proxy-token");
            Ok(Some("synthetic-secret-value".into()))
        })
        .unwrap();
        assert_eq!(outcome.synced, ["files"]);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("synthetic-secret-value"));
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap()["mcpServers"]["files"]["args"],
            json!(["mcp", "run", "files"])
        );
        for tool in [Target::OpenCode, Target::Codex] {
            let file = dir.path().join(tool.id());
            sync_at(tool, &file, std::slice::from_ref(&bound), &|_| {
                Ok(Some("synthetic-secret-value".into()))
            })
            .unwrap();
            let synced = std::fs::read_to_string(file).unwrap();
            assert!(!synced.contains("synthetic-secret-value"));
            assert!(synced.contains("run"));
        }

        let preview = preview_at(Target::Claude, &path, &[bound.clone()]).unwrap();
        assert!(preview.block.contains(MASK));
        assert!(!preview.block.contains("synthetic-secret-value"));
        // Plain values are masked too.
        assert!(!preview.block.contains("info"));
        assert!(preview.block.contains("LOG_LEVEL"));
        assert!(preview.block.contains("API_KEY"));
        // The stored definition never holds the value.
        let dir = tempfile::tempdir().unwrap();
        let store = McpStore::at(dir.path().join("mcp-servers.json"));
        store.upsert(bound.clone()).unwrap();
        let stored = std::fs::read_to_string(store.path()).unwrap();
        assert!(stored.contains("proxy-token"));
        assert!(!stored.contains("synthetic-secret-value"));
    }

    #[test]
    fn a_locked_vault_or_a_missing_secret_fails_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        let mut bound = server("files");
        bound.secret_env = BTreeMap::from([("API_KEY".into(), "proxy-token".into())]);

        let locked = sync_at(Target::Claude, &path, &[bound.clone()], &|_| {
            Err(AppError::Locked)
        })
        .unwrap_err();
        assert!(locked.to_string().contains("locked"), "{locked}");
        assert!(!path.exists(), "a locked vault wrote nothing");

        let missing = sync_at(Target::Claude, &path, &[bound.clone()], &|_| Ok(None)).unwrap_err();
        assert!(missing.to_string().contains("proxy-token"), "{missing}");
        assert!(!path.exists());

        let empty = sync_at(Target::Claude, &path, &[bound], &|_| {
            Ok(Some(String::new()))
        })
        .unwrap_err();
        assert!(empty.to_string().contains("empty"), "{empty}");
        assert!(!path.exists());
    }

    #[test]
    fn the_codex_preview_is_masked_and_names_the_servers_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[mcp_servers.theirs]\ncommand = \"uvx\"\n\n[mcp_servers.files]\ncommand = \"old\"\n",
        )
        .unwrap();
        let mut bound = server("files");
        bound.secret_env = BTreeMap::from([("TOKEN".into(), "vault-token".into())]);
        let preview = preview_at(Target::Codex, &path, &[bound]).unwrap();
        assert_eq!(preview.kept, ["theirs"]);
        assert!(preview.block.contains("[mcp_servers.files]"));
        assert!(preview.block.contains(MASK));
        assert!(preview.block.contains("TOKEN"));
        assert!(!preview.block.contains("vault-token"));
        assert_eq!(preview.path, path);
    }

    #[test]
    fn a_targets_id_round_trips() {
        for target in Target::ALL {
            assert_eq!(Target::from_id(target.id()), Some(target));
            assert!(!target.label().is_empty());
        }
        assert_eq!(Target::from_id("other"), None);
    }
}
