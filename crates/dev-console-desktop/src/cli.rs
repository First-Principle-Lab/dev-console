#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum VaultCommand {
    Lock,
    Unlock,
    Status,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum CliproxyCommand {
    SetManagementKey,
    Status,
}

/// `dev-console mcp list` and `dev-console mcp sync`. A target is one of the tools the sync
/// knows; without one, every tool is synced.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum McpCommand {
    Run(String),
    List,
    Sync {
        dry_run: bool,
        target: Option<dev_console_core::mcp::Target>,
    },
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Intent {
    /// `dev-console` / `dev-console --library`
    Library,
    /// `dev-console --background`
    Background,
    /// `dev-console --finder`
    Finder,
    Vault(VaultCommand),
    Cliproxy(CliproxyCommand),
    Mcp(McpCommand),
    /// `dev-console import bitwarden <file>`
    ImportBitwarden(String),
    /// `dev-console import project <dir>`: list what the folder defines, save nothing.
    ScanProject {
        dir: String,
    },
    /// `dev-console import project <dir> --all`: save everything the folder defines.
    ImportProject {
        dir: String,
    },
    HistorySetup,
    Help,
    Version,
}

pub const USAGE: &str = "\
dev-console — local commands and secrets console

Usage:
  dev-console                  open the library window
  dev-console --library        open the library window
  dev-console --background     start resident in the tray without a window
  dev-console --finder         toggle the search finder
  dev-console vault lock       manually lock the vault (persists until authenticated unlock)
  dev-console vault unlock     unlock with system authentication
  dev-console vault status     print vault state (never prints secret data)
  dev-console import bitwarden <file>
                               import a plain Bitwarden JSON export as secrets
  dev-console import project <dir>
                               list the runnable tasks a project folder defines (package.json,
                               Makefile, justfile, compose.yaml) and import nothing
  dev-console import project <dir> --all
                               import every task that folder defines
  dev-console history setup    enable project-aware tracking for new zsh terminals
  dev-console cliproxy set-management-key
                               store CLIProxyAPI's management key (read from stdin) in the
                               keyring, so a reset credit also clears the proxy's cooldown
  dev-console cliproxy status  check the management key and the account's reset credits
  dev-console mcp run <name>   launch an enabled server with its vault bindings
  dev-console mcp list         list the MCP server definitions kept for the agent tools
  dev-console mcp sync [--dry-run] [--target claude|opencode|codex]
                               write the enabled MCP servers into each tool's config; --dry-run
                               prints the masked change instead of writing
  dev-console --version
  dev-console --help
";

pub fn parse<I, S>(args: I) -> Intent
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        return Intent::Library;
    };
    let first = first.as_ref();
    match first {
        "--help" | "-h" => Intent::Help,
        "--version" | "-V" => Intent::Version,
        "--library" => Intent::Library,
        "--background" => Intent::Background,
        "--finder" | "-f" => Intent::Finder,
        "history" if iter.next().is_some_and(|s| s.as_ref() == "setup") => Intent::HistorySetup,
        "vault" => {
            let second = iter
                .next()
                .map(|s| s.as_ref().to_string())
                .unwrap_or_default();
            match second.as_str() {
                "lock" => Intent::Vault(VaultCommand::Lock),
                "unlock" => Intent::Vault(VaultCommand::Unlock),
                "status" | "" => Intent::Vault(VaultCommand::Status),
                _ => Intent::Help,
            }
        }
        "cliproxy" => match iter.next().as_ref().map(|s| s.as_ref()) {
            Some("set-management-key") => Intent::Cliproxy(CliproxyCommand::SetManagementKey),
            Some("status") | None => Intent::Cliproxy(CliproxyCommand::Status),
            _ => Intent::Help,
        },
        "mcp" => parse_mcp(iter),
        "import" => {
            let kind = iter.next().map(|s| s.as_ref().to_string());
            match kind.as_deref() {
                Some("bitwarden") => match iter.next() {
                    Some(file) => Intent::ImportBitwarden(file.as_ref().to_string()),
                    None => Intent::Help,
                },
                Some("project") => parse_project(iter),
                _ => Intent::Help,
            }
        }
        // Unknown flags must never be interpreted as "run something".
        _ => Intent::Help,
    }
}

/// `mcp` arguments: `list`, or `sync` with an optional dry run and target.
fn parse_mcp<I, S>(mut iter: I) -> Intent
where
    I: Iterator<Item = S>,
    S: AsRef<str>,
{
    let Some(first) = iter.next() else {
        return Intent::Mcp(McpCommand::List);
    };
    let first = first.as_ref().to_string();
    let rest: Vec<String> = iter.map(|arg| arg.as_ref().to_string()).collect();
    match first.as_str() {
        "list" if rest.is_empty() => Intent::Mcp(McpCommand::List),
        "run" if rest.len() == 1 => Intent::Mcp(McpCommand::Run(rest[0].clone())),
        "sync" => {
            let mut dry_run = false;
            let mut target = None;
            let mut index = 0;
            while let Some(arg) = rest.get(index) {
                match arg.as_str() {
                    "--dry-run" => dry_run = true,
                    "--target" => {
                        index += 1;
                        let Some(id) = rest.get(index) else {
                            return Intent::Help;
                        };
                        match dev_console_core::mcp::Target::from_id(id) {
                            Some(parsed) => target = Some(parsed),
                            None => return Intent::Help,
                        }
                    }
                    other => match other.strip_prefix("--target=") {
                        Some(id) => match dev_console_core::mcp::Target::from_id(id) {
                            Some(parsed) => target = Some(parsed),
                            None => return Intent::Help,
                        },
                        None => return Intent::Help,
                    },
                }
                index += 1;
            }
            Intent::Mcp(McpCommand::Sync { dry_run, target })
        }
        _ => Intent::Help,
    }
}

