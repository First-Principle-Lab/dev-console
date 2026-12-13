//! Secret-injected and parameterised commands, natively.
//!
//! A saved command may carry `{{param}}` / `{{param:default}}` / `{{param:one|two}}` placeholders
//! and `{{secret:<name>}}` references. These tests drive the Run dialog over a real temporary vault:
//! the parameters are shown and filled in, every secret reference reports its state without ever
//! showing the value, a locked vault or missing secret blocks the run with an inline line, and the
//! finished command's output is redacted before it reaches the window.

use dev_console_core::models::{Kind, ListRequest};
use dev_console_desktop::library::{Library, RunPhase, SecretCheck};
use dev_console_ui_tests::{Profile, Stage, SYNTHETIC_SECRET};

fn selected_command(profile: &Profile, name: &str, command: &str) -> Stage<Library> {
    profile.command(name, command);
    profile.library()
}

fn param_value(library: &Stage<Library>, index: usize) -> String {
    library.state().run_form.as_ref().expect("run form").params[index]
        .value
        .text
        .clone()
}

fn secret_check(library: &Stage<Library>, index: usize) -> SecretCheck {
    library.state().run_form.as_ref().expect("run form").secrets[index].check
}

#[test]
fn a_plain_command_opens_the_same_dialog_and_runs_as_before() {
    let profile = Profile::new("tpl-plain");
    let mut library = selected_command(&profile, "plain", "printf 'synthetic-out'");
    assert!(library.press("run"));
    assert!(library.has("run-dialog"));
    assert_eq!(
        library.text_of("run-command").as_deref(),
        Some("printf 'synthetic-out'")
    );
    assert!(
        library.state().run_form.is_none(),
        "nothing templated means no parameter or secret section"
    );
    assert!(!library.has("template-hint"));
    assert!(library.press("confirm-run"));
    let Some(RunPhase::Done(result)) = &library
        .state()
        .run_output
        .as_ref()
        .map(|output| &output.phase)
    else {
        panic!("the plain command did not run");
    };
    assert_eq!(result.stdout, "synthetic-out");
    assert_eq!(result.exit_code, Some(0));
}

#[test]
fn the_dialog_shows_a_default_filled_parameter_and_runs_with_it() {
    let profile = Profile::new("tpl-param-default");
    let mut library = selected_command(&profile, "greet", "printf 'hello %s' '{{name:world}}'");
    assert!(library.press("run"));
    assert!(library.has("run-param-name"));
    assert_eq!(
        param_value(&library, 0),
        "world",
        "the default is the value"
    );
    assert!(
        !library.has("run-template-error"),
        "a defaulted parameter has nothing to complain about"
    );
    assert!(library.press("confirm-run"));
    let Some(RunPhase::Done(result)) = &library
        .state()
        .run_output
        .as_ref()
        .map(|output| &output.phase)
    else {
        panic!("the command did not run");
    };
    assert_eq!(result.stdout, "hello world");

    // The same dialog with a typed value. The result dialog is closed first: it is modal, and a
    // person cannot reach the Run button through it.
    assert!(library.press("close-command-output"));
    assert!(library.press("run"));
    library.apply(|state| {
        state.run_form.as_mut().unwrap().params[0]
            .value
            .replace_text("synthetic-person");
    });
    assert!(library.press("confirm-run"));
    let Some(RunPhase::Done(result)) = &library
        .state()
        .run_output
        .as_ref()
        .map(|output| &output.phase)
    else {
        panic!("the command did not run");
    };
    assert_eq!(result.stdout, "hello synthetic-person");
}

