//! The MCP Servers panel: the definitions Dev Console keeps, the vault secrets bound to their
//! environment, and the masked preview of what each agent tool's config would receive.
//!
//! Nothing on this screen is a secret value. A definition carries the *name* of a vault secret;
//! previews mask every environment value ([`dev_console_core::mcp::MASK`]); and a sync reads the
//! vault only on the worker thread that writes the target config, so a locked vault is a
//! sentence, never a partial write.

use dev_console_core::argv::{format_argv, parse_argv};
use dev_console_core::error::AppResult;
use dev_console_core::mcp::{self, McpServer, McpStore, SyncOutcome, Target, TargetPreview};
use rune::{col, el, row, text, El, TextEdit};
use rune_kit::{Kit, TextInput};

use super::{dialogs, Library};
use crate::hub::message;
use crate::icons;
use crate::theme::{size, text as ts, Look};
use crate::widgets::{self, Tone, Variant};

#[derive(Default)]
pub struct McpPanel {
    pub servers: Vec<McpServer>,
    pub busy: bool,
    pub error: Option<String>,
    pub notice: Option<String>,
    /// The definition being added or edited.
    pub draft: Option<McpDraft>,
    /// The last masked preview, one per target.
    pub previews: Option<Vec<TargetPreview>>,
}

/// The editor fields of one definition. `args` is one command line, split the way the Run
/// setting is; `env` and `secret_env` are `KEY=value, OTHER=value` lists.
pub struct McpDraft {
    pub id: Option<String>,
    pub name: TextEdit,
    pub command: TextEdit,
    pub args: TextEdit,
    pub env: TextEdit,
    pub secret_env: TextEdit,
    pub enabled: bool,
    pub error: Option<String>,
}

impl Default for McpDraft {
    fn default() -> Self {
        McpDraft::new()
    }
}

impl McpDraft {
    pub fn new() -> McpDraft {
        McpDraft {
            id: None,
            name: TextEdit::new(String::new()),
            command: TextEdit::new(String::new()),
            args: TextEdit::new(String::new()),
            env: TextEdit::new(String::new()),
            secret_env: TextEdit::new(String::new()),
            enabled: true,
            error: None,
        }
    }

    pub fn from_server(server: &McpServer) -> McpDraft {
        McpDraft {
            id: Some(server.id.clone()),
            name: TextEdit::new(server.name.clone()),
            command: TextEdit::new(server.command.clone()),
            args: TextEdit::new(format_argv(&server.args)),
            env: TextEdit::new(mcp::format_pairs(&server.env)),
            secret_env: TextEdit::new(mcp::format_pairs(&server.secret_env)),
            enabled: server.enabled,
            error: None,
        }
    }

    /// The definition these fields describe, or the first thing wrong with them.
    pub fn to_server(&self) -> AppResult<McpServer> {
        let server = McpServer {
            id: self.id.clone().unwrap_or_default(),
            name: self.name.text.trim().to_string(),
            command: self.command.text.trim().to_string(),
            args: parse_argv(&self.args.text)?,
            env: mcp::parse_pairs(&self.env.text)?,
            secret_env: mcp::parse_pairs(&self.secret_env.text)?,
            enabled: self.enabled,
        };
        mcp::validate(&server)?;
        Ok(server)
    }
}

impl Library {
    /// Opens the panel and reads the definitions. A definition holds no secret value, so this
    /// works while the vault is locked; only a sync that binds secrets needs it open.
    pub fn open_mcp(&mut self) {
        if self.mcp.is_some() {
            return;
        }
        self.mcp = Some(McpPanel::default());
        self.load_mcp_servers();
    }

    pub fn close_mcp(&mut self) {
        self.mcp = None;
    }

    fn mcp_store(&self) -> AppResult<McpStore> {
        match &self.mcp_store_path {
            Some(path) => Ok(McpStore::at(path.clone())),
            None => McpStore::default_path(),
        }
    }

    fn set_mcp_error(&mut self, error: impl ToString) {
        if let Some(panel) = self.mcp.as_mut() {
            panel.busy = false;
            panel.error = Some(error.to_string());
        }
    }

