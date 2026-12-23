//! The live port and process radar: which local TCP ports are listening, which process owns each
//! one, and which project that process is running from.
//!
//! Everything here reads the kernel's own tables - `/proc/net/tcp`, `/proc/net/tcp6` and the
//! process's `/proc/<pid>` entries - so no root privilege and no external tool (`ss`, `lsof`) is
//! needed. Reading `/proc` is not a security boundary: a socket's process may belong to another user
//! and its directory may be unreadable, so every process field is optional and the port itself is
//! still reported. That is the graceful degradation, not an error.
//!
//! The parsers are pure and the scanner takes the `/proc` root as an argument. Unit tests build a
//! synthetic `/proc` in a temporary directory and never inspect or signal a real host process.
//!
//! Project attribution has two rules, in order: the longest saved command working directory that
//! contains the process's `cwd`, then the nearest ancestor holding `.git`. Both are read-only path
//! checks, and the name is the folder's own name, matching how [`crate::context`] names a project.

use std::collections::HashMap;
use std::fs;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{AppError, AppResult};

/// One listening TCP socket with whatever is known about its owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListeningPort {
    pub port: u16,
    /// The bind address exactly as the socket holds it (`127.0.0.1`, `0.0.0.0`, `::1`).
    pub address: String,
    pub pid: Option<u32>,
    pub process_name: Option<String>,
    pub command_line: Option<String>,
    pub cwd: Option<String>,
    /// The saved project the working directory belongs to, when one can be named.
    pub project: Option<String>,
    /// The address a browser can open on this machine.
    pub url: String,
}

/// A listening socket as it appears in `/proc/net/tcp` or `/proc/net/tcp6`, before it is matched to
/// a process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Socket {
    pub address: String,
    pub port: u16,
    pub inode: u64,
}

/// What the Finder may ask for: `:3000` is a port prefix, `port <text>` searches the process,
/// project and working directory, and anything else is not a port query at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortQuery {
    Port(String),
    Text(String),
}

/// The query a palette typed, or `None` when the text is an ordinary search.
pub fn port_query(raw: &str) -> Option<PortQuery> {
    let trimmed = raw.trim();
    if let Some(digits) = trimmed.strip_prefix(':') {
        return (!digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()))
            .then(|| PortQuery::Port(digits.to_string()));
    }
    let mut words = trimmed.splitn(2, char::is_whitespace);
    let first = words.next()?;
    first
        .eq_ignore_ascii_case("port")
        .then(|| PortQuery::Text(words.next().unwrap_or_default().trim().to_ascii_lowercase()))
}

/// The ports a Finder query names, in the same deterministic order the inspector uses.
pub fn search_ports(ports: &[ListeningPort], raw: &str) -> Vec<ListeningPort> {
    let Some(query) = port_query(raw) else {
        return Vec::new();
    };
    let mut matched: Vec<ListeningPort> = ports
        .iter()
        .filter(|port| matches(&query, port))
        .cloned()
        .collect();
    matched.sort_by_key(|port| port.port);
    matched
}

/// The inspector's filter: empty means every port, `:3000` and `port <text>` keep their palette
/// meaning, and any other word is matched against the same fields as `port <text>`.
pub fn filter_ports(ports: &[ListeningPort], raw: &str) -> Vec<ListeningPort> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        let mut all = ports.to_vec();
        all.sort_by_key(|port| port.port);
        return all;
    }
    let query =
        port_query(trimmed).unwrap_or_else(|| PortQuery::Text(trimmed.to_ascii_lowercase()));
    let mut matched: Vec<ListeningPort> = ports
        .iter()
        .filter(|port| matches(&query, port))
        .cloned()
        .collect();
    matched.sort_by_key(|port| port.port);
    matched
}

fn matches(query: &PortQuery, port: &ListeningPort) -> bool {
    match query {
        PortQuery::Port(digits) => port.port.to_string().starts_with(digits),
        PortQuery::Text(text) if text.is_empty() => true,
        PortQuery::Text(text) => [
            Some(port.port.to_string()),
            Some(port.address.clone()),
            port.process_name.clone(),
            port.command_line.clone(),
            port.cwd.clone(),
            port.project.clone(),
        ]
        .into_iter()
        .flatten()
        .any(|value| value.to_ascii_lowercase().contains(text)),
    }
}

