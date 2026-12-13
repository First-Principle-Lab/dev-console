//! The MCP Servers panel: creating a definition, binding a vault secret by name, and the masked
//! preview each agent tool would receive. Every value here is synthetic.

use std::path::PathBuf;

use dev_console_ui_tests::Profile;

const SYNTHETIC_VALUE: &str = "synthetic-mcp-value-never-displayed";

fn store_path(profile: &Profile) -> PathBuf {
    PathBuf::from(profile.fixture.scratch_dir()).join("mcp-servers.json")
}

#[test]
fn a_server_is_created_saved_and_previewed_with_masked_secrets() {
    let profile = Profile::new("mcp-create");
    profile.secret("synthetic-token", SYNTHETIC_VALUE);
    let path = store_path(&profile);
    let mut stage = profile.library();
    stage.apply(|state| state.mcp_store_path = Some(path.clone()));

    // The panel is reachable from Settings and closes the sheet it came from.
    assert!(stage.press("settings"));
    assert!(stage.has("settings-panel"));
    assert!(stage.press("settings-mcp"));
    assert!(stage.state().settings.is_none());
    assert!(stage.has("mcp-dialog"));
    assert!(stage.has("mcp-empty"));

    assert!(stage.press("mcp-new"));
    assert!(stage.has("mcp-editor"));
    stage.apply(|state| {
        let draft = state
            .mcp
            .as_mut()
            .and_then(|panel| panel.draft.as_mut())
            .expect("the new draft");
        draft.name.replace_text("files");
        draft.command.replace_text("npx");
        draft.args.replace_text("-y @example/files");
        draft.env.replace_text("LOG_LEVEL=info");
        draft.secret_env.replace_text("API_KEY=synthetic-token");
    });
    assert!(stage.press("mcp-save"));
    let id = stage
        .state()
        .mcp
        .as_ref()
        .and_then(|panel| panel.servers.first())
        .map(|server| server.id.clone())
        .expect("the saved definition");
    assert!(stage.has(&format!("mcp-server-{id}")));
    assert!(stage.shows("Saved"));

    // The stored definition keeps the secret's name, never its value.
    let stored = std::fs::read_to_string(&path).expect("the definitions file");
    assert!(stored.contains("synthetic-token"));
    assert!(!stored.contains(SYNTHETIC_VALUE));

    // One masked preview per tool, with both plain and bound values hidden.
    assert!(stage.press("mcp-preview"));
    for key in [
        "mcp-preview-claude",
        "mcp-preview-opencode",
        "mcp-preview-codex",
    ] {
        assert!(stage.has(key), "{key} is missing");
    }
    let shown = stage.strings().join("\n");
    assert!(shown.contains("••••••"));
    assert!(shown.contains("API_KEY"));
    assert!(shown.contains("runtime environment"));
    assert!(shown.contains("LOG_LEVEL"));
    assert!(!shown.contains(SYNTHETIC_VALUE));
    assert!(!shown.contains("LOG_LEVEL=info"));

    // Disabling it and previewing again writes nothing.
    assert!(stage.press(&format!("mcp-toggle-{id}")));
    assert!(!stage.state().mcp.as_ref().unwrap().servers[0].enabled);
    assert!(stage.press("mcp-preview"));
    assert!(stage.shows("Remove files if present."));
    assert!(stage.press(&format!("mcp-toggle-{id}")));
    assert!(stage.state().mcp.as_ref().unwrap().servers[0].enabled);

    // Editing keeps the id and updates the stored definition.
    assert!(stage.press(&format!("mcp-edit-{id}")));
    stage.apply(|state| {
        state
            .mcp
            .as_mut()
            .and_then(|panel| panel.draft.as_mut())
            .expect("the edit draft")
            .args
            .replace_text("-y @example/files --read-only");
    });
    assert!(stage.press("mcp-save"));
    let edited = stage.state().mcp.as_ref().unwrap().servers[0].clone();
    assert_eq!(edited.id, id);
    assert_eq!(edited.args, ["-y", "@example/files", "--read-only"]);

    // A name that no agent tool could use is refused in place.
    assert!(stage.press("mcp-new"));
    stage.apply(|state| {
        state
            .mcp
            .as_mut()
            .and_then(|panel| panel.draft.as_mut())
            .expect("the second draft")
            .name
            .replace_text("not a name");
    });
    assert!(stage.press("mcp-save"));
    assert!(stage.has("mcp-draft-error"));
    assert!(stage.shows("letters, numbers"));
    assert!(stage.press("mcp-cancel"));
    assert!(!stage.has("mcp-editor"));

    assert!(stage.press(&format!("mcp-delete-{id}")));
    assert!(stage.state().mcp.as_ref().unwrap().servers.is_empty());
    assert!(stage.has("mcp-empty"));
    assert!(stage.press("mcp-close"));
    assert!(!stage.has("mcp-dialog"));
}

#[test]
fn the_panel_refuses_a_locked_vault_only_when_a_sync_needs_it() {
    let profile = Profile::new("mcp-locked-preview");
    let path = store_path(&profile);
    let mut stage = profile.library();
    stage.apply(|state| state.mcp_store_path = Some(path.clone()));
    stage.apply(|state| state.mcp = Some(Default::default()));
    stage.apply(|state| state.start_mcp_new());
    stage.apply(|state| {
        let draft = state
            .mcp
            .as_mut()
            .and_then(|panel| panel.draft.as_mut())
            .unwrap();
        draft.name.replace_text("files");
        draft.command.replace_text("npx");
        draft.secret_env.replace_text("API_KEY=missing-secret");
    });
    assert!(stage.press("mcp-save"));
    // A preview needs no vault at all, so it works while the definitions are still visible.
    assert!(stage.press("mcp-preview"));
    assert!(stage.has("mcp-preview-claude"));
    // Applying is refused cleanly when the bound secret cannot be read.
    stage.apply(|state| state.lock());
    assert!(stage.press("mcp-apply-claude"));
    assert!(stage.has("mcp-error"));
    assert!(stage.shows("vault"));
    assert!(!stage.has("mcp-notice"));
}