    pub fn load_mcp_servers(&mut self) {
        let store = match self.mcp_store() {
            Ok(store) => store,
            Err(error) => return self.set_mcp_error(message(&error)),
        };
        let Some(panel) = self.mcp.as_mut() else {
            return;
        };
        panel.busy = true;
        panel.error = None;
        self.exec().clone().run(
            self,
            move || store.load(),
            |state, outcome| {
                let Some(panel) = state.mcp.as_mut() else {
                    return;
                };
                panel.busy = false;
                match outcome {
                    Ok(servers) => panel.servers = servers,
                    Err(error) => panel.error = Some(message(&error)),
                }
            },
        );
    }

    pub fn start_mcp_new(&mut self) {
        if let Some(panel) = self.mcp.as_mut() {
            if panel.busy {
                return;
            }
            panel.draft = Some(McpDraft::new());
            panel.error = None;
            panel.notice = None;
        }
    }

    pub fn start_mcp_edit(&mut self, id: String) {
        let Some(panel) = self.mcp.as_mut() else {
            return;
        };
        if panel.busy {
            return;
        }
        if let Some(server) = panel.servers.iter().find(|server| server.id == id) {
            panel.draft = Some(McpDraft::from_server(server));
            panel.error = None;
            panel.notice = None;
        }
    }

    pub fn cancel_mcp_edit(&mut self) {
        if let Some(panel) = self.mcp.as_mut() {
            panel.draft = None;
        }
    }

    pub fn save_mcp_draft(&mut self) {
        let store = match self.mcp_store() {
            Ok(store) => store,
            Err(error) => return self.set_mcp_error(message(&error)),
        };
        let Some(panel) = self.mcp.as_mut() else {
            return;
        };
        if panel.busy {
            return;
        }
        let Some(draft) = panel.draft.as_ref() else {
            return;
        };
        let server = match draft.to_server() {
            Ok(server) => server,
            Err(error) => {
                if let Some(draft) = panel.draft.as_mut() {
                    draft.error = Some(error.to_string());
                }
                return;
            }
        };
        let name = server.name.clone();
        panel.busy = true;
        panel.error = None;
        panel.notice = None;
        self.exec().clone().run(
            self,
            move || -> AppResult<(McpServer, Vec<McpServer>)> {
                let saved = store.upsert(server)?;
                let servers = store.load()?;
                Ok((saved, servers))
            },
            move |state, outcome| {
                let Some(panel) = state.mcp.as_mut() else {
                    return;
                };
                panel.busy = false;
                match outcome {
                    Ok((_, servers)) => {
                        panel.servers = servers;
                        panel.draft = None;
                        panel.previews = None;
                        panel.notice = Some(format!("Saved “{name}”."));
                    }
                    Err(error) => panel.error = Some(message(&error)),
                }
            },
        );
    }

    pub fn toggle_mcp_server(&mut self, id: String) {
        let store = match self.mcp_store() {
            Ok(store) => store,
            Err(error) => return self.set_mcp_error(message(&error)),
        };
        let Some(panel) = self.mcp.as_mut() else {
            return;
        };
        if panel.busy {
            return;
        }
        let Some(enabled) = panel
            .servers
            .iter()
            .find(|server| server.id == id)
            .map(|server| !server.enabled)
        else {
            return;
        };
        panel.busy = true;
        panel.error = None;
        panel.notice = None;
        let target = id.clone();
        self.exec().clone().run(
            self,
            move || -> AppResult<Vec<McpServer>> {
                store.set_enabled(&target, enabled)?;
                store.load()
            },
            move |state, outcome| {
                let Some(panel) = state.mcp.as_mut() else {
                    return;
                };
                panel.busy = false;
                match outcome {
                    Ok(servers) => {
                        panel.servers = servers;
                        panel.notice = Some(if enabled {
                            "Enabled. It is written on the next sync.".to_string()
                        } else {
                            "Disabled. The next sync removes it from the tools.".to_string()
                        });
                    }
                    Err(error) => panel.error = Some(message(&error)),
                }
            },
        );
    }

