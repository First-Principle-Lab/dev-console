//! The Ports inspector and the Finder's `:port` lookup, driven headlessly over synthetic ports.
//!
//! Nothing here reads `/proc` or signals a process: every list comes from a fixture and every stop
//! only records what it was asked to do. The core scanner's own `/proc` parsers are covered by unit
//! tests against a synthetic tree in `dev-console-core`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use dev_console_core::error::AppResult;
use dev_console_core::ports::ListeningPort;
use dev_console_desktop::library::ports::Sources;
use dev_console_ui_tests::{clear_clipboard, clipboard_text, Profile};
use rune::{Key, TextEdit};

fn port(
    port: u16,
    pid: Option<u32>,
    process: Option<&str>,
    project: Option<&str>,
    cwd: Option<&str>,
) -> ListeningPort {
    ListeningPort {
        port,
        address: "127.0.0.1".into(),
        pid,
        process_name: process.map(str::to_string),
        command_line: process.map(|process| format!("{process} --synthetic")),
        cwd: cwd.map(str::to_string),
        project: project.map(str::to_string),
        url: format!("http://127.0.0.1:{port}"),
    }
}

/// Deliberately out of order: the inspector sorts by port number, so the rows prove it.
fn synthetic_ports() -> Vec<ListeningPort> {
    vec![
        port(
            8080,
            Some(6262),
            Some("node"),
            Some("api"),
            Some("/src/api"),
        ),
        port(
            3000,
            Some(4242),
            Some("vite"),
            Some("web-app"),
            Some("/src/web-app"),
        ),
        port(5432, None, None, None, None),
    ]
}

fn no_stop(_: &ListeningPort) -> AppResult<()> {
    panic!("a test that never confirms a stop signalled a process")
}

fn synthetic_list(_: &[String]) -> AppResult<Vec<ListeningPort>> {
    Ok(synthetic_ports())
}

fn synthetic_source() -> AppResult<Vec<ListeningPort>> {
    Ok(synthetic_ports())
}

#[test]
fn the_inspector_lists_ports_in_order_with_process_project_and_actions() {
    let profile = Profile::new("ports-list");
    let mut stage = profile.library();
    stage.apply(|state| {
        state.ports_sources = Sources {
            list: synthetic_list,
            stop: no_stop,
        };
    });
    assert!(stage.press("open-ports"));
    assert!(stage.state().ports.open);
    for key in [
        "ports-view",
        "ports-title",
        "ports-refresh",
        "ports-filter",
        "ports-table",
        "port-row-0",
        "port-row-1",
        "port-row-2",
    ] {
        assert!(stage.has(key), "{key} is missing");
    }
    // Ascending by port number, whatever order the scanner returned.
    assert_eq!(stage.text_of("port-number-0").as_deref(), Some("3000"));
    assert_eq!(stage.text_of("port-number-1").as_deref(), Some("5432"));
    assert_eq!(stage.text_of("port-number-2").as_deref(), Some("8080"));
    assert_eq!(
        stage.text_of("port-address-0").as_deref(),
        Some("127.0.0.1")
    );
    assert_eq!(stage.text_of("port-process-0").as_deref(), Some("vite"));
    assert_eq!(stage.text_of("port-pid-0").as_deref(), Some("4242"));
    assert_eq!(stage.text_of("port-project-0").as_deref(), Some("web-app"));
    assert_eq!(stage.text_of("port-pid-1").as_deref(), Some("—"));
    assert_eq!(
        stage.text_of("port-process-1").as_deref(),
        Some("Unknown process"),
        "an unreadable owner still has a row, and says so"
    );
    assert!(stage.has("port-open-0"));
    assert!(stage.has("port-copy-0"));
    assert!(stage.has("port-stop-0"));
    assert_eq!(
        stage.label_of("port-open-0").as_deref(),
        Some("Open http://127.0.0.1:3000")
    );
    assert_eq!(
        stage.label_of("port-stop-0").as_deref(),
        Some("Stop vite (PID 4242)")
    );
}

#[test]
fn the_filter_narrows_rows_by_port_process_project_or_working_directory() {
    let profile = Profile::new("ports-filter");
    let mut stage = profile.library();
    stage.apply(|state| {
        state.ports_sources = Sources {
            list: synthetic_list,
            stop: no_stop,
        };
    });
    assert!(stage.press("open-ports"));

    stage.apply(|state| state.ports.query = TextEdit::new("postgres"));
    // 5432 has no process name or project; the filter must not invent one.
    assert!(!stage.has("port-row-0"));
    assert!(stage.state().visible_ports().is_empty());

    stage.apply(|state| state.ports.query = TextEdit::new("api"));
    let visible: Vec<u16> = stage
        .state()
        .visible_ports()
        .iter()
        .map(|port| port.port)
        .collect();
    assert_eq!(visible, [8080], "the project name matches");
    assert_eq!(stage.text_of("port-number-0").as_deref(), Some("8080"));

    stage.apply(|state| state.ports.query = TextEdit::new(":30"));
    let visible: Vec<u16> = stage
        .state()
        .visible_ports()
        .iter()
        .map(|port| port.port)
        .collect();
    assert_eq!(visible, [3000], "the port prefix still filters");

    stage.apply(|state| state.ports.query = TextEdit::new("nothing-matches"));
    assert!(stage.has("ports-empty"));
    assert!(stage.shows("Clear the filter"));
}

