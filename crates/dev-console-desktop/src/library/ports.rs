//! Ports: the live TCP listeners on this machine, the process behind each one, and the project it
//! belongs to.
//!
//! The scanner is [`dev_console_core::ports`]. Everything this view knows about the host comes
//! through [`Sources`], exactly as the CLI Proxy dashboard's reads do, so a scripted test can hand
//! it a synthetic list and a stop that only records the request. Nothing here inspects `/proc` or
//! signals a process unless the real source is in place.

use super::Library;
use crate::{
    hub::{message, Hub},
    icons,
    theme::{size, text as ts, Look},
    widgets,
};
use dev_console_core::error::AppResult;
use dev_console_core::models::{Kind, ListRequest};
use dev_console_core::ports::{self, ListeningPort};
use rune::{col, el, row, text, El, ScrollSpec, TextEdit};
use rune_kit::{Kit, TextInput};

/// Where the inspector's read and its one destructive action come from.
#[derive(Clone, Copy, Debug)]
pub struct Sources {
    /// The saved commands' working directories, then every listening port.
    pub list: fn(&[String]) -> AppResult<Vec<ListeningPort>>,
    /// SIGTERM to the confirmed listener and the processes it started, then SIGKILL for whatever is
    /// still running after the grace period. Returns once they are gone.
    pub stop: fn(&ListeningPort) -> AppResult<()>,
}

impl Default for Sources {
    fn default() -> Self {
        Self {
            list: ports::listening_ports,
            stop: ports::stop_listener,
        }
    }
}

/// The process a confirmation is about to stop. Naming it in the dialog is what keeps "Stop" from
/// being a click that kills something the reader did not mean.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingStop {
    pub port: u16,
    pub pid: u32,
    pub process: String,
    listener: ListeningPort,
}

#[derive(Default)]
pub struct Ports {
    pub open: bool,
    pub busy: bool,
    pub entries: Vec<ListeningPort>,
    pub query: TextEdit,
    pub error: Option<String>,
    /// The last answer, successful or not, shown under the header.
    pub status: Option<String>,
    pub pending_stop: Option<PendingStop>,
    serial: u64,
    pub(super) scanned: Option<std::time::Instant>,
}

impl Library {
    /// Opens the inspector, leaving any other view. A dirty draft still wins: switching away from it
    /// is refused everywhere else for the same reason.
    pub fn open_ports(&mut self) {
        if self.draft_dirty() {
            self.status = Some(super::BUSY_EDIT.into());
            return;
        }
        self.cancel_edit();
        self.selected_id = None;
        self.details = None;
        self.selected_suggestion = None;
        self.usage.open = false;
        self.ports.open = true;
        self.refresh_ports();
    }

    /// Finder's Details shortcut on a listener.
    pub fn show_port(&mut self, number: u16) {
        self.open_ports();
        if self.ports.open {
            self.ports.query.replace_text(format!(":{number}"));
        }
    }