/// Parse a `/proc/net/tcp` or `/proc/net/tcp6` table.
///
/// Only established-listener rows (`st` = `0A`) become sockets; the rest are connections or
/// closed entries and have no port to offer. A malformed line is skipped, exactly as an unreadable
/// `/proc/<pid>` is: one odd row must not hide the ports around it.
pub fn parse_tcp_table(contents: &str) -> Vec<Socket> {
    contents.lines().filter_map(parse_tcp_line).collect()
}

fn parse_tcp_line(line: &str) -> Option<Socket> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields.len() < 10 || fields[3] != "0A" {
        return None;
    }
    let (address, port) = parse_local_address(fields[1])?;
    let inode = fields[9].parse::<u64>().ok()?;
    Some(Socket {
        address,
        port,
        inode,
    })
}

/// `/proc/net/tcp*` writes each address as four (IPv4) or sixteen (IPv6) bytes in host order, one
/// 32-bit little-endian word at a time, followed by the port in host-order hex.
fn parse_local_address(field: &str) -> Option<(String, u16)> {
    let (address, port) = field.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let address = match address.len() {
        8 => {
            let word = u32::from_str_radix(address, 16).ok()?;
            Ipv4Addr::from(word.to_le_bytes()).to_string()
        }
        32 => {
            let mut bytes = [0u8; 16];
            for (index, chunk) in address.as_bytes().chunks(8).enumerate() {
                let word = u32::from_str_radix(std::str::from_utf8(chunk).ok()?, 16).ok()?;
                bytes[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
            }
            Ipv6Addr::from(bytes).to_string()
        }
        _ => return None,
    };
    Some((address, port))
}

/// Every listening TCP port on this machine, attributed to a process and a project where possible.
///
/// `known_dirs` is the saved commands' working directories, the first half of project matching.
pub fn listening_ports(known_dirs: &[String]) -> AppResult<Vec<ListeningPort>> {
    scan_proc(Path::new("/proc"), known_dirs)
}

/// [`listening_ports`] over an arbitrary `/proc` root. The tests pass a synthetic tree.
pub fn scan_proc(proc_root: &Path, known_dirs: &[String]) -> AppResult<Vec<ListeningPort>> {
    let mut sockets = Vec::new();
    let mut read_any = false;
    for table in ["tcp", "tcp6"] {
        match fs::read_to_string(proc_root.join("net").join(table)) {
            Ok(contents) => {
                read_any = true;
                sockets.extend(parse_tcp_table(&contents));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(AppError::Other(format!(
                    "could not read /proc/net/{table}: {error}"
                )))
            }
        }
    }
    if !read_any {
        return Err(AppError::Other(
            "this kernel exposes no readable TCP tables".into(),
        ));
    }

    let owners = socket_owners(proc_root);
    let mut ports: Vec<ListeningPort> = sockets
        .into_iter()
        .map(|socket| {
            let pid = owners.get(&socket.inode).copied();
            let (process_name, command_line, cwd) = match pid {
                Some(pid) => process_details(proc_root, pid),
                None => (None, None, None),
            };
            let project = cwd
                .as_deref()
                .and_then(|cwd| project_for_cwd(cwd, known_dirs));
            let host = match socket.address.as_str() {
                "0.0.0.0" => "127.0.0.1".to_owned(),
                "::" => "[::1]".to_owned(),
                addr if addr.contains(':') => format!("[{addr}]"),
                addr => addr.to_owned(),
            };
            ListeningPort {
                port: socket.port,
                address: socket.address,
                pid,
                process_name,
                command_line,
                cwd,
                project,
                url: format!("http://{host}:{}", socket.port),
            }
        })
        .collect();
    ports.sort_by(|left, right| {
        left.port
            .cmp(&right.port)
            .then_with(|| left.address.cmp(&right.address))
            .then_with(|| left.pid.unwrap_or(0).cmp(&right.pid.unwrap_or(0)))
    });
    Ok(ports)
}

/// Which PID holds each socket inode. `/proc/<pid>/fd` is readable only for this user's processes;
/// another user's directory fails here and is skipped, leaving the port itself in the list.
fn socket_owners(proc_root: &Path) -> HashMap<u64, u32> {
    let mut owners = HashMap::new();
    let Ok(entries) = fs::read_dir(proc_root) else {
        return owners;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(fds) = fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(target) = fs::read_link(fd.path()) else {
                continue;
            };
            let Some(inode) = target
                .to_str()
                .and_then(|target| target.strip_prefix("socket:["))
                .and_then(|target| target.strip_suffix(']'))
                .and_then(|inode| inode.parse::<u64>().ok())
            else {
                continue;
            };
            // A forked worker inherits its parent's socket, so one inode can appear in several
            // processes. The lowest PID is the parent in practice, and it keeps the list stable
            // across scans instead of depending on directory order.
            match owners.get(&inode) {
                Some(owner) if *owner <= pid => {}
                _ => {
                    owners.insert(inode, pid);
                }
            }
        }
    }
    owners
}