#[test]
fn refresh_re_reads_the_source_and_copy_uses_the_tracked_clipboard() {
    static LISTS: AtomicUsize = AtomicUsize::new(0);
    fn list(_: &[String]) -> AppResult<Vec<ListeningPort>> {
        LISTS.fetch_add(1, Ordering::SeqCst);
        Ok(synthetic_ports())
    }
    let profile = Profile::new("ports-refresh");
    let mut stage = profile.library();
    stage.apply(|state| {
        state.ports_sources = Sources {
            list,
            stop: no_stop,
        };
    });
    assert!(stage.press("open-ports"));
    assert_eq!(LISTS.load(Ordering::SeqCst), 1);
    assert!(stage.press("ports-refresh"));
    assert_eq!(LISTS.load(Ordering::SeqCst), 2);
    assert!(!stage.state().ports.busy);

    let _clipboard = clear_clipboard();
    assert!(stage.press("port-copy-0"));
    assert_eq!(clipboard_text().as_deref(), Some("http://127.0.0.1:3000"));
    assert!(
        stage
            .state()
            .ports
            .status
            .as_deref()
            .is_some_and(|status| status.contains("http://127.0.0.1:3000")),
        "the copy is confirmed with the URL, which is not secret material"
    );
    assert!(stage.has("ports-status"));

    // Leaving the inspector through the ordinary navigation closes it and keeps the sidebar.
    assert!(stage.press("tab-commands"));
    assert!(!stage.state().ports.open);
    assert!(!stage.has("ports-view"));
    assert!(stage.has("list-pane"));
    // Ctrl+4 is the same door, which is what a narrow window has.
    stage.press_ctrl('4');
    assert!(stage.state().ports.open);
    assert!(stage.has("ports-view"));
}

#[test]
fn stop_names_the_process_pid_and_port_and_only_signals_after_confirmation() {
    static STOPS: AtomicUsize = AtomicUsize::new(0);
    static LAST: Mutex<Option<(u32, u16)>> = Mutex::new(None);
    fn stop(target: &ListeningPort) -> AppResult<()> {
        STOPS.fetch_add(1, Ordering::SeqCst);
        *LAST.lock().unwrap() = Some((target.pid.unwrap(), target.port));
        Ok(())
    }
    let profile = Profile::new("ports-stop");
    let mut stage = profile.library();
    stage.apply(|state| {
        state.ports_sources = Sources {
            list: synthetic_list,
            stop,
        };
    });
    assert!(stage.press("open-ports"));
    assert!(stage.press("port-stop-0"));
    assert!(stage.has("port-stop-dialog"));
    for words in ["vite", "4242", "3000", "SIGTERM", "SIGKILL"] {
        assert!(stage.shows(words), "the dialog does not name {words}");
    }
    assert_eq!(STOPS.load(Ordering::SeqCst), 0, "asking kills nothing");
    assert!(stage.press("cancel-port-stop"));
    assert!(!stage.has("port-stop-dialog"));
    assert_eq!(STOPS.load(Ordering::SeqCst), 0);

    // The pid-less row has no reachable stop, so the dialog cannot open on it.
    assert!(stage.has("port-stop-1"), "the button is drawn but disabled");
    assert!(stage.press("port-stop-1"));
    assert!(!stage.has("port-stop-dialog"));
    assert_eq!(STOPS.load(Ordering::SeqCst), 0);

    assert!(stage.press("port-stop-0"));
    assert!(stage.press("confirm-port-stop"));
    assert!(!stage.has("port-stop-dialog"));
    assert_eq!(STOPS.load(Ordering::SeqCst), 1);
    assert_eq!(
        *LAST.lock().unwrap(),
        Some((4242, 3000)),
        "the confirmed listener"
    );
    assert!(
        stage
            .state()
            .ports
            .status
            .as_deref()
            .is_some_and(|status| status.contains("port 3000")),
        "the answer is confirmed on the view"
    );
}

#[test]
fn a_narrow_window_opens_ports_with_the_shortcut_and_a_way_back() {
    let profile = Profile::new("ports-narrow");
    let mut stage = profile.library();
    stage.apply(|state| {
        state.ports_sources = Sources {
            list: synthetic_list,
            stop: no_stop,
        };
        state.set_width(600.0);
    });
    stage.press_ctrl('4');
    assert!(stage.state().ports.open);
    assert!(stage.has("ports-view"));
    assert!(!stage.has("list-pane"));
    assert!(stage.press("back-to-list"));
    assert!(!stage.state().ports.open);
    assert!(stage.has("list-pane"));
}

