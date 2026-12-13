//! Control channel between a second `dev-console` process and the resident one.
//!
//! The single-instance callback forwards launch intent but is fire-and-forget, so it cannot
//! answer "did the lock actually complete?". The resident app therefore listens on a private
//! Unix socket in the user's runtime directory and answers one JSON request per connection
//! with one JSON reply.
//!
//! Why a private socket instead of a session-bus service: it gives the synchronous
//! request/acknowledge pair the CLI needs with no dependency on a bus daemon, no well-known
//! name to collide with, a hard timeout, and access control that is simply the filesystem —
//! the socket lives in a 0700 directory with 0600 permissions, so only this user can connect.
//! Nothing but commands, non-sensitive vault state and the finder's detected project folder
//! crosses it; secret values, secret metadata and the vault key never do.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::hub::Hub;
use dev_console_core::services::WindowCommand;
use serde::{Deserialize, Serialize};

use crate::cli::{CliproxyCommand, McpCommand, VaultCommand};

use dev_console_core::error::{AppError, AppResult};
use dev_console_core::models::{EntriesChanged, VaultState};
use dev_console_core::services::AppEvent;
use dev_console_core::state::AppState;

pub const EXIT_OK: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_LOCKED: i32 = 10;
pub const EXIT_UNAVAILABLE: i32 = 20;
pub const EXIT_NOT_RUNNING: i32 = 30;

const MAX_REQUEST_BYTES: usize = 128 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_line: Option<String>,
    /// Candidate names for `project.import`; ignored by every other command.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<String>,
    /// Save every task a folder defines, rather than the named ones.
    #[serde(default, skip_serializing_if = "is_false")]
    pub all: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reply {
    pub ok: bool,
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault: Option<VaultState>,
}

fn runtime_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("DEV_CONSOLE_RUNTIME_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir).join("dev-console");
        }
    }
    // Without XDG_RUNTIME_DIR there is no user-session directory to hide the socket in, so
    // fall back to a per-uid directory in /tmp that only this user may enter.
    let uid = unsafe { libc::getuid() };
    std::env::temp_dir().join(format!("dev-console-{uid}"))
}

pub fn socket_path() -> PathBuf {
    runtime_dir().join("control.sock")
}

fn code_for(state: &VaultState) -> i32 {
    if state.unlocked {
        EXIT_OK
    } else if !state.vault_available {
        EXIT_UNAVAILABLE
    } else {
        EXIT_LOCKED
    }
}

/// Starts the accept loop. A failure to listen must never stop the app from running: the
/// GUI keeps working and the CLI falls back to its offline behaviour. Returns whether this
/// process owns the socket, which is what entitles it to remove the file on the way out.
pub fn serve(app: &Hub, state: Arc<AppState>) -> bool {
    let path = socket_path();
    if let Some(parent) = path.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            eprintln!("dev-console: control channel disabled ({error})");
            return false;
        }
        dev_console_core::paths::set_dir_private(parent).ok();
    }
    // A socket left behind by a killed instance is safe to replace: nothing is listening on it.
    if path.exists() && UnixStream::connect(&path).is_err() {
        std::fs::remove_file(&path).ok();
    }
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("dev-console: control channel already running or unavailable ({error})");
            return false;
        }
    };
    dev_console_core::paths::set_file_private(&path).ok();
    let handle = app.clone();
    std::thread::Builder::new()
        .name("control-channel".into())
        .spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(stream) => {
                        let handle = handle.clone();
                        let state = Arc::clone(&state);
                        std::thread::spawn(move || {
                            if let Err(error) = handle_connection(stream, &handle, &state) {
                                eprintln!("dev-console: control request failed: {error}");
                            }
                        });
                    }
                    Err(error) => eprintln!("dev-console: control accept failed: {error}"),
                }
            }
        })
        .expect("control channel thread");
    true
}

pub fn remove_socket() {
    std::fs::remove_file(socket_path()).ok();
}