    pub fn delete_mcp_server(&mut self, id: String) {
        let store = match self.mcp_store() {
            Ok(store) => store,
            Err(error) => return self.set_mcp_error(message(&error)),
        };
        let Some(panel) = self.mcp.as_mut() else {
            return;
        };
        if panel.busy {
            return;
        }
        panel.busy = true;
        panel.error = None;
        panel.notice = None;
        let target = id.clone();
        self.exec().clone().run(
            self,
            move || -> AppResult<Vec<McpServer>> {
                store.delete(&target)?;
                store.load()
            },
            move |state, outcome| {
                let Some(panel) = state.mcp.as_mut() else {
                    return;
                };
                panel.busy = false;
                match outcome {
                    Ok(servers) => {
                        panel.servers = servers;
                        if panel
                            .draft
                            .as_ref()
                            .is_some_and(|draft| draft.id.as_deref() == Some(id.as_str()))
                        {
                            panel.draft = None;
                        }
                        panel.previews = None;
                        panel.notice = Some(
                            "Deleted from Dev Console. Existing tool entries were left in place."
                                .into(),
                        );
                    }
                    Err(error) => panel.error = Some(message(&error)),
                }
            },
        );
    }

    /// Builds one masked preview per tool. Reads the target configs, never the vault.
    pub fn preview_mcp_sync(&mut self) {
        let Some(panel) = self.mcp.as_mut() else {
            return;
        };
        if panel.busy {
            return;
        }
        let servers = panel.servers.clone();
        panel.busy = true;
        panel.error = None;
        panel.notice = None;
        self.exec().clone().run(
            self,
            move || -> AppResult<Vec<TargetPreview>> {
                Target::ALL
                    .iter()
                    .map(|target| mcp::preview(*target, &servers))
                    .collect()
            },
            |state, outcome| {
                let Some(panel) = state.mcp.as_mut() else {
                    return;
                };
                panel.busy = false;
                match outcome {
                    Ok(previews) => panel.previews = Some(previews),
                    Err(error) => panel.error = Some(message(&error)),
                }
            },
        );
    }

    /// Writes the enabled definitions into one tool's config, or all of them. Bound secrets are
    /// read from the unlocked vault on the worker thread; a locked vault writes nothing.
    pub fn apply_mcp_sync(&mut self, target: Option<Target>) {
        let Some(panel) = self.mcp.as_mut() else {
            return;
        };
        if panel.busy {
            return;
        }
        let servers = panel.servers.clone();
        panel.busy = true;
        panel.error = None;
        panel.notice = None;
        let state = self.hub().state.clone();
        let targets: Vec<Target> = match target {
            Some(target) => vec![target],
            None => Target::ALL.to_vec(),
        };
        self.exec().clone().run(
            self,
            move || -> AppResult<Vec<SyncOutcome>> {
                let mut outcomes = Vec::new();
                for target in targets {
                    let outcome = mcp::sync(target, &servers, &|name| {
                        mcp::vault_secret(&state.vault, name)
                    })?;
                    outcomes.push(outcome);
                }
                Ok(outcomes)
            },
            |state, outcome| {
                let Some(panel) = state.mcp.as_mut() else {
                    return;
                };
                panel.busy = false;
                match outcome {
                    Ok(outcomes) => {
                        panel.notice = Some(
                            outcomes
                                .iter()
                                .map(describe_sync)
                                .collect::<Vec<_>>()
                                .join("  ·  "),
                        );
                        panel.previews = None;
                    }
                    Err(error) => panel.error = Some(message(&error)),
                }
            },
        );
    }

    /// A text field inside the open draft, or the scratch field when no draft is open.
    pub(crate) fn mcp_field(&mut self, pick: fn(&mut McpDraft) -> &mut TextEdit) -> &mut TextEdit {
        match self.mcp.as_mut().and_then(|panel| panel.draft.as_mut()) {
            Some(draft) => pick(draft),
            None => &mut self.scratch,
        }
    }
}