#[test]
fn refresh_hands_the_saved_working_directories_to_the_scanner() {
    static KNOWN: Mutex<Vec<String>> = Mutex::new(Vec::new());
    fn list(known: &[String]) -> AppResult<Vec<ListeningPort>> {
        *KNOWN.lock().unwrap() = known.to_vec();
        Ok(Vec::new())
    }
    let profile = Profile::new("ports-known-dirs");
    let mut draft = profile.fixture.draft("web", "true");
    draft.working_directory = "/src/web-app".into();
    profile
        .hub
        .library
        .save_entry(
            dev_console_core::models::SaveRequest { draft },
            &mut dev_console_core::Effects::default(),
        )
        .expect("saved command");
    let mut stage = profile.library();
    stage.apply(|state| {
        state.ports_sources = Sources {
            list,
            stop: no_stop,
        };
    });
    assert!(stage.press("open-ports"));
    assert_eq!(*KNOWN.lock().unwrap(), ["/src/web-app"]);
    assert!(stage.has("ports-empty"));
}

#[test]
fn an_unsaved_draft_still_refuses_the_ports_view() {
    let profile = Profile::new("ports-unsaved");
    let mut stage = profile.library();
    stage.apply(|state| state.start_new());
    stage.apply(|state| {
        if let Some(editor) = &mut state.editing {
            editor.name = TextEdit::new("unsaved");
        }
        state.open_ports();
    });
    assert!(!stage.state().ports.open);
    assert!(stage.state().editing.is_some());
}

#[test]
fn finder_port_query_lists_live_ports_and_enter_copies_the_url() {
    let profile = Profile::new("finder-port-url");
    let mut finder = profile.finder();
    finder.apply(|state| state.ports_source = synthetic_source);
    let _clipboard = clear_clipboard();
    finder.type_text(":3000");
    let rows = finder.state().rows();
    assert_eq!(
        rows.len(),
        1,
        "the saved library has no commands in this profile"
    );
    assert_eq!(rows[0].name, ":3000");
    assert_eq!(rows[0].entry_type, "Port");
    assert_eq!(
        finder.state().selected_id.as_deref(),
        Some("port:3000:127.0.0.1:4242")
    );
    assert!(finder.shows("vite"));
    assert!(finder.shows("web-app"));
    assert!(finder.shows("http://127.0.0.1:3000"));
    assert_eq!(
        finder
            .label_of("finder-row-port:3000:127.0.0.1:4242")
            .as_deref(),
        Some(":3000")
    );

    finder.press_key(Key::Enter);
    assert_eq!(clipboard_text().as_deref(), Some("http://127.0.0.1:3000"));
    assert_eq!(
        finder.state().status.as_deref(),
        Some("Copied http://127.0.0.1:3000.")
    );
}

#[test]
fn finder_port_word_searches_the_process_and_project() {
    let profile = Profile::new("finder-port-word");
    let mut finder = profile.finder();
    finder.apply(|state| state.ports_source = synthetic_source);
    finder.type_text("port node");
    let rows = finder.state().rows();
    let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
    assert_eq!(names, [":8080"]);
    assert!(finder.shows("api"));
    assert!(finder.shows("node"));
    assert!(finder.shows("http://127.0.0.1:8080"));

    finder.apply(|state| state.query = TextEdit::new("port web"));
    finder.apply(|state| state.search());
    let rows = finder.state().rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, ":3000");
}

#[test]
fn an_ordinary_finder_query_never_reads_the_port_source() {
    fn explosive() -> AppResult<Vec<ListeningPort>> {
        panic!("an ordinary query must not scan listening ports")
    }
    let profile = Profile::new("finder-port-idle");
    let mut finder = profile.finder();
    finder.apply(|state| state.ports_source = explosive);
    finder.type_text("vite");
    assert!(finder.state().rows().is_empty());
    finder.apply(|state| state.query = TextEdit::new(String::new()));
    finder.apply(|state| state.search());
    assert!(finder.state().rows().is_empty());
}

#[test]
fn details_filter_the_inspector_and_distinguish_listeners_on_the_same_port() {
    let profile = Profile::new("port-details");
    let mut stage = profile.library();
    stage.apply(|state| {
        state.ports_sources = Sources {
            list: synthetic_list,
            stop: no_stop,
        };
        state.show_port(8080);
    });
    assert!(stage.has("ports-view"));
    assert_eq!(stage.state().visible_ports().len(), 1);
    assert_eq!(stage.text_of("port-number-0").as_deref(), Some("8080"));

    let mut finder = profile.finder();
    finder.apply(|state| {
        state.ports_source = || {
            let first = synthetic_ports().remove(1);
            let mut other = first.clone();
            other.address = "::1".into();
            other.url = "http://[::1]:3000".into();
            Ok(vec![first, other])
        }
    });
    let _clipboard = clear_clipboard();
    finder.type_text(":3000");
    finder.press_key(Key::Down);
    finder.press_key(Key::Enter);
    assert_eq!(clipboard_text().as_deref(), Some("http://[::1]:3000"));
    finder.apply(|state| state.open_details());
    assert!(finder.state().port_rows.is_empty());
}