fn handle_connection(stream: UnixStream, app: &Hub, state: &Arc<AppState>) -> AppResult<()> {
    stream.set_read_timeout(Some(REQUEST_TIMEOUT)).ok();
    stream.set_write_timeout(Some(REQUEST_TIMEOUT)).ok();
    let mut reader = BufReader::new(std::io::Read::take(
        stream
            .try_clone()
            .map_err(|e| AppError::Other(e.to_string()))?,
        (MAX_REQUEST_BYTES + 1) as u64,
    ));
    let mut line = String::new();
    let read = reader
        .read_line(&mut line)
        .map_err(|e| AppError::Other(e.to_string()))?;
    if read == 0 || read > MAX_REQUEST_BYTES {
        return Err(AppError::Validation(
            "control request was empty or too large".into(),
        ));
    }
    let request: Request = serde_json::from_str(line.trim())
        .map_err(|_| AppError::Validation("control request was not valid JSON".into()))?;
    let reply = dispatch(&request, app, state);
    let mut stream = stream;
    stream
        .write_all(serde_json::to_vec(&reply)?.as_slice())
        .map_err(|e| AppError::Other(e.to_string()))?;
    stream.write_all(b"\n").ok();
    stream.flush().ok();
    Ok(())
}

/// The authoritative implementation, shared by the socket server and the in-process paths.
///
/// The whole request travels in, because `project.import` needs the selected task names as well
/// as the folder.
pub fn dispatch(request: &Request, app: &Hub, state: &Arc<AppState>) -> Reply {
    let command = request.command.as_str();
    let path = request.path.as_deref();
    match command {
        "project.visit" => {
            let result = dev_console_core::environment::visit(&state.vault, path.unwrap_or(""));
            // The shell only sends its cwd. Never return environment values or paths.
            Reply {
                ok: result.is_ok(),
                code: if result.is_ok() { EXIT_OK } else { EXIT_ERROR },
                message: String::new(),
                vault: None,
            }
        }
        "history.record" => {
            // Older loaded hooks still discover a directory on its first command. Environment
            // capture is independent of whether command recommendations are enabled.
            if let Some(path) = path {
                let _ = dev_console_core::environment::visit(&state.vault, path);
            }
            let result = if state.settings.get().history_suggestions_enabled {
                dev_console_core::project_history::database_path()
                    .and_then(|path| dev_console_core::project_history::ProjectHistory::open(&path))
                    .and_then(|store| {
                        store.record(
                            path.unwrap_or(""),
                            request.shell_line.as_deref().unwrap_or(""),
                        )
                    })
            } else {
                Ok(false)
            };
            // Never echo command text or storage errors back to the shell hook.
            Reply {
                ok: result.is_ok(),
                code: if result.is_ok() { EXIT_OK } else { EXIT_ERROR },
                message: String::new(),
                vault: None,
            }
        }

        "import.bitwarden" => {
            let result = match path {
                Some(path) => dev_console_core::import::bitwarden(state, path),
                None => Err(AppError::Validation("a file path is required".into())),
            };
            match result {
                Ok(outcome) => {
                    if outcome.imported + outcome.renamed > 0 {
                        let _ = deliver(app, &AppEvent::VaultStateChanged(state.vault.state()));
                    }
                    let mut message = format!(
                        "imported {} secrets, renamed {}, {} already existed",
                        outcome.imported, outcome.renamed, outcome.duplicates
                    );
                    for skipped in &outcome.skipped {
                        message.push_str(&format!("\nskipped: {skipped}"));
                    }
                    Reply {
                        ok: true,
                        code: EXIT_OK,
                        message,
                        vault: None,
                    }
                }
                Err(error) => Reply {
                    ok: false,
                    code: EXIT_ERROR,
                    message: error.to_string(),
                    vault: Some(state.vault.state()),
                },
            }
        }
        "project.scan" => match path {
            Some(path) => match dev_console_core::projects::scan(path, &state.repo) {
                Ok(found) => Reply {
                    ok: true,
                    code: EXIT_OK,
                    message: describe_scan(&found),
                    vault: None,
                },
                Err(error) => Reply {
                    ok: false,
                    code: EXIT_ERROR,
                    message: error.to_string(),
                    vault: Some(state.vault.state()),
                },
            },
            None => Reply {
                ok: false,
                code: EXIT_ERROR,
                message: "a project folder is required".into(),
                vault: None,
            },
        },
        "project.import" => {
            let result = match path {
                Some(path) => dev_console_core::projects::import(
                    path,
                    &request.names,
                    request.all,
                    &state.repo,
                ),
                None => Err(dev_console_core::error::AppError::Validation(
                    "a project folder is required".into(),
                )),
            };
            match result {
                Ok(outcome) => {
                    if outcome.imported > 0 {
                        // The library window reloads its command list; nothing about the folder
                        // itself is logged.
                        let _ = deliver(
                            app,
                            &AppEvent::EntriesChanged(EntriesChanged {
                                kind: dev_console_core::models::Kind::Command,
                                id: String::new(),
                                revision: 0,
                                operation: "reloaded",
                                vault_generation: state.vault.generation(),
                            }),
                        );
                    }
                    let mut message = format!(
                        "imported {} commands, {} already saved",
                        outcome.imported, outcome.duplicates
                    );
                    for skipped in &outcome.skipped {
                        message.push_str(&format!("\nskipped: {skipped}"));
                    }
                    Reply {
                        ok: true,
                        code: EXIT_OK,
                        message,
                        vault: None,
                    }
                }
                Err(error) => Reply {
                    ok: false,
                    code: EXIT_ERROR,
                    message: error.to_string(),
                    vault: Some(state.vault.state()),
                },
            }
        }
        "vault.lock" => {
            // Order matters: secrets stop being readable first, then any app-owned copy in the
            // clipboard is cleared while it is still the app's value.
            match state.vault.lock() {
                Ok(()) => {
                    state.clipboard.clear_owned();
                    let vault = state.vault.state();
                    let _ = deliver(app, &AppEvent::VaultStateChanged(vault.clone()));
                    let _ = refresh_menu(app);
                    Reply {
                        ok: true,
                        code: code_for(&vault),
                        message: "vault manually locked; automatic unlock is disabled".into(),
                        vault: Some(vault),
                    }
                }
                Err(error) => Reply {
                    ok: false,
                    code: EXIT_ERROR,
                    message: error.to_string(),
                    vault: Some(state.vault.state()),
                },
            }
        }
        "vault.unlock" => match state.vault.unlock() {
            Ok(()) => {
                let vault = state.vault.state();
                let _ = deliver(app, &AppEvent::VaultStateChanged(vault.clone()));
                let _ = refresh_menu(app);
                Reply {
                    ok: vault.unlocked,
                    code: code_for(&vault),
                    message: if vault.unlocked {
                        "vault unlocked".into()
                    } else {
                        "vault is still locked".into()
                    },
                    vault: Some(vault),
                }
            }
            Err(error) => Reply {
                ok: false,
                code: EXIT_ERROR,
                message: error.to_string(),
                vault: Some(state.vault.state()),
            },
        },
        "vault.status" => {
            let vault = state.vault.state();
            Reply {
                ok: true,
                code: code_for(&vault),
                message: describe(&vault),
                vault: Some(vault),
            }
        }
        "window.finder" => Reply {
            ok: {
                app.toggle_finder(None);
                true
            },
            code: EXIT_OK,
            message: "finder toggled".into(),
            vault: None,
        },
        // For the live-session harness (`scripts/test-project-context.sh`): what the palette is
        // ranking by right now. A folder name and path the user is sitting in, never entry data.
        "finder.context" => Reply {
            ok: true,
            code: EXIT_OK,
            message: serde_json::json!({
                "enabled": state.settings.get().project_context_enabled,
                "visible": app.windows().is_some_and(|w| w.finder.is_visible()),
                "context": state.active_finder_context(),
            })
            .to_string(),
            vault: None,
        },
        "window.library" => Reply {
            ok: {
                app.perform(WindowCommand::ShowLibrary {
                    kind: dev_console_core::models::Kind::Command,
                    entry_id: None,
                });
                true
            },
            code: EXIT_OK,
            message: "library shown".into(),
            vault: None,
        },
        "app.quit" => {
            app.perform(WindowCommand::Quit);
            Reply {
                ok: true,
                code: EXIT_OK,
                message: "quit requested".into(),
                vault: None,
            }
        }
        other => Reply {
            ok: false,
            code: EXIT_ERROR,
            message: format!("unknown control command {other}"),
            vault: None,
        },
    }
}

