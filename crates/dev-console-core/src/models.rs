use serde::{Deserialize, Serialize};

use crate::context::FinderContext;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum Kind {
    #[default]
    Command,
    Secret,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Command => "command",
            Kind::Secret => "secret",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum FieldDisplay {
    #[default]
    Text,
    Multiline,
    Url,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtraField {
    pub id: String,
    pub label: String,
    pub value: String,
    #[serde(default)]
    pub display: FieldDisplay,
}

/// Search/browse metadata. Deliberately has no value, notes, or custom-field contents.
///
/// `working_directory` is the one stored-command field that travels with metadata, because
/// ranking the project you were just working in cannot be done without it. It is a path the user
/// typed, not secret material, and secrets always carry an empty string here so the field can
/// never be a side channel for anything vault-held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryMeta {
    pub id: String,
    pub kind: Kind,
    pub revision: i64,
    pub name: String,
    #[serde(rename = "type")]
    pub entry_type: String,
    pub tags: Vec<String>,
    pub description: String,
    pub pinned: bool,
    pub updated_at: String,
    #[serde(default)]
    pub usage_count: i64,
    #[serde(default)]
    pub last_used_at: Option<String>,
    #[serde(default)]
    pub working_directory: String,
    #[serde(default)]
    pub project: Option<FinderContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult {
    pub id: String,
    pub kind: Kind,
    pub name: String,
    #[serde(rename = "type")]
    pub entry_type: String,
    /// The finder renders tags on every row, so a result without them breaks the list.
    pub tags: Vec<String>,
    pub description: String,
    pub completion: Option<String>,
    pub pinned: bool,
    pub usage_count: i64,
    pub last_used_at: Option<String>,
    /// True when the entry belongs to the project the finder was opened from, so the palette can
    /// say which rows it moved up. `false` whenever there is no context at all.
    pub in_context: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResponse {
    pub request_id: u64,
    pub vault_generation: u64,
    pub results: Vec<SearchResult>,
}

/// Full record as returned to the library. `value` is only ever populated by an explicit
/// reveal of a secret while the vault is unlocked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryDetails {
    pub meta: EntryMeta,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub working_directory: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub fields: Vec<ExtraField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub execution_approved: bool,
}

/// A complete record as stored by the backend (commands in SQLite, secrets in the vault).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryRecord {
    pub id: String,
    pub revision: i64,
    pub kind: Kind,
    pub name: String,
    pub entry_type: String,
    pub tags: Vec<String>,
    pub description: String,
    pub notes: String,
    pub fields: Vec<ExtraField>,
    pub pinned: bool,
    pub command: String,
    pub working_directory: String,
    #[serde(default)]
    pub value: String,
    pub created_at: String,
    pub updated_at: String,
}

impl EntryRecord {
    pub fn meta(&self, usage_count: i64, last_used_at: Option<String>) -> EntryMeta {
        EntryMeta {
            id: self.id.clone(),
            kind: self.kind,
            revision: self.revision,
            name: self.name.clone(),
            entry_type: self.entry_type.clone(),
            tags: self.tags.clone(),
            description: self.description.clone(),
            pinned: self.pinned,
            updated_at: self.updated_at.clone(),
            usage_count,
            last_used_at,
            project: if self.kind == Kind::Command {
                crate::project_history::project_for_directory(&self.working_directory)
            } else {
                None
            },
            // Secrets never carry one, so the field cannot leak anything the vault holds.
            working_directory: if self.kind == Kind::Command {
                self.working_directory.clone()
            } else {
                String::new()
            },
        }
    }

    pub fn executable_hash(&self) -> (String, String) {
        (self.command.clone(), self.working_directory.clone())
    }
}

/// Draft submitted by the editor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryDraft {
    pub kind: Kind,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub expected_revision: i64,
    pub name: String,
    #[serde(rename = "type")]
    pub entry_type: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub fields: Vec<ExtraField>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub working_directory: String,
    #[serde(default)]
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedEntry {
    pub id: String,
    pub revision: i64,
    pub kind: Kind,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SearchRequest {
    pub query: String,
    pub request_id: u64,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ListRequest {
    pub kind: Kind,
    pub query: Option<String>,
    #[serde(rename = "type")]
    pub entry_type: Option<String>,
    pub tag: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct KindRequest {
    pub kind: Kind,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GetRequest {
    pub kind: Kind,
    pub id: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DeleteRequest {
    pub kind: Kind,
    pub id: String,
    pub expected_revision: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PinRequest {
    pub kind: Kind,
    pub id: String,
    pub expected_revision: i64,
    pub pinned: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CopyRequest {
    pub kind: Kind,
    pub id: String,
    /// 0 means "whatever revision the backend currently holds" (finder path).
    pub expected_revision: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RunRequest {
    pub id: String,
    pub expected_revision: i64,
    pub approved: bool,
    /// Values for the command's `{{param}}` placeholders, by name. Empty for a command without
    /// them. Resolved `{{secret:<name>}}` values are never accepted here: they come from the vault.
    pub params: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SaveRequest {
    pub draft: EntryDraft,
}

/// Which folder to read tasks from.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScanProjectRequest {
    pub path: String,
}

/// Which of a scan's candidates to save. `all` imports every one of them, which is what `--all`
/// means on the command line.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ImportProjectRequest {
    pub path: String,
    pub names: Vec<String>,
    pub all: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OpenLibraryRequest {
    pub kind: Kind,
    pub entry_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardExclusion {
    pub supported: bool,
    pub mechanism: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyResult {
    pub kind: Kind,
    pub id: String,
    pub expires_at_ms: i64,
    pub excluded: bool,
    pub exclusion: ClipboardExclusion,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultState {
    pub unlocked: bool,
    pub manual_lock: bool,
    pub keyring_available: bool,
    pub keyring_unlocked: bool,
    pub vault_available: bool,
    pub generation: u64,
    pub authentication_required: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppStateInfo {
    pub vault: VaultState,
    pub version: String,
    pub authenticated_unlock_available: bool,
    pub clipboard_exclusion: ClipboardExclusion,
    pub backup_dir: String,
    /// The project the finder was opened from, if any. Sent to every window so a palette created
    /// after the detection thread answered can still show what it ranked by.
    pub finder_context: Option<FinderContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    #[serde(default = "crate::keybindings::defaults")]
    pub keybindings: std::collections::BTreeMap<String, String>,
    pub theme: String,
    pub autostart: bool,
    pub clipboard_expiry_seconds: u64,
    pub terminal: Vec<String>,
    /// Rank the project the terminal was in first. Off means no detection at all: `/proc` and the
    /// compositor are left completely alone, not just their result ignored.
    pub project_context_enabled: bool,
    /// Offer commands taken from the shell's own history as starting points for new entries.
    /// Off, the history files are never opened.
    pub history_suggestions_enabled: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            keybindings: crate::keybindings::defaults(),
            theme: "system".into(),
            autostart: false,
            clipboard_expiry_seconds: 30,
            terminal: vec!["x-terminal-emulator".into(), "-e".into()],
            project_context_enabled: true,
            history_suggestions_enabled: true,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EntriesChanged {
    pub kind: Kind,
    pub id: String,
    pub revision: i64,
    pub operation: &'static str,
    pub vault_generation: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowIntent {
    pub action: &'static str,
    pub kind: Kind,
    pub entry_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupOutcome {
    pub source: String,
    pub commands: usize,
    pub secrets: usize,
}