    /// Re-reads `/proc` and re-attributes each port to a saved project.
    pub fn refresh_ports(&mut self) {
        let sources = self.ports_sources;
        self.ports.scanned = Some(std::time::Instant::now());
        self.ports.serial += 1;
        let serial = self.ports.serial;
        self.ports.busy = true;
        self.ports.error = None;
        let actions = self.hub.library.clone();
        self.exec().clone().run(
            self,
            move || {
                let known = actions
                    .list_entries(ListRequest {
                        kind: Kind::Command,
                        ..Default::default()
                    })
                    .map(|entries| {
                        entries
                            .into_iter()
                            .map(|entry| entry.working_directory)
                            .filter(|directory| !directory.is_empty())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                (sources.list)(&known)
            },
            move |state, outcome| {
                if state.ports.serial != serial {
                    return;
                }
                state.ports.busy = false;
                match outcome {
                    Ok(entries) => state.ports.entries = entries,
                    Err(error) => state.ports.error = Some(message(&error)),
                }
            },
        );
    }

    /// The rows the filter leaves, in the scanner's port order.
    pub fn visible_ports(&self) -> Vec<ListeningPort> {
        ports::filter_ports(&self.ports.entries, &self.ports.query.text)
    }

    /// Copy an openable localhost URL through the same clipboard owner as every other copy, so the
    /// expiry worker still clears it and a lock still owns what this app put there.
    pub fn copy_port_url(&mut self, index: usize) {
        let Some(port) = self.visible_ports().get(index).cloned() else {
            return;
        };
        let hub = self.hub.clone();
        let target = port.url.clone();
        self.exec().clone().run(
            self,
            move || copy_url(&hub, &target),
            move |state, outcome| match outcome {
                Ok(()) => {
                    state.ports.status = Some(format!("Copied {}.", port.url));
                    state.ports.error = None;
                }
                Err(error) => state.ports.error = Some(message(&error)),
            },
        );
    }

    /// Stop: ask first. The dialog names the process, its PID and the port before anything is sent.
    pub fn request_stop_port(&mut self, index: usize) {
        let Some(port) = self.visible_ports().get(index).cloned() else {
            return;
        };
        let Some(pid) = port.pid else {
            return;
        };
        self.ports.pending_stop = Some(PendingStop {
            listener: port.clone(),
            port: port.port,
            pid,
            process: port
                .process_name
                .clone()
                .or_else(|| {
                    port.command_line
                        .as_deref()
                        .and_then(|line| line.split_whitespace().next())
                        .map(str::to_owned)
                })
                .unwrap_or_default(),
        });
    }

    pub fn cancel_stop_port(&mut self) {
        self.ports.pending_stop = None;
    }

    /// Sends SIGTERM to the process the dialog named and the processes it started, waits for them to
    /// exit (SIGKILL ends what is left), then re-reads the ports so the row that exits disappears.
    pub fn confirm_stop_port(&mut self) {
        let Some(target) = self.ports.pending_stop.take() else {
            return;
        };
        let sources = self.ports_sources;

        self.exec().clone().run(
            self,
            move || (sources.stop)(&target.listener),
            move |state, outcome| match outcome {
                Ok(()) => {
                    state.ports.status = Some(format!(
                        "Stopped {} (port {}).",
                        if target.process.is_empty() {
                            "the process"
                        } else {
                            target.process.as_str()
                        },
                        target.port
                    ));
                    state.ports.error = None;
                    state.refresh_ports();
                }
                Err(error) => state.ports.error = Some(message(&error)),
            },
        );
    }
}

fn copy_url(hub: &Hub, url: &str) -> AppResult<()> {
    let expiry = hub.state.settings.get().clipboard_expiry_seconds;
    hub.state
        .clipboard
        .copy(Kind::Command, "port-url", url, expiry)
        .map(|_| ())
}

fn label(value: impl Into<String>, look: &Look) -> El {
    text(value).font(ts::SM).color(look.muted)
}

pub fn view(state: &Library, look: &Look, kit: &Kit) -> El {
    let ports = &state.ports;
    let displayed = state.visible_ports();
    let filter = TextInput::new(&ports.query)
        .width(Some(220.0))
        .label("Filter listening ports")
        .placeholder("Filter ports, processes, projects")
        .leading_icon(&icons::SEARCH)
        .on_edit(|state: &mut Library| &mut state.ports.query)
        .build(kit)
        .key("ports-filter");
    let refresh = widgets::icon_button(
        look,
        "ports-refresh",
        "Refresh listening ports",
        &icons::UPDATE,
        look.muted,
    );
    let refresh = if ports.busy {
        widgets::disabled(refresh)
    } else {
        refresh.on_press(|state: &mut Library| state.refresh_ports())
    };

    let mut lead = row().gap(6.0).center_y();
    if state.narrow {
        lead = lead.child(
            widgets::button_sm(
                look,
                "back-to-list",
                "Library",
                Some(&icons::BACK),
                widgets::Variant::Ghost,
            )
            .on_press_tx(|state: &mut Library, tx| {
                tx.instant();
                state.back_to_list();
            }),
        );
    }
    if ports.busy {
        lead = lead.child(
            label("Scanning…", look)
                .key("ports-scanning")
                .role("status")
                .label("Scanning listening ports…"),
        );
    }
    let head = row()
        .key("ports-header")
        .w_full()
        .min_h(48.0)
        .py(8.0)
        .pl(20.0)
        .pr(8.0)
        .gap(12.0)
        .center_y()
        .flex_wrap()
        .border_sides([0.0, 0.0, 1.0, 0.0], look.line_hair)
        .child(
            lead.child(text("Listening").font(ts::SM).color(look.muted))
                .child(text("/").font(ts::SM).color(look.dim))
                .child(
                    text("Ports")
                        .key("ports-title")
                        .font(ts::MEDIUM)
                        .color(look.fg),
                )
                .child(
                    text(format!(
                        "{} {}",
                        displayed.len(),
                        if displayed.len() == 1 {
                            "port"
                        } else {
                            "ports"
                        }
                    ))
                    .font(ts::SM)
                    .color(look.muted),
                ),
        )
        .child(el().grow(1.0))
        .child(filter)
        .child(refresh);

    let mut body = col()
        .key("ports-body")
        .w_full()
        .max_w(1100.0)
        .px(20.0)
        .py(20.0)
        .gap(12.0);
    if let Some(error) = &ports.error {
        body = body.child(
            text(error.clone())
                .key("ports-error")
                .role("alert")
                .font(ts::SM)
                .color(look.danger)
                .wrap(),
        );
    }
    if let Some(status) = &ports.status {
        body = body.child(
            text(status.clone())
                .key("ports-status")
                .role("status")
                .font(ts::SM)
                .color(look.muted)
                .wrap(),
        );
    }
    body = if displayed.is_empty() {
        if ports.busy {
            body.child(
                label("Scanning listening ports…", look)
                    .key("ports-loading")
                    .role("status"),
            )
        } else {
            body.child(widgets::empty_state(
                look,
                "ports-empty",
                &icons::TERMINAL,
                "No matching listening ports",
                if ports.entries.is_empty() {
                    "Start a local server, then choose Refresh."
                } else {
                    "Clear the filter to see every listening port."
                },
                Vec::new(),
            ))
        }
    } else {
        let mut table = col().key("ports-table").w_full().gap(0.0);
        let width = state.window_width
            - if state.narrow {
                0.0
            } else {
                state.sidebar_width()
            };
        let compact = width < 800.0;
        if !compact {
            table = table.child(columns(look));
        }
        for (index, port) in displayed.iter().enumerate() {
            table = table.child(port_row(look, port, index, compact));
        }
        body.child(table)
    };

    col()
        .key("ports-view")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(head)
        .child(
            col()
                .key("ports-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(body),
        )
}

const W_PORT: f32 = 64.0;
const W_ADDRESS: f32 = 140.0;
const W_PROCESS: f32 = 150.0;
const W_PID: f32 = 64.0;
const W_ACTIONS: f32 = 104.0;

fn header(value: &str, look: &Look) -> El {
    text(value.to_owned()).font(ts::XS).color(look.muted)
}

fn columns(look: &Look) -> El {
    row()
        .key("ports-columns")
        .w_full()
        .py(8.0)
        .px(8.0)
        .gap(size::SP2)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], look.line)
        .child(cell(header("Port", look), W_PORT))
        .child(cell(header("Bind address", look), W_ADDRESS))
        .child(cell(header("Process", look), W_PROCESS))
        .child(cell(header("PID", look), W_PID))
        .child(
            row()
                .grow(1.0)
                .min_w(0.0)
                .child(header("Project / working directory", look)),
        )
        .child(el().w(W_ACTIONS))
}

fn cell(content: El, width: f32) -> El {
    row().w(width).child(content)
}

fn port_row(look: &Look, port: &ListeningPort, index: usize, compact: bool) -> El {
    let process = port
        .process_name
        .clone()
        .or_else(|| {
            port.command_line
                .as_deref()
                .and_then(|line| line.split_whitespace().next())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "Unknown process".into());
    let pid = port
        .pid
        .map(|pid| pid.to_string())
        .unwrap_or_else(|| "—".into());
    let project = port.project.clone();
    let cwd = port.cwd.clone().unwrap_or_default();

    let open = widgets::icon_button(
        look,
        format!("port-open-{index}"),
        &format!("Open {}", port.url),
        &icons::EXTERNAL,
        look.muted,
    )
    .on_press({
        let url = port.url.clone();
        move |state: &mut Library| state.open_url(url.clone())
    });
    let copy = widgets::icon_button(
        look,
        format!("port-copy-{index}"),
        &format!("Copy {}", port.url),
        &icons::COPY,
        look.muted,
    )
    .on_press(move |state: &mut Library| state.copy_port_url(index));
    let stop = widgets::icon_button(
        look,
        format!("port-stop-{index}"),
        &format!(
            "Stop {process}{}",
            port.pid
                .map(|pid| format!(" (PID {pid})"))
                .unwrap_or_default()
        ),
        &icons::TRASH,
        look.danger,
    );
    let stop = if port.pid.is_some_and(|pid| pid > 1) && port.pid != Some(std::process::id()) {
        stop.on_press(move |state: &mut Library| state.request_stop_port(index))
    } else {
        widgets::disabled(stop)
    };

    let project_cell = col().grow(1.0).min_w(0.0).gap(2.0);
    let project_cell = match project {
        Some(project) => project_cell.child(
            text(project)
                .key(format!("port-project-{index}"))
                .font(ts::SM)
                .color(look.fg)
                .truncate(),
        ),
        None => project_cell,
    };
    let project_cell = project_cell.child(
        text(if cwd.is_empty() {
            "No working directory".into()
        } else {
            widgets::short_path(&cwd)
        })
        .key(format!("port-cwd-{index}"))
        .label(if cwd.is_empty() {
            "No working directory".to_owned()
        } else {
            format!("Working directory: {cwd}")
        })
        .font(ts::XS)
        .color(look.muted)
        .truncate(),
    );

    let line = row()
        .key(format!("port-row-{index}"))
        .role("group")
        .label(format!("Port {} {process}", port.port))
        .w_full()
        .min_h(48.0)
        .py(6.0)
        .px(8.0)
        .gap(size::SP2)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], look.line_hair)
        .hover(look.fg.alpha(0.04));
    let actions = row()
        .w(W_ACTIONS)
        .gap(2.0)
        .center_y()
        .child(open)
        .child(copy)
        .child(stop);
    if compact {
        let summary = row()
            .w_full()
            .gap(size::SP2)
            .center_y()
            .child(
                text(port.port.to_string())
                    .key(format!("port-number-{index}"))
                    .font(ts::MONO)
                    .color(look.fg),
            )
            .child(
                text(process)
                    .key(format!("port-process-{index}"))
                    .font(ts::BODY)
                    .color(look.fg)
                    .truncate(),
            )
            .child(
                text(pid)
                    .key(format!("port-pid-{index}"))
                    .font(ts::MONO_SM)
                    .color(look.muted),
            );
        let details = row()
            .w_full()
            .gap(size::SP2)
            .center_y()
            .child(
                text(port.address.clone())
                    .key(format!("port-address-{index}"))
                    .font(ts::MONO_SM)
                    .color(look.muted)
                    .truncate(),
            )
            .child(project_cell);
        return line
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(4.0)
                    .child(summary)
                    .child(details),
            )
            .child(actions);
    }
    line.child(cell(
        text(port.port.to_string())
            .key(format!("port-number-{index}"))
            .font(ts::MONO)
            .color(look.fg),
        W_PORT,
    ))
    .child(cell(
        text(port.address.clone())
            .key(format!("port-address-{index}"))
            .font(ts::MONO_SM)
            .color(look.muted)
            .truncate(),
        W_ADDRESS,
    ))
    .child(cell(
        text(process)
            .key(format!("port-process-{index}"))
            .font(ts::BODY)
            .color(look.fg)
            .truncate(),
        W_PROCESS,
    ))
    .child(cell(
        text(pid)
            .key(format!("port-pid-{index}"))
            .font(ts::MONO_SM)
            .color(look.muted),
        W_PID,
    ))
    .child(project_cell)
    .child(actions)
}