fn process_details(proc_root: &Path, pid: u32) -> (Option<String>, Option<String>, Option<String>) {
    let directory = proc_root.join(pid.to_string());
    let name = fs::read_to_string(directory.join("comm"))
        .ok()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty());
    let command_line = fs::read(directory.join("cmdline"))
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).replace('\0', " "))
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty());
    let cwd = fs::read_link(directory.join("cwd"))
        .ok()
        .map(|cwd| cwd.to_string_lossy().into_owned());
    (name, command_line, cwd)
}

/// The saved project a working directory belongs to: the longest saved command directory that
/// contains it, else the nearest ancestor holding `.git`.
pub fn project_for_cwd(cwd: &str, known_dirs: &[String]) -> Option<String> {
    let cwd = Path::new(cwd);
    let matched = known_dirs
        .iter()
        .filter(|known| !known.trim().is_empty())
        .filter_map(|known| {
            let path = crate::execution::expand_working_directory(known)
                .ok()
                .flatten()
                .unwrap_or_else(|| PathBuf::from(known));
            cwd.starts_with(&path).then(|| {
                let name = path.file_name()?.to_string_lossy().into_owned();
                (!name.is_empty()).then_some((path.components().count(), name))
            })?
        })
        .max_by_key(|(depth, _)| *depth);
    matched.map(|(_, name)| name).or_else(|| git_root_name(cwd))
}

fn git_root_name(cwd: &Path) -> Option<String> {
    let mut current = Some(cwd);
    while let Some(directory) = current {
        if directory.join(".git").exists() {
            return directory
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .filter(|name| !name.is_empty());
        }
        current = directory.parent();
    }
    None
}