pub fn describe(vault: &VaultState) -> String {
    if vault.unlocked {
        "unlocked".into()
    } else if vault.manual_lock {
        "locked (manual)".into()
    } else if !vault.vault_available {
        format!("unavailable: {}", vault.reason.clone().unwrap_or_default())
    } else {
        "locked".into()
    }
}

fn send(request: &Request) -> Option<Reply> {
    let path = socket_path();
    let mut stream = UnixStream::connect(&path).ok()?;
    stream.set_read_timeout(Some(REQUEST_TIMEOUT)).ok();
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
    stream
        .write_all(serde_json::to_vec(request).ok()?.as_slice())
        .ok()?;
    stream.write_all(b"\n").ok()?;
    stream.shutdown(std::net::Shutdown::Write).ok()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    serde_json::from_str(line.trim()).ok()
}

/// True when a resident instance answers on the control socket.
pub fn instance_running() -> bool {
    send(&Request {
        command: "vault.status".into(),
        ..Request::default()
    })
    .is_some()
}

/// CLI entry point. Returns the process exit code; output never contains secret data.
pub fn run(command: VaultCommand) -> AppResult<i32> {
    let name = match command {
        VaultCommand::Lock => "vault.lock",
        VaultCommand::Unlock => "vault.unlock",
        VaultCommand::Status => "vault.status",
    };
    if let Some(reply) = send(&Request {
        command: name.into(),
        ..Request::default()
    }) {
        if reply.ok {
            println!("{}", reply.message);
        } else {
            eprintln!("dev-console: {}", reply.message);
        }
        return Ok(if reply.ok {
            reply.code
        } else {
            reply.code.max(EXIT_ERROR)
        });
    }

    // No resident instance. Lock and status still work truthfully against the persistent
    // manual-lock flag; unlock cannot be completed because the authenticated flow needs the
    // running backend.
    match command {
        VaultCommand::Lock => {
            let flag = dev_console_core::paths::lock_flag_path()?;
            if let Some(parent) = flag.parent() {
                std::fs::create_dir_all(parent).ok();
            }
            let tmp = flag.with_extension("tmp");
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&tmp)
                .map_err(|e| AppError::Other(e.to_string()))?;
            file.write_all(b"locked\n")
                .map_err(|e| AppError::Other(e.to_string()))?;
            file.flush().map_err(|e| AppError::Other(e.to_string()))?;
            dev_console_core::paths::set_file_private(&tmp)?;
            std::fs::rename(&tmp, &flag).map_err(|e| AppError::Other(e.to_string()))?;
            println!("vault manually locked (no running instance; the flag persists until an authenticated unlock)");
            Ok(EXIT_NOT_RUNNING)
        }
        VaultCommand::Status => {
            let service = dev_console_core::vault::VaultService::new(
                dev_console_core::paths::vault_path()?,
                dev_console_core::paths::lock_flag_path()?,
                dev_console_core::vault::Credential::FromKeyring,
            );
            service.bootstrap();
            let vault = service.state();
            println!("{}", describe(&vault));
            Ok(if vault.manual_lock {
                EXIT_LOCKED
            } else {
                code_for(&vault)
            })
        }
        VaultCommand::Unlock => {
            let flag = dev_console_core::paths::lock_flag_path()?;
            if !flag.exists() {
                println!("vault is not manually locked (no running instance)");
                return Ok(EXIT_NOT_RUNNING);
            }
            eprintln!(
                "dev-console: no running instance to authenticate the unlock; start Dev Console \
                 and unlock from the tray or the library"
            );
            Ok(EXIT_NOT_RUNNING)
        }
    }
}