fn describe_sync(outcome: &SyncOutcome) -> String {
    let path = outcome.path.display();
    if !outcome.changed {
        return format!("{}: already up to date ({}).", outcome.target.label(), path);
    }
    let backup = outcome
        .backup
        .as_ref()
        .map(|backup| format!(" Backup: {}.", backup.display()))
        .unwrap_or_default();
    let kept = if outcome.kept.is_empty() {
        String::new()
    } else {
        format!(
            " {} {} kept as they were.",
            outcome.kept.len(),
            if outcome.kept.len() == 1 {
                "other server is"
            } else {
                "other servers are"
            }
        )
    };
    format!(
        "{}: wrote {} {} to {}.{backup}{kept}",
        outcome.target.label(),
        outcome.synced.len(),
        if outcome.synced.len() == 1 {
            "server"
        } else {
            "servers"
        },
        path
    )
}

fn field(label: &str, input: El, look: &Look) -> El {
    col()
        .w_full()
        .gap(4.0)
        .child(text(label.to_owned()).font(ts::SM).color(look.muted))
        .child(input)
}

fn plate(look: &Look, key: String, words: &str) -> El {
    row()
        .key(key)
        .w_full()
        .px(size::SP3)
        .py(8.0)
        .radius(size::RADIUS)
        .fill(look.sunken)
        .child(
            text(words.to_owned())
                .font(ts::MONO_SM)
                .color(look.fg)
                .selectable(true)
                .wrap_anywhere()
                .grow(1.0),
        )
}