#[test]
fn enumerated_parameters_are_pickers_that_open_on_the_first_choice() {
    let profile = Profile::new("tpl-param-options");
    let mut library = selected_command(
        &profile,
        "deploy",
        "printf '%s' '{{target:staging|production}}'",
    );
    assert!(library.press("run"));
    assert!(library.has("run-param-target"));
    assert!(library.has("run-param-target-option-0"));
    assert!(library.has("run-param-target-option-1"));
    assert_eq!(param_value(&library, 0), "staging");
    assert!(library.press("run-param-target-option-1"));
    assert_eq!(
        param_value(&library, 0),
        "production",
        "pressing a choice sets the value"
    );
    assert!(library.press("confirm-run"));
    let Some(RunPhase::Done(result)) = &library
        .state()
        .run_output
        .as_ref()
        .map(|output| &output.phase)
    else {
        panic!("the command did not run");
    };
    assert_eq!(result.stdout, "production");
}

#[test]
fn a_required_parameter_blocks_the_run_until_it_has_a_value() {
    let profile = Profile::new("tpl-param-required");
    let mut library = selected_command(&profile, "greet", "printf '%s' '{{name}}'");
    assert!(library.press("run"));
    assert_eq!(param_value(&library, 0), "");
    assert_eq!(library.text_of("run-label-0").as_deref(), Some("name"));
    assert!(library.has("run-template-error"));
    assert!(library.shows("Enter a value for “name”."));
    assert!(library.press("confirm-run"));
    assert!(
        library.state().run_output.is_none(),
        "an empty required parameter must not reach a process"
    );
    assert!(
        library.state().pending_run.is_some(),
        "the dialog stays open"
    );

    library.apply(|state| {
        state.run_form.as_mut().unwrap().params[0]
            .value
            .replace_text("synthetic-person");
    });
    assert!(
        !library.has("run-template-error"),
        "the message leaves as soon as the value is there"
    );
    assert!(library.press("confirm-run"));
    let Some(RunPhase::Done(result)) = &library
        .state()
        .run_output
        .as_ref()
        .map(|output| &output.phase)
    else {
        panic!("the command did not run");
    };
    assert_eq!(result.stdout, "synthetic-person");
}

#[test]
fn secret_references_resolve_by_name_and_both_streams_are_redacted() {
    let profile = Profile::new("tpl-secret-resolved");
    profile.secret("Registry Token", SYNTHETIC_SECRET);
    let mut library = selected_command(
        &profile,
        "auth",
        "printf '%s' '{{secret:registry token}}'; printf 'warn %s' '{{secret:REGISTRY TOKEN}}' >&2",
    );
    assert!(library.press("run"));
    assert!(library.has("run-secret-0"));
    assert_eq!(
        library.label_of("run-secret-0").as_deref(),
        Some("Secret “registry token”: Resolved")
    );
    assert_eq!(secret_check(&library, 0), SecretCheck::Resolved);
    assert!(
        !library.leaks(SYNTHETIC_SECRET),
        "the Run dialog never shows the value"
    );
    assert!(library.press("confirm-run"));
    let Some(RunPhase::Done(result)) = &library
        .state()
        .run_output
        .as_ref()
        .map(|output| &output.phase)
    else {
        panic!("the command did not run");
    };
    assert_eq!(result.stdout, "[REDACTED]");
    assert_eq!(result.stderr, "warn [REDACTED]");
    assert!(
        !library.leaks(SYNTHETIC_SECRET),
        "the result dialog never shows the value either"
    );
}

#[test]
fn a_locked_vault_blocks_a_secret_run_with_unlock_wording() {
    let profile = Profile::new("tpl-secret-locked");
    profile.secret("Registry Token", SYNTHETIC_SECRET);
    let mut library = selected_command(&profile, "auth", "printf '%s' '{{secret:registry token}}'");
    assert!(library.press("vault-toggle"), "lock the vault");
    assert!(library.press("run"));
    assert_eq!(
        library.label_of("run-secret-0").as_deref(),
        Some("Secret “registry token”: Vault locked")
    );
    assert_eq!(secret_check(&library, 0), SecretCheck::Locked);
    assert!(library.shows("Unlock the vault to use the secret “registry token”."));
    assert!(library.press("confirm-run"));
    assert!(library.state().run_output.is_none());
    assert!(library.state().pending_run.is_some());
    assert!(!library.leaks(SYNTHETIC_SECRET));
}