/// CLI entry point for `import bitwarden`. Needs the resident app, which owns the unlocked vault.
pub fn run_import(file: &str) -> AppResult<i32> {
    let path = std::fs::canonicalize(file)
        .map_err(|e| AppError::Validation(format!("cannot open {file}: {e}")))?;
    let Some(reply) = send(&Request {
        command: "import.bitwarden".into(),
        path: Some(path.to_string_lossy().into_owned()),
        ..Request::default()
    }) else {
        eprintln!("dev-console: no running instance; start Dev Console and unlock the vault first");
        return Ok(EXIT_NOT_RUNNING);
    };
    if reply.ok {
        println!("{}", reply.message);
        Ok(EXIT_OK)
    } else {
        eprintln!("dev-console: {}", reply.message);
        Ok(reply.code.max(EXIT_ERROR))
    }
}

/// The CLI's `import project <dir>` listing: one line per task, nothing imported.
fn describe_scan(scan: &dev_console_core::projects::ProjectScan) -> String {
    if scan.candidates.is_empty() {
        return format!(
            "{} defines no tasks Dev Console can import (looked for package.json, Makefile, \
             justfile and compose.yaml)",
            scan.dir
        );
    }
    let mut lines = vec![format!(
        "{} tasks in {} - nothing was imported:",
        scan.candidates.len(),
        scan.dir
    )];
    for candidate in &scan.candidates {
        lines.push(format!(
            "  {:<48} {}{}",
            candidate.name,
            candidate.command,
            if candidate.already_imported {
                "  [already saved]"
            } else {
                ""
            }
        ));
    }
    lines.push(format!(
        "import them all with: dev-console import project {} --all",
        scan.dir
    ));
    lines.join("\n")
}