pub fn view(_state: &Library, panel: &McpPanel, look: &Look, kit: &Kit) -> El {
    let busy = panel.busy;
    let mut body: Vec<El> = vec![text(
        "MCP servers Dev Console can write into your agent tools. A secret stays in the vault: a definition only names it, and a preview masks every value.",
    )
    .font(ts::BODY)
    .color(look.muted)
    .wrap()
    .w_full()];

    if panel.servers.is_empty() && panel.draft.is_none() {
        body.push(
            text(
                "No MCP servers yet. Add one, then preview what each tool's config would receive.",
            )
            .key("mcp-empty")
            .font(ts::SM)
            .color(look.muted)
            .wrap()
            .w_full(),
        );
    }
    for server in &panel.servers {
        let id = server.id.clone();
        let mut line = row()
            .key(format!("mcp-server-{id}"))
            .w_full()
            .gap(size::SP2)
            .py(6.0)
            .center_y()
            .flex_wrap()
            .child(
                col()
                    .grow(1.0)
                    .min_w(160.0)
                    .gap(2.0)
                    .child(text(server.name.clone()).font(ts::MEDIUM).color(look.fg))
                    .child(
                        text(format!("{} {}", server.command, server.args.join(" ")))
                            .font(ts::MONO_SM)
                            .color(look.muted)
                            .truncate()
                            .w_full(),
                    )
                    .children((!server.secret_env.is_empty()).then(|| {
                        text(format!("Vault: {}", mcp::format_pairs(&server.secret_env)))
                            .font(ts::XS)
                            .color(look.dim)
                            .truncate()
                            .w_full()
                    })),
            )
            .child(
                widgets::badge(
                    look,
                    if server.enabled {
                        "Enabled"
                    } else {
                        "Disabled"
                    },
                    if server.enabled { look.ok } else { look.muted },
                    if server.enabled {
                        look.ok_soft
                    } else {
                        look.fg.alpha(0.06)
                    },
                )
                .key(format!("mcp-status-{id}")),
            )
            .child({
                let toggle = widgets::button_sm(
                    look,
                    format!("mcp-toggle-{id}"),
                    if server.enabled { "Disable" } else { "Enable" },
                    None,
                    Variant::Default,
                );
                let target = id.clone();
                if busy {
                    widgets::disabled(toggle)
                } else {
                    toggle.on_press(move |state: &mut Library| {
                        state.toggle_mcp_server(target.clone())
                    })
                }
            })
            .child({
                let edit = widgets::button_sm(
                    look,
                    format!("mcp-edit-{id}"),
                    "Edit",
                    None,
                    Variant::Default,
                );
                let target = id.clone();
                if busy {
                    widgets::disabled(edit)
                } else {
                    edit.on_press(move |state: &mut Library| state.start_mcp_edit(target.clone()))
                }
            })
            .child({
                let delete = widgets::button_sm(
                    look,
                    format!("mcp-delete-{id}"),
                    "Delete",
                    None,
                    Variant::Danger,
                );
                let target = id.clone();
                if busy {
                    widgets::disabled(delete)
                } else {
                    delete.on_press(move |state: &mut Library| {
                        state.delete_mcp_server(target.clone())
                    })
                }
            });
        line = line.border_sides([0.0, 0.0, 1.0, 0.0], look.line_hair);
        body.push(line);
    }

    let add = widgets::button_sm(
        look,
        "mcp-new",
        "New server",
        Some(&icons::PLUS),
        Variant::Default,
    );
    body.push(if busy || panel.draft.is_some() {
        widgets::disabled(add)
    } else {
        add.on_press(|state: &mut Library| state.start_mcp_new())
    });

    if let Some(draft) = &panel.draft {
        let title = if draft.id.is_some() {
            "Edit MCP server"
        } else {
            "New MCP server"
        };
        let mut editor = col()
            .key("mcp-editor")
            .w_full()
            .gap(size::SP2)
            .padding(size::SP3)
            .radius(size::RADIUS_LG - 2.0)
            .fill(look.sunken)
            .border(1.0, look.line_hair)
            .child(widgets::section_label(look, title))
            .child(field(
                "Name",
                TextInput::new(&draft.name)
                    .width(None)
                    .label("MCP server name")
                    .placeholder("filesystem")
                    .on_edit(|state: &mut Library| state.mcp_field(|draft| &mut draft.name))
                    .build(kit)
                    .key("mcp-name"),
                look,
            ))
            .child(field(
                "Command",
                TextInput::new(&draft.command)
                    .width(None)
                    .label("MCP server command")
                    .placeholder("npx")
                    .on_edit(|state: &mut Library| state.mcp_field(|draft| &mut draft.command))
                    .build(kit)
                    .key("mcp-command"),
                look,
            ))
            .child(field(
                "Arguments (quotes kept)",
                TextInput::new(&draft.args)
                    .width(None)
                    .label("MCP server arguments")
                    .placeholder("-y @modelcontextprotocol/server-filesystem")
                    .text_style(ts::MONO)
                    .on_edit(|state: &mut Library| state.mcp_field(|draft| &mut draft.args))
                    .build(kit)
                    .key("mcp-args"),
                look,
            ))
            .child(field(
                "Environment (KEY=value, not secret)",
                TextInput::new(&draft.env)
                    .width(None)
                    .label("MCP server environment values")
                    .placeholder("LOG_LEVEL=info")
                    .text_style(ts::MONO)
                    .on_edit(|state: &mut Library| state.mcp_field(|draft| &mut draft.env))
                    .build(kit)
                    .key("mcp-env"),
                look,
            ))
            .child(field(
                "Vault secrets (VARIABLE=secret name)",
                TextInput::new(&draft.secret_env)
                    .width(None)
                    .label("MCP server vault secret bindings")
                    .placeholder("API_KEY=proxy-token")
                    .text_style(ts::MONO)
                    .on_edit(|state: &mut Library| state.mcp_field(|draft| &mut draft.secret_env))
                    .build(kit)
                    .key("mcp-secret-env"),
                look,
            ))
            .child(
                row()
                    .key("mcp-draft-actions")
                    .w_full()
                    .gap(size::SP2)
                    .center_y()
                    .child({
                        let enabled = draft.enabled;
                        widgets::button_sm(
                            look,
                            "mcp-draft-enabled",
                            if enabled { "Enabled" } else { "Disabled" },
                            None,
                            Variant::Default,
                        )
                        .help("Whether a sync writes this server")
                        .on_press(|state: &mut Library| {
                            if let Some(draft) =
                                state.mcp.as_mut().and_then(|panel| panel.draft.as_mut())
                            {
                                draft.enabled = !draft.enabled;
                            }
                        })
                    })
                    .child(el().grow(1.0))
                    .child(
                        widgets::button_sm(look, "mcp-cancel", "Cancel", None, Variant::Default)
                            .on_press(|state: &mut Library| state.cancel_mcp_edit()),
                    )
                    .child({
                        let save =
                            widgets::button_sm(look, "mcp-save", "Save", None, Variant::Primary);
                        if busy {
                            widgets::disabled(save)
                        } else {
                            save.on_press(|state: &mut Library| state.save_mcp_draft())
                        }
                    }),
            );
        if let Some(error) = &draft.error {
            editor = editor.child(widgets::status_line(
                look,
                "mcp-draft-error",
                Tone::Error,
                error,
            ));
        }
        body.push(editor);
    }

    // The sync half: a masked preview per tool, then the writes themselves.
    let mut sync = col()
        .key("mcp-sync")
        .w_full()
        .gap(size::SP2)
        .pt(size::SP3)
        .border_sides([1.0, 0.0, 0.0, 0.0], look.line_hair)
        .child(widgets::section_label(look, "Sync into agent tools"))
        .child(
            text("Sync updates enabled servers and removes disabled ones by name. Existing configs are backed up to .bak.")
                .font(ts::SM)
                .color(look.muted)
                .wrap()
                .w_full(),
        );
    let preview = widgets::button_sm(
        look,
        "mcp-preview",
        "Preview sync",
        Some(&icons::REVEAL),
        Variant::Default,
    );
    sync = sync.child(if busy {
        widgets::disabled(preview)
    } else {
        preview.on_press(|state: &mut Library| state.preview_mcp_sync())
    });
    if let Some(previews) = &panel.previews {
        for preview in previews {
            let id = preview.target.id();
            let mut section = col()
                .key(format!("mcp-preview-{id}"))
                .w_full()
                .gap(4.0)
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .center_y()
                        .child(text(preview.target.label()).font(ts::MEDIUM).color(look.fg))
                        .child(
                            text(preview.path.display().to_string())
                                .font(ts::MONO_SM)
                                .color(look.muted)
                                .truncate(),
                        ),
                )
                .child(plate(
                    look,
                    format!("mcp-preview-block-{id}"),
                    if preview.block.trim().is_empty() {
                        "Nothing to write: no server is enabled."
                    } else {
                        preview.block.as_str()
                    },
                ))
                .child(caption(
                    look,
                    if preview.kept.is_empty() {
                        "No other servers in this config.".to_string()
                    } else {
                        format!("Kept as they are: {}.", preview.kept.join(", "))
                    },
                ));
            section = section.child(
                text("Environment values are masked. Bound servers launch through Dev Console and need an unlocked vault at startup.")
                    .font(ts::XS)
                    .color(look.dim)
                    .wrap()
                    .w_full(),
            );
            sync = sync.child(section);
        }
    }
    let mut apply = row()
        .key("mcp-apply-actions")
        .w_full()
        .gap(size::SP2)
        .flex_wrap();
    for target in Target::ALL {
        let button = widgets::button_sm(
            look,
            format!("mcp-apply-{}", target.id()),
            &format!("Apply to {}", target.label()),
            None,
            Variant::Default,
        );
        apply = apply.child(if busy {
            widgets::disabled(button)
        } else {
            button.on_press(move |state: &mut Library| state.apply_mcp_sync(Some(target)))
        });
    }
    let all = widgets::button_sm(
        look,
        "mcp-apply-all",
        "Apply to all",
        Some(&icons::CHECK),
        Variant::Primary,
    );
    apply = apply.child(if busy {
        widgets::disabled(all)
    } else {
        all.on_press(|state: &mut Library| state.apply_mcp_sync(None))
    });
    sync = sync.child(apply);
    body.push(sync);

    if let Some(error) = &panel.error {
        body.push(widgets::status_line(look, "mcp-error", Tone::Error, error));
    }
    if let Some(notice) = &panel.notice {
        body.push(widgets::status_line(look, "mcp-notice", Tone::Ok, notice));
    }
    if busy {
        body.push(
            text("Working…")
                .key("mcp-busy")
                .role("status")
                .font(ts::SM)
                .color(look.muted),
        );
    }

    dialogs::shell(
        look,
        "mcp-dialog",
        "MCP servers",
        true,
        body,
        vec![
            el().grow(1.0),
            widgets::button(look, "mcp-close", "Close", None, Variant::Default)
                .on_press(|state: &mut Library| state.close_mcp()),
        ],
        |state: &mut Library| state.close_mcp(),
    )
}

fn caption(look: &Look, words: String) -> El {
    text(words).font(ts::XS).color(look.muted).wrap().w_full()
}