#[test]
fn a_missing_secret_blocks_the_run_and_names_the_reference() {
    let profile = Profile::new("tpl-secret-missing");
    let mut library = selected_command(&profile, "auth", "printf '%s' '{{secret:absent-token}}'");
    assert!(library.press("run"));
    assert_eq!(
        library.label_of("run-secret-0").as_deref(),
        Some("Secret “absent-token”: Secret not found")
    );
    assert_eq!(secret_check(&library, 0), SecretCheck::Missing);
    assert!(library.shows("No secret named “absent-token” was found."));
    assert!(library.press("confirm-run"));
    assert!(library.state().run_output.is_none());
    assert!(library.state().pending_run.is_some());
}

#[test]
fn an_ambiguous_secret_name_blocks_the_run() {
    let profile = Profile::new("tpl-secret-ambiguous");
    profile.secret("duplicate-token", "synthetic-one");
    profile.secret("duplicate-token", "synthetic-two");
    let mut library =
        selected_command(&profile, "auth", "printf '%s' '{{secret:duplicate-token}}'");
    assert!(library.press("run"));
    assert_eq!(
        library.label_of("run-secret-0").as_deref(),
        Some("Secret “duplicate-token”: Ambiguous name")
    );
    assert_eq!(secret_check(&library, 0), SecretCheck::Ambiguous);
    assert!(library.shows(
        "More than one secret is named “duplicate-token”; rename one so it is unambiguous."
    ));
    assert!(library.press("confirm-run"));
    assert!(library.state().run_output.is_none());
    assert!(!library.shows("synthetic-one") && !library.shows("synthetic-two"));
}

#[test]
fn the_detail_view_hints_at_parameters_and_secret_references() {
    let profile = Profile::new("tpl-detail-hint");
    profile.secret("registry-token", SYNTHETIC_SECRET);
    let library = selected_command(
        &profile,
        "deploy",
        "curl -H 'Authorization: {{secret:registry-token}}' '{{env:staging|production}}'",
    );
    assert!(library.has("template-hint"));
    assert!(library.shows("1 parameter"));
    assert!(library.shows("1 vault secret"));
    assert!(library.shows("Run fills in the placeholders. Copy keeps them unchanged."));
    assert!(!library.leaks(SYNTHETIC_SECRET));
}

#[test]
fn a_parameter_only_command_shows_no_secret_rows_or_vault_wording() {
    let profile = Profile::new("tpl-param-only");
    let mut library = selected_command(
        &profile,
        "deploy",
        "printf '%s' '{{env:staging|production}}'",
    );
    assert!(library.press("run"));
    assert!(library.has("run-param-env"));
    assert!(!library.has("run-secret-0"));
    assert!(!library.shows("Unlock the vault"));
    // And the stored command is still a template after a run: no value was written back.
    assert!(library.press("confirm-run"));
    let stored = profile
        .hub
        .library
        .list_entries(ListRequest {
            kind: Kind::Command,
            ..Default::default()
        })
        .expect("list");
    assert_eq!(stored.len(), 1);
    let details = profile
        .hub
        .library
        .get_entry(dev_console_core::models::GetRequest {
            kind: Kind::Command,
            id: stored[0].id.clone(),
        })
        .expect("details");
    assert_eq!(
        details.command.as_deref(),
        Some("printf '%s' '{{env:staging|production}}'")
    );
}

#[test]
fn a_secret_cannot_be_sent_to_an_unredacted_terminal() {
    let profile = Profile::new("tpl-secret-terminal");
    profile.secret("token", "synthetic-value");
    let mut library = selected_command(&profile, "terminal", "sudo echo {{secret:token}}");
    assert!(library.press("run"));
    assert!(library.shows("Cannot redact vault secrets"));
    assert!(library.press("confirm-run"));
    assert!(library.state().pending_run.is_some());
}