/// CLI entry point for `import project <dir>` and `import project <dir> --all`. Like the
/// Bitwarden import it needs the resident app, which owns the database the "already saved"
/// comparison is made against.
pub fn run_project(dir: &str, all: bool) -> AppResult<i32> {
    let path = std::fs::canonicalize(dir)
        .map_err(|e| AppError::Validation(format!("cannot open {dir}: {e}")))?;
    let Some(reply) = send(&Request {
        command: if all {
            "project.import".into()
        } else {
            "project.scan".into()
        },
        path: Some(path.to_string_lossy().into_owned()),
        all,
        ..Request::default()
    }) else {
        eprintln!(
            "dev-console: no running instance; the folder is read against the library, so start \
             Dev Console first"
        );
        return Ok(EXIT_NOT_RUNNING);
    };
    if reply.ok {
        println!("{}", reply.message);
        Ok(EXIT_OK)
    } else {
        eprintln!("dev-console: {}", reply.message);
        Ok(reply.code.max(EXIT_ERROR))
    }
}

fn deliver(hub: &Hub, event: &AppEvent) -> AppResult<()> {
    hub.deliver(event.clone());
    Ok(())
}
fn refresh_menu(hub: &Hub) -> AppResult<()> {
    if let Some(refresh) = hub.windows().and_then(|w| w.tray.as_ref()) {
        refresh();
    }
    Ok(())
}

/// `dev-console cliproxy set-management-key` and `dev-console cliproxy status`. The key is read
/// from stdin, so it never appears in process arguments or shell history, and is never printed.
pub fn run_cliproxy(command: CliproxyCommand) -> AppResult<i32> {
    use dev_console_core::{cliproxy, keyring};
    if command == CliproxyCommand::SetManagementKey {
        let mut key = String::new();
        std::io::stdin()
            .read_line(&mut key)
            .map_err(|e| AppError::Validation(format!("cannot read the key from stdin: {e}")))?;
        let key = key.trim();
        if key.is_empty() {
            return Err(AppError::Validation(
                "pipe the proxy's management key on stdin".into(),
            ));
        }
        keyring::write_secret(keyring::CLIPROXY_MANAGEMENT_ACCOUNT, key)
            .map_err(AppError::VaultUnavailable)?;
        println!("Stored the proxy management key in the system keyring.");
    }
    let management = cliproxy::check_proxy_management();
    match &management {
        Ok(accounts) if accounts.len() == 1 => {
            println!("Proxy management: ready ({} is listed)", accounts[0]);
        }
        Ok(accounts) => {
            println!(
                "Proxy management: ready ({} accounts listed: {})",
                accounts.len(),
                accounts.join(", ")
            );
        }
        Err(error) => println!("Proxy management: {error}"),
    }
    let limits = cliproxy::cliproxy_limits();
    if let Some(error) = &limits.limits_error {
        println!("Reset credits: {error}");
    } else if limits.accounts.is_empty() {
        println!("Reset credits: Codex reports no accounts");
    } else {
        for entry in &limits.accounts {
            let label = entry
                .account
                .email
                .as_deref()
                .or(entry.account.id.as_deref())
                .unwrap_or("unknown");
            match (&entry.limits, &entry.limits_error) {
                (Some(limits), _) => match &limits.reset_credits {
                    Some(credits) => println!(
                        "Reset credits ({label}): {} banked{}",
                        credits.available_count,
                        credits
                            .next_expires_at
                            .as_deref()
                            .map(|at| format!(", next expires {at}"))
                            .unwrap_or_default()
                    ),
                    None => println!("Reset credits ({label}): the credit list could not be read"),
                },
                (None, Some(error)) => println!("Reset credits ({label}): {error}"),
                (None, None) => println!("Reset credits ({label}): Codex reports no limits"),
            }
        }
    }
    Ok(if management.is_ok() { 0 } else { 1 })
}