/// `import project` arguments, in either order: one folder, and an optional `--all`.
fn parse_project<I, S>(iter: I) -> Intent
where
    I: Iterator<Item = S>,
    S: AsRef<str>,
{
    let mut dir: Option<String> = None;
    let mut all = false;
    for arg in iter {
        let arg = arg.as_ref();
        if arg == "--all" {
            all = true;
        } else if arg.starts_with('-') || dir.as_deref().is_some_and(|d| !d.is_empty()) {
            // An unknown flag, or a second folder: this is not an invocation this version
            // understands, so show the usage rather than guess which part was meant.
            return Intent::Help;
        } else {
            dir = Some(arg.to_string());
        }
    }
    // Without a folder the request is ambiguous — it looks like "scan where I am standing" — and
    // `.` is one character to type, so this is refused rather than defaulted.
    match dir.filter(|d| !d.trim().is_empty()) {
        Some(dir) if all => Intent::ImportProject { dir },
        Some(dir) => Intent::ScanProject { dir },
        None => Intent::Help,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_documented_invocation() {
        assert_eq!(parse(Vec::<String>::new()), Intent::Library);
        assert_eq!(parse(["--library"]), Intent::Library);
        assert_eq!(parse(["--background"]), Intent::Background);
        assert_eq!(parse(["--finder"]), Intent::Finder);
        assert_eq!(parse(["vault", "lock"]), Intent::Vault(VaultCommand::Lock));
        assert_eq!(
            parse(["vault", "unlock"]),
            Intent::Vault(VaultCommand::Unlock)
        );
        assert_eq!(
            parse(["vault", "status"]),
            Intent::Vault(VaultCommand::Status)
        );
        assert_eq!(parse(["--version"]), Intent::Version);
        assert_eq!(parse(["--nope"]), Intent::Help);
        assert_eq!(parse(["vault", "nuke"]), Intent::Help);
        assert_eq!(
            parse(["cliproxy", "set-management-key"]),
            Intent::Cliproxy(CliproxyCommand::SetManagementKey)
        );
        assert_eq!(
            parse(["cliproxy", "status"]),
            Intent::Cliproxy(CliproxyCommand::Status)
        );
        // The key is never an argument.
        assert_eq!(parse(["cliproxy", "set-management-key-now"]), Intent::Help);
    }

    #[test]
    fn parses_the_mcp_subcommands() {
        use dev_console_core::mcp::Target;
        assert_eq!(parse(["mcp"]), Intent::Mcp(McpCommand::List));
        assert_eq!(parse(["mcp", "list"]), Intent::Mcp(McpCommand::List));
        assert_eq!(parse(["mcp", "list", "extra"]), Intent::Help);
        assert_eq!(
            parse(["mcp", "sync"]),
            Intent::Mcp(McpCommand::Sync {
                dry_run: false,
                target: None
            })
        );
        assert_eq!(
            parse(["mcp", "sync", "--dry-run"]),
            Intent::Mcp(McpCommand::Sync {
                dry_run: true,
                target: None
            })
        );
        assert_eq!(
            parse(["mcp", "sync", "--target", "codex"]),
            Intent::Mcp(McpCommand::Sync {
                dry_run: false,
                target: Some(Target::Codex)
            })
        );
        assert_eq!(
            parse(["mcp", "sync", "--target=opencode", "--dry-run"]),
            Intent::Mcp(McpCommand::Sync {
                dry_run: true,
                target: Some(Target::OpenCode)
            })
        );
        for bad in [
            vec!["mcp", "sync", "--target", "other"],
            vec!["mcp", "sync", "--target"],
            vec!["mcp", "sync", "--nope"],
            vec!["mcp", "sync", "--target=claude", "extra"],
            vec!["mcp", "import"],
        ] {
            assert_eq!(parse(bad.clone()), Intent::Help, "{bad:?}");
        }
    }

    #[test]
    fn parses_the_import_subcommands() {
        assert_eq!(
            parse(["import", "bitwarden", "/tmp/export.json"]),
            Intent::ImportBitwarden("/tmp/export.json".into())
        );
        assert_eq!(
            parse(["import", "project", "~/src/api"]),
            Intent::ScanProject {
                dir: "~/src/api".into()
            }
        );
        assert_eq!(
            parse(["import", "project", ".", "--all"]),
            Intent::ImportProject { dir: ".".into() }
        );
        // The flag may come first; it is the same request either way.
        assert_eq!(
            parse(["import", "project", "--all", "/srv/app"]),
            Intent::ImportProject {
                dir: "/srv/app".into()
            }
        );
    }

    #[test]
    fn an_import_without_its_argument_is_the_usage() {
        assert_eq!(parse(["import"]), Intent::Help);
        assert_eq!(parse(["import", "bitwarden"]), Intent::Help);
        assert_eq!(parse(["import", "svn", "/tmp"]), Intent::Help);
        // `project` with no folder is not a licence to scan the current directory.
        assert_eq!(parse(["import", "project"]), Intent::Help);
        assert_eq!(parse(["import", "project", ""]), Intent::Help);
        assert_eq!(parse(["import", "project", "  ", "--all"]), Intent::Help);
        assert_eq!(parse(["import", "project", "a", "b"]), Intent::Help);
        assert_eq!(parse(["import", "project", "--all"]), Intent::Help);
        assert_eq!(parse(["import", "project", "--everything"]), Intent::Help);
    }
}