/// How long the stopped processes have to exit after SIGTERM before SIGKILL ends them.
const STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Pin the process before rechecking the listener. A stale confirmation must never signal
/// a new process that inherited the PID while the dialog was open.
pub fn stop_listener(target: &ListeningPort) -> AppResult<()> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let pid = target.pid.unwrap_or_default();
    validate_pid(pid)?;
    // SAFETY: pidfd_open takes two scalars and returns a new descriptor on success.
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if raw < 0 {
        return Err(AppError::Other(format!(
            "Cannot open PID {pid}: {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: this function is the sole owner of the successful pidfd_open result.
    let fd = unsafe { OwnedFd::from_raw_fd(raw as i32) };
    if !listening_ports(&[])?.iter().any(|port| {
        port.pid == target.pid
            && port.port == target.port
            && port.address == target.address
            && port.process_name == target.process_name
            && port.cwd == target.cwd
    }) {
        return Err(AppError::Validation(
            "The listener changed. Refresh Ports and try again.".into(),
        ));
    }
    // The listener and its own tree are read before the first signal: a worker that exits at once
    // hands its children to init, and they would no longer be reachable from the row's PID.
    let proc_root = Path::new("/proc");
    let targets = stop_targets(proc_root, pid);
    for target in targets.iter().filter(|target| **target != pid) {
        validate_pid(*target)?;
    }
    // SAFETY: the descriptor remains open and the optional siginfo is null.
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            libc::SIGTERM,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if result < 0 {
        return Err(AppError::Other(format!(
            "Could not stop PID {pid}: {}",
            std::io::Error::last_os_error()
        )));
    }

    // A worker under a launcher (`uv run`, `npm run dev`) owns the socket and its children inherit
    // it, so the row would come back while any of them is left listening.
    for target in targets.iter().filter(|target| **target != pid) {
        signal(*target, libc::SIGTERM);
    }

    // SIGTERM is a request. Nothing this stop named may still be listening when it returns.
    let deadline = std::time::Instant::now() + STOP_GRACE;
    while std::time::Instant::now() < deadline && targets.iter().any(|pid| running(proc_root, *pid))
    {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    for survivor in targets.iter().filter(|pid| running(proc_root, **pid)) {
        signal(*survivor, libc::SIGKILL);
    }
    Ok(())
}

/// The process a stop ends and every process it started, from the parent links in `/proc` now.
///
/// A listener is often a worker under a launcher, and a worker's own children inherit its socket.
/// Stopping only the row's PID leaves those alive, and the launcher can then serve the port again
/// so the row looks like it came back. The listener's parent is deliberately not included: that is
/// the shell the reader is typing in.
pub fn stop_targets(proc_root: &Path, pid: u32) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let Ok(entries) = fs::read_dir(proc_root) else {
        return vec![pid];
    };
    for entry in entries.flatten() {
        let Some(child) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if let Some(parent) = parent_pid(proc_root, child) {
            children.entry(parent).or_default().push(child);
        }
    }
    let mut targets = vec![pid];
    let mut seen: std::collections::HashSet<u32> = [pid].into_iter().collect();
    let mut next = 0;
    while next < targets.len() {
        if let Some(kids) = children.get(&targets[next]) {
            for kid in kids {
                if seen.insert(*kid) {
                    targets.push(*kid);
                }
            }
        }
        next += 1;
    }
    targets
}

/// The parent PID from `/proc/<pid>/stat`, whose second field is the executable name in parentheses.
fn parent_pid(proc_root: &Path, pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// Whether the process is still running. A zombie has exited and only its exit status is left, so
/// it counts as gone.
fn running(proc_root: &Path, pid: u32) -> bool {
    let Ok(stat) = fs::read_to_string(proc_root.join(pid.to_string()).join("stat")) else {
        return false;
    };
    stat.rsplit_once(')')
        .and_then(|(_, fields)| fields.split_whitespace().next())
        .is_some_and(|state| state != "Z")
}

/// Send one signal, ignoring the processes that exited on their own while the tree was stopped.
fn signal(pid: u32, signal: libc::c_int) {
    // SAFETY: kill takes plain scalars; a process that is already gone is the expected race here.
    unsafe {
        libc::kill(pid as libc::c_int, signal);
    }
}

fn validate_pid(pid: u32) -> AppResult<()> {
    if pid <= 1 || pid > i32::MAX as u32 {
        return Err(AppError::Validation(
            "refusing to signal an invalid PID or PID 1".into(),
        ));
    }
    if pid == std::process::id() {
        return Err(AppError::Validation(
            "refusing to signal Dev Console itself".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn socket(address: &str, port: u16, inode: u64) -> Socket {
        Socket {
            address: address.into(),
            port,
            inode,
        }
    }

    /// One table row with the kernel's field order. The trailing connection fields are present so
    /// the inode really is the tenth field, as it is in `/proc`.
    fn row(local: &str, state: &str, inode: u64) -> String {
        format!(
            "   0: {local} 00000000:0000 {state} 00000000:00000000 00:00000000 00000000  1000        0 {inode} 1 0 100 0 0 10 0"
        )
    }

    fn write(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent");
        }
        fs::write(path, contents).expect("fixture file");
    }

    #[test]
    fn ipv4_listener_rows_are_little_endian_and_connections_are_ignored() {
        let table = [
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode",
            &row("0100007F:0BB8", "0A", 101),
            &row("00000000:0016", "0A", 102),
            &row("0100007F:0BB8", "01", 103),
        ]
        .join("\n");
        assert_eq!(
            parse_tcp_table(&table),
            [socket("127.0.0.1", 3000, 101), socket("0.0.0.0", 22, 102),]
        );
    }

    #[test]
    fn ipv6_listener_rows_are_read_one_little_endian_word_at_a_time() {
        // ::1 = 00000000 00000000 00000000 01000000, port 8080 = 1F90.
        let table = row("00000000000000000000000001000000:1F90", "0A", 201);
        assert_eq!(parse_tcp_table(&table), [socket("::1", 8080, 201)]);
    }

    #[test]
    fn malformed_rows_are_skipped_rather_than_hiding_their_neighbours() {
        let table = [
            "not a row at all",
            " 0: :0A 0 0",
            &row("0100007F:1F90", "0A", 301),
            &row("0100007F:2328", "0A", 0).replace("0100007F", "0100007"),
        ]
        .join("\n");
        assert_eq!(parse_tcp_table(&table), [socket("127.0.0.1", 8080, 301)]);
    }

    #[test]
    fn scan_maps_inodes_to_processes_and_reports_unowned_ports_too() {
        let root = tempfile::tempdir().expect("proc root");
        write(
            &root.path().join("net/tcp"),
            &[
                row("0100007F:0BB8", "0A", 1001),
                row("00000000:1538", "0A", 1002),
            ]
            .join("\n"),
        );
        // A pid whose fd we can read: node holding 127.0.0.1:3000.
        let project = root.path().join("src/web-app");
        fs::create_dir_all(&project).expect("project");
        let pid = root.path().join("4242");
        write(&pid.join("comm"), "node\n");
        write(
            &pid.join("cmdline"),
            "node\u{0}server.js\u{0}--port\u{0}3000\u{0}",
        );
        fs::create_dir_all(pid.join("fd")).expect("fd");
        symlink("socket:[1001]", pid.join("fd/7")).expect("socket link");
        symlink(&project, pid.join("cwd")).expect("cwd link");

        // A pid that holds the other port but whose name cannot be read: the port is still listed.
        let other = root.path().join("5252");
        fs::create_dir_all(other.join("fd")).expect("fd");
        symlink("socket:[1002]", other.join("fd/3")).expect("socket link");

        let ports = scan_proc(
            root.path(),
            &[root
                .path()
                .join("src/web-app")
                .to_string_lossy()
                .into_owned()],
        )
        .expect("scan");

        assert_eq!(ports.len(), 2);
        assert_eq!(ports[0].port, 3000);
        assert_eq!(ports[0].address, "127.0.0.1");
        assert_eq!(ports[0].pid, Some(4242));
        assert_eq!(ports[0].process_name.as_deref(), Some("node"));
        assert_eq!(
            ports[0].command_line.as_deref(),
            Some("node server.js --port 3000")
        );
        assert_eq!(
            ports[0].cwd.as_deref(),
            Some(project.to_string_lossy().as_ref())
        );
        assert_eq!(ports[0].project.as_deref(), Some("web-app"));
        assert_eq!(ports[0].url, "http://127.0.0.1:3000");

        assert_eq!(ports[1].port, 5432);
        assert_eq!(ports[1].pid, Some(5252));
        assert_eq!(
            ports[1].process_name, None,
            "an unreadable comm is optional"
        );
        assert_eq!(ports[1].project, None);
        assert_eq!(ports[1].url, "http://127.0.0.1:5432");
    }

    #[test]
    fn a_socket_shared_with_a_forked_worker_belongs_to_the_lowest_pid() {
        let root = tempfile::tempdir().expect("proc root");
        write(
            &root.path().join("net/tcp"),
            &row("0100007F:0BB8", "0A", 77),
        );
        for (pid, comm) in [("900", "worker\n"), ("800", "server\n")] {
            let directory = root.path().join(pid);
            write(&directory.join("comm"), comm);
            fs::create_dir_all(directory.join("fd")).expect("fd");
            symlink("socket:[77]", directory.join("fd/3")).expect("socket link");
        }

        let ports = scan_proc(root.path(), &[]).expect("scan");
        assert_eq!(ports[0].pid, Some(800), "the parent owns the shared socket");
        assert_eq!(ports[0].process_name.as_deref(), Some("server"));
    }

    #[test]
    fn a_port_with_no_readable_owner_is_still_listed() {
        let root = tempfile::tempdir().expect("proc root");
        write(
            &root.path().join("net/tcp6"),
            &row("00000000000000000000000001000000:2328", "0A", 99),
        );

        let ports = scan_proc(root.path(), &[]).expect("scan");
        assert_eq!(
            ports,
            [ListeningPort {
                port: 9000,
                address: "::1".into(),
                pid: None,
                process_name: None,
                command_line: None,
                cwd: None,
                project: None,
                url: "http://[::1]:9000".into(),
            }]
        );
    }

    #[test]
    fn an_unreadable_proc_root_is_an_error_rather_than_a_silent_empty_list() {
        let root = tempfile::tempdir().expect("proc root");
        assert!(scan_proc(root.path(), &[]).is_err());
    }

    #[test]
    fn ports_are_sorted_by_port_even_when_the_tables_disagree() {
        let root = tempfile::tempdir().expect("proc root");
        write(&root.path().join("net/tcp"), &row("0100007F:1F90", "0A", 1));
        write(
            &root.path().join("net/tcp6"),
            &[
                row("00000000000000000000000001000000:0BB8", "0A", 2),
                row("00000000000000000000000001000000:1538", "0A", 3),
            ]
            .join("\n"),
        );

        let ports = scan_proc(root.path(), &[]).expect("scan");
        let numbers: Vec<u16> = ports.iter().map(|port| port.port).collect();
        assert_eq!(numbers, [3000, 5432, 8080]);
    }

    #[test]
    fn the_longest_saved_working_directory_names_the_project() {
        let root = tempfile::tempdir().expect("projects");
        let app = root.path().join("app");
        let nested = app.join("packages/web");
        fs::create_dir_all(&nested).expect("dirs");

        let known = vec![
            app.to_string_lossy().into_owned(),
            nested.to_string_lossy().into_owned(),
        ];
        let cwd = nested.join("src");
        assert_eq!(
            project_for_cwd(cwd.to_string_lossy().as_ref(), &known).as_deref(),
            Some("web"),
            "the nearest saved directory wins over its parent"
        );
        assert_eq!(
            project_for_cwd(app.join("api").to_string_lossy().as_ref(), &known).as_deref(),
            Some("app")
        );
        assert_eq!(
            project_for_cwd("/somewhere/else", &known),
            None,
            "a directory no saved command ran in belongs to no saved project"
        );
    }

    #[test]
    fn the_nearest_git_root_names_the_project_when_no_command_ran_there() {
        let root = tempfile::tempdir().expect("repo");
        let repo = root.path().join("api-server");
        let deep = repo.join("src/handlers");
        fs::create_dir_all(&deep).expect("dirs");
        fs::create_dir_all(repo.join(".git")).expect(".git");

        assert_eq!(
            project_for_cwd(deep.to_string_lossy().as_ref(), &[]).as_deref(),
            Some("api-server")
        );
        assert_eq!(
            project_for_cwd(root.path().to_string_lossy().as_ref(), &[]),
            None,
            "a .git in a child does not label its parent"
        );
    }

    #[test]
    fn a_saved_directory_beats_a_nearer_git_root() {
        let root = tempfile::tempdir().expect("repo");
        let repo = root.path().join("platform");
        let package = repo.join("packages/billing");
        fs::create_dir_all(repo.join(".git")).expect(".git");
        fs::create_dir_all(&package).expect("package");

        assert_eq!(
            project_for_cwd(
                package.to_string_lossy().as_ref(),
                &[package.to_string_lossy().into_owned()]
            )
            .as_deref(),
            Some("billing"),
            "the saved command's own folder is the more specific answer"
        );
    }

    #[test]
    fn only_a_port_prefix_or_the_port_word_is_a_port_query() {
        assert_eq!(port_query(":3000"), Some(PortQuery::Port("3000".into())));
        assert_eq!(port_query("  :8317 "), Some(PortQuery::Port("8317".into())));
        assert_eq!(port_query("port"), Some(PortQuery::Text(String::new())));
        assert_eq!(
            port_query("PORT  Node"),
            Some(PortQuery::Text("node".into()))
        );
        for ordinary in ["", ":", ":3x0", "portrait", "deploy 3000"] {
            assert_eq!(port_query(ordinary), None, "{ordinary} is a normal search");
        }
    }

    #[test]
    fn port_queries_match_the_number_process_project_and_working_directory() {
        let ports = vec![
            ListeningPort {
                port: 3000,
                address: "127.0.0.1".into(),
                pid: Some(10),
                process_name: Some("vite".into()),
                command_line: Some("node vite.js".into()),
                cwd: Some("/src/web-app".into()),
                project: Some("web-app".into()),
                url: "http://127.0.0.1:3000".into(),
            },
            ListeningPort {
                port: 8080,
                address: "0.0.0.0".into(),
                pid: Some(11),
                process_name: Some("node".into()),
                command_line: Some("node api/server.js".into()),
                cwd: Some("/src/api".into()),
                project: Some("api".into()),
                url: "http://127.0.0.1:8080".into(),
            },
        ];
        let numbers = |query: &str| -> Vec<u16> {
            search_ports(&ports, query)
                .into_iter()
                .map(|port| port.port)
                .collect()
        };
        assert_eq!(numbers(":30"), [3000], "a port prefix");
        assert_eq!(numbers(":3"), [3000]);
        assert_eq!(numbers("port node"), [3000, 8080]);
        assert_eq!(numbers("port WEB"), [3000]);
        assert_eq!(numbers("port /src/api"), [8080]);
        assert_eq!(numbers("port"), [3000, 8080]);
        assert!(numbers("deploy").is_empty());
    }

    #[test]
    fn the_inspector_filter_accepts_a_bare_word_and_keeps_port_syntax() {
        let ports = vec![
            ListeningPort {
                port: 3000,
                address: "127.0.0.1".into(),
                pid: Some(10),
                process_name: Some("vite".into()),
                command_line: None,
                cwd: Some("/src/web-app".into()),
                project: Some("web-app".into()),
                url: "http://127.0.0.1:3000".into(),
            },
            ListeningPort {
                port: 5432,
                address: "0.0.0.0".into(),
                pid: None,
                process_name: None,
                command_line: None,
                cwd: None,
                project: None,
                url: "http://127.0.0.1:5432".into(),
            },
        ];
        let numbers = |query: &str| -> Vec<u16> {
            filter_ports(&ports, query)
                .into_iter()
                .map(|port| port.port)
                .collect()
        };
        assert_eq!(numbers(""), [3000, 5432], "empty means every port, sorted");
        assert_eq!(numbers("vite"), [3000], "a bare word matches the process");
        assert_eq!(numbers("WEB-APP"), [3000]);
        assert_eq!(
            numbers(":54"),
            [5432],
            "the palette's port prefix still works"
        );
        assert_eq!(numbers("port 0.0.0.0"), [5432]);
        assert_eq!(numbers("port vite"), [3000]);
        assert!(numbers("postgres").is_empty());
    }

    #[test]
    fn pid_one_and_this_process_are_refused_before_any_signal_is_sent() {
        assert_eq!(
            validate_pid(1).unwrap_err().to_string(),
            "refusing to signal an invalid PID or PID 1"
        );
        assert_eq!(
            validate_pid(0).unwrap_err().to_string(),
            "refusing to signal an invalid PID or PID 1"
        );
        assert_eq!(
            validate_pid(std::process::id()).unwrap_err().to_string(),
            "refusing to signal Dev Console itself"
        );
    }

    /// `/proc/<pid>/stat` up to the fields this module reads. The name sits in parentheses and may
    /// itself contain spaces, which is why the parser splits on the last one.
    fn stat(pid: u32, comm: &str, state: &str, ppid: u32, pgrp: u32) -> String {
        format!("{pid} ({comm}) {state} {ppid} {pgrp} {pgrp} 0 -1 0 0 0 0 0 0 0 0 20 0 1 0 0 0")
    }

    #[test]
    fn a_stop_takes_every_process_the_listener_started_and_not_its_neighbours() {
        let root = tempfile::tempdir().expect("proc root");
        let write_stat = |pid: u32, comm: &str, ppid: u32, pgrp: u32| {
            write(
                &root.path().join(pid.to_string()).join("stat"),
                &stat(pid, comm, "S", ppid, pgrp),
            )
        };
        write_stat(1, "init", 0, 1);
        write_stat(10, "uv", 1, 10); // the launcher: the reader's own job, never signalled
        write_stat(42, "python (worker)", 10, 42); // the listener in the row
        write_stat(43, "worker", 42, 42); // a child that inherited the socket
        write_stat(44, "grandchild", 43, 42);
        write_stat(11, "ngrok", 10, 10); // a sibling in the same job, not this process's tree

        let mut targets = stop_targets(root.path(), 42);
        targets.sort_unstable();
        assert_eq!(
            targets,
            [42, 43, 44],
            "the row's process and what it started, without the launcher or its neighbours"
        );
    }

    #[test]
    fn a_stop_without_children_is_the_listener_and_an_unreadable_root_changes_nothing() {
        let root = tempfile::tempdir().expect("proc root");
        write(&root.path().join("42/stat"), &stat(42, "node", "S", 1, 42));
        assert_eq!(stop_targets(root.path(), 42), [42]);
        assert_eq!(
            stop_targets(&root.path().join("missing"), 42),
            [42],
            "a stop still names the row's own process"
        );
    }

    #[test]
    fn a_zombie_has_exited_and_a_running_process_has_not() {
        let root = tempfile::tempdir().expect("proc root");
        write(&root.path().join("42/stat"), &stat(42, "node", "S", 1, 42));
        write(&root.path().join("43/stat"), &stat(43, "node", "Z", 1, 42));
        assert!(running(root.path(), 42));
        assert!(!running(root.path(), 43), "a zombie only keeps its status");
        assert!(!running(root.path(), 44), "no entry means no process");
    }
}