fn mcp_vault() -> AppResult<dev_console_core::vault::VaultService> {
    let vault = dev_console_core::vault::VaultService::new(
        dev_console_core::paths::vault_path()?,
        dev_console_core::paths::lock_flag_path()?,
        dev_console_core::vault::Credential::FromKeyring,
    );
    vault.bootstrap();
    Ok(vault)
}

/// `dev-console mcp list` and `dev-console mcp sync [--dry-run] [--target …]`.
///
/// The list and the dry run read local files only. A real sync opens the vault (when a definition
/// binds a secret) and writes each target config; nothing it prints contains a secret value.
pub fn run_mcp(command: McpCommand) -> AppResult<i32> {
    use dev_console_core::mcp::{self, McpStore, Target};
    let store = McpStore::default_path()?;
    let servers = store.load()?;
    match command {
        McpCommand::Run(name) => {
            use std::os::unix::process::CommandExt;
            let server = servers
                .iter()
                .find(|server| server.name == name && server.enabled)
                .ok_or_else(|| AppError::Validation("MCP server is missing or disabled".into()))?;
            mcp::validate(server)?;
            let vault = mcp_vault()?;
            let env = mcp::resolved_env(server, &|name| mcp::vault_secret(&vault, name))?;
            // Preserve the client's stdin/stdout for MCP. Never pass a secret as an argument.
            let error = std::process::Command::new(&server.command)
                .args(&server.args)
                .envs(env)
                .exec();
            Err(AppError::Execution(format!(
                "Could not start MCP server: {error}"
            )))
        }
        McpCommand::List => {
            if servers.is_empty() {
                println!(
                    "No MCP servers kept yet. Add them in Dev Console -> Settings -> MCP servers."
                );
                return Ok(EXIT_OK);
            }
            for server in &servers {
                let args = if server.args.is_empty() {
                    String::new()
                } else {
                    format!(" {}", server.args.join(" "))
                };
                let vault = if server.secret_env.is_empty() {
                    String::new()
                } else {
                    format!(
                        "  vault: {}",
                        server
                            .secret_env
                            .iter()
                            .map(|(variable, secret)| format!("{variable}={secret}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                println!(
                    "{:<20} {:<8} {}{}{}",
                    server.name,
                    if server.enabled {
                        "enabled"
                    } else {
                        "disabled"
                    },
                    server.command,
                    args,
                    vault
                );
            }
            Ok(EXIT_OK)
        }
        McpCommand::Sync { dry_run, target } => {
            let targets: Vec<Target> = match target {
                Some(target) => vec![target],
                None => Target::ALL.to_vec(),
            };
            if dry_run {
                for target in targets {
                    let preview = mcp::preview(target, &servers)?;
                    println!("{} ({})", preview.target.label(), preview.path.display());
                    if preview.block.trim().is_empty() {
                        println!("  nothing to write: no server is enabled");
                    } else {
                        for line in preview.block.lines() {
                            println!("  {line}");
                        }
                    }
                    if !preview.kept.is_empty() {
                        println!("  kept as they are: {}", preview.kept.join(", "));
                    }
                }
                return Ok(EXIT_OK);
            }
            // Bound secrets are resolved from the same vault the app uses. A locked vault only
            // matters when a definition actually binds one.
            let vault = mcp_vault()?;
            let mut failed = false;
            for target in targets {
                match mcp::sync(target, &servers, &|name| mcp::vault_secret(&vault, name)) {
                    Ok(outcome) if !outcome.changed => println!(
                        "{}: already up to date ({})",
                        outcome.target.label(),
                        outcome.path.display()
                    ),
                    Ok(outcome) => {
                        let backup = outcome
                            .backup
                            .as_ref()
                            .map(|backup| format!("; backup {}", backup.display()))
                            .unwrap_or_default();
                        println!(
                            "{}: wrote {} {} to {}{backup}",
                            outcome.target.label(),
                            outcome.synced.len(),
                            if outcome.synced.len() == 1 {
                                "server"
                            } else {
                                "servers"
                            },
                            outcome.path.display()
                        );
                    }
                    Err(error) => {
                        eprintln!("dev-console: {}: {error}", target.label());
                        failed = true;
                    }
                }
            }
            Ok(if failed { EXIT_ERROR } else { EXIT_OK })
        }
    }
}
