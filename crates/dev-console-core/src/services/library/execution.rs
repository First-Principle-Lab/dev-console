//! Execution: running a saved command, copying its output, opening a URL field (plan section 3).
//!
//! Part of [`LibraryActions`]. Every call here reaches a process or the clipboard, so the revision
//! and approval checks run before anything is spawned - a stale or unapproved request is refused
//! here, in the service, not in a screen. Approval is remembered per saved revision, so an edit
//! invalidates it and the next run asks again.

use crate::error::{AppError, AppResult};
use crate::execution;
use crate::models::{CopyResult, Kind, RunRequest};
use crate::template::{Rendered, SecretLookup, Template, TemplateError};

use crate::services::LibraryActions;

/// The largest command output the inspector will copy, matching the execution output cap.
const MAX_COPYABLE_OUTPUT: usize = 64 * 1024;

impl LibraryActions {
    // -----------------------------------------------------------------------------------------
    // Running saved commands, their output, and URL fields
    // -----------------------------------------------------------------------------------------
    pub fn copy_command_output(&self, text: String) -> AppResult<CopyResult> {
        if text.is_empty() || text.len() > MAX_COPYABLE_OUTPUT {
            return Err(AppError::Validation(
                "command output is empty or too large to copy".into(),
            ));
        }
        let expiry = self.state.settings.get().clipboard_expiry_seconds;
        self.state
            .clipboard
            .copy(Kind::Command, "command-output", &text, expiry)
    }

    /// Run a saved command. The revision check and the approval check both come first, so a stale or
    /// unapproved request cannot reach a process; approval is remembered per saved revision, so an
    /// edit invalidates it and the next run asks again.
    ///
    /// A command with `{{param}}` or `{{secret:<name>}}` placeholders is built here, once, from the
    /// values in the request and directly from the unlocked vault. The resolved command exists only
    /// as a local clone handed to the process: it is never saved, logged, or returned. Any secret
    /// value the command prints is replaced with `[REDACTED]` before the result leaves this call.
    pub fn run_command(&self, request: RunRequest) -> AppResult<execution::RunResult> {
        let (record, _, _) = self
            .state
            .repo
            .get_command(&request.id)?
            .ok_or(AppError::NotFound)?;
        if request.expected_revision != 0 && request.expected_revision != record.revision {
            return Err(AppError::Conflict);
        }
        if !request.approved {
            return Err(AppError::ApprovalRequired);
        }
        if !self.state.repo.approval_state(&record)? {
            self.state.repo.approve_execution(&record)?;
        }
        let template = Template::parse(&record.command);
        let (resolved, rendered) = if template.is_literal() {
            (record.clone(), None)
        } else {
            let rendered = template
                .render(&request.params, |name| self.secret_lookup(name))
                .map_err(template_error)?;
            let mut resolved = record.clone();
            resolved.command = rendered.command().to_owned();
            (resolved, Some(rendered))
        };
        let bindings = rendered.as_ref().map_or(&[][..], |r| r.bindings.as_slice());
        let result = if execution::needs_terminal(&resolved.command) {
            if rendered.as_ref().is_some_and(|r| r.secret_count() > 0) {
                return Err(AppError::Validation("Cannot redact vault secrets in an external terminal. Remove sudo or the secret reference.".into()));
            }
            execution::execute_terminal_bound(
                &self.state.settings.get().terminal,
                &resolved,
                "/bin/sh",
                bindings,
            )?;
            execution::RunResult {
                mode: "terminal",
                stdout: String::new(),
                stderr: String::new(),
                exit_code: None,
                truncated: false,
                timed_out: false,
            }
        } else {
            // Blocking on purpose: the caller runs this off the UI thread.
            execution::execute_bound(&resolved, bindings)?
        };
        let result = match rendered {
            Some(rendered) => redact_result(result, &rendered),
            None => result,
        };
        self.state.repo.record_usage(&record.id)?;
        Ok(result)
    }

    /// What the vault knows about one `{{secret:<name>}}` reference, without carrying more than the
    /// single value that is about to be substituted.
    ///
    /// A locked or unavailable vault is a state, not a missing secret: the caller reports it as
    /// "unlock the vault", never as "no such secret".
    fn secret_lookup(&self, name: &str) -> SecretLookup {
        let found = self.state.vault.read(|file| {
            Ok(file
                .records
                .iter()
                .filter(|record| {
                    record.kind == Kind::Secret
                        && record.name.trim().eq_ignore_ascii_case(name.trim())
                })
                .map(|record| record.value.clone())
                .collect::<Vec<_>>())
        });
        match found {
            Ok(values) if values.len() == 1 => SecretLookup::Found(values[0].clone()),
            Ok(values) if values.is_empty() => SecretLookup::Missing,
            Ok(_) => SecretLookup::Ambiguous,
            Err(AppError::Locked) | Err(AppError::VaultUnavailable(_)) => SecretLookup::Locked,
            Err(_) => SecretLookup::Missing,
        }
    }

    /// An http(s) link from a URL field, and nothing else.
    pub fn open_url(&self, url: String) -> AppResult<()> {
        let url = crate::services::validated_openable_url(&url)?;
        std::process::Command::new("xdg-open")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|error| AppError::Other(format!("could not open the browser: {error}")))
    }
}

/// A locked vault keeps its own error kind, so a window can offer Unlock instead of reading a
/// sentence; every other template problem is a validation message naming the placeholder.
fn template_error(error: TemplateError) -> AppError {
    if error.is_locked() {
        AppError::Locked
    } else {
        AppError::Validation(error.to_string())
    }
}

/// The last thing between a finished process and the window: every resolved secret value is
/// replaced in both captured streams.
fn redact_result(mut result: execution::RunResult, rendered: &Rendered) -> execution::RunResult {
    rendered.redact_output(&mut result.stdout, &mut result.stderr);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Fixture;

    #[test]
    fn command_output_is_capped_at_what_execution_was_allowed_to_capture() {
        let fixture = Fixture::new("copy-output");
        let actions = LibraryActions::new(fixture.state.clone(), "9.9.9");
        assert_eq!(
            actions
                .copy_command_output(String::new())
                .unwrap_err()
                .to_string(),
            "command output is empty or too large to copy"
        );
        let too_big = "x".repeat(MAX_COPYABLE_OUTPUT + 1);
        assert!(actions.copy_command_output(too_big).is_err());
        // Right at the cap the size check passes; only the clipboard itself may object, and a
        // container with no display server is exactly where that happens. Either outcome is a pass
        // as long as the refusal is not the size rule.
        let at_cap = "x".repeat(MAX_COPYABLE_OUTPUT);
        if let Err(error) = actions.copy_command_output(at_cap) {
            assert!(
                !error.to_string().contains("too large"),
                "the cap is inclusive: {error}"
            );
        }
    }

    #[test]
    fn an_unapproved_or_stale_run_never_reaches_a_process() {
        let fixture = Fixture::new("run");
        fixture.seed_command("echo", "Shell", "echo hi", &[]);
        let actions = LibraryActions::new(fixture.state.clone(), "9.9.9");
        assert_eq!(
            actions
                .run_command(RunRequest {
                    id: "echo".into(),
                    expected_revision: 1,
                    approved: false,
                    ..Default::default()
                })
                .expect_err("an unapproved run never reaches a process")
                .to_string(),
            "running this command needs explicit approval for the saved version"
        );
        assert_eq!(
            actions
                .run_command(RunRequest {
                    id: "echo".into(),
                    expected_revision: 9,
                    approved: true,
                    ..Default::default()
                })
                .expect_err("a stale revision is refused before anything is spawned")
                .to_string(),
            "this entry was changed elsewhere; reload it before saving"
        );
        assert_eq!(
            actions
                .run_command(RunRequest {
                    id: "absent".into(),
                    expected_revision: 0,
                    approved: true,
                    ..Default::default()
                })
                .expect_err("a missing entry is a missing entry")
                .to_string(),
            "entry not found"
        );
    }

    fn run(
        actions: &LibraryActions,
        id: &str,
        params: &[(&str, &str)],
    ) -> AppResult<execution::RunResult> {
        actions.run_command(RunRequest {
            id: id.into(),
            expected_revision: 1,
            approved: true,
            params: params
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
        })
    }

    #[test]
    fn shell_metacharacters_stay_literal_in_all_three_quoting_styles() {
        let fixture = Fixture::new("run-quoted");
        let value = r#"it's "quoted" $(printf expanded); *"#;
        fixture.seed_secret("token", value);
        fixture.seed_command(
            "quoted",
            "Shell",
            r#"printf '%s\n' {{name}} '{{name}}' "prefix {{name}}" "{{secret:token}}" "#,
            &[],
        );
        let actions = LibraryActions::new(fixture.state.clone(), "9.9.9");
        let result = run(&actions, "quoted", &[("name", "a'b $(printf expanded); *")]).unwrap();
        assert_eq!(result.stdout, "a'b $(printf expanded); *\na'b $(printf expanded); *\nprefix a'b $(printf expanded); *\n[REDACTED]\n");
        fixture.seed_command("unsafe", "Shell", "sudo echo {{secret:token}}", &[]);
        assert!(run(&actions, "unsafe", &[])
            .unwrap_err()
            .to_string()
            .contains("external terminal"));
    }

    #[test]
    fn a_parameterised_command_runs_with_the_supplied_values() {
        let fixture = Fixture::new("run-params");
        fixture.seed_command("greet", "Shell", "printf 'hello %s' '{{name:world}}'", &[]);
        let actions = LibraryActions::new(fixture.state.clone(), "9.9.9");
        let result = run(&actions, "greet", &[]).expect("defaulted run");
        assert_eq!(result.stdout, "hello world");
        let result = run(&actions, "greet", &[("name", "synthetic-person")]).expect("run");
        assert_eq!(result.stdout, "hello synthetic-person");
        // The stored command is still the template: only the local clone was resolved.
        let (record, _, _) = fixture
            .state
            .repo
            .get_command("greet")
            .expect("read")
            .expect("present");
        assert_eq!(record.command, "printf 'hello %s' '{{name:world}}'");
    }

    #[test]
    fn a_parameter_that_needs_a_value_is_refused_before_a_process_starts() {
        let fixture = Fixture::new("run-param-missing");
        fixture.seed_command("greet", "Shell", "printf '%s' '{{name}}'", &[]);
        let actions = LibraryActions::new(fixture.state.clone(), "9.9.9");
        assert_eq!(
            run(&actions, "greet", &[])
                .expect_err("no value and no default")
                .to_string(),
            "the parameter “name” needs a value"
        );
        assert_eq!(
            run(&actions, "greet", &[("name", "moon")])
                .expect("a free-text value")
                .stdout,
            "moon"
        );
    }

    #[test]
    fn a_secret_template_reads_the_vault_and_redacts_both_streams() {
        let fixture = Fixture::new("run-secret");
        fixture.seed_secret("Registry Token", "synthetic-value-1");
        fixture.seed_command(
            "auth",
            "Shell",
            "printf '{{secret:registry token}}'; printf 'warn {{secret:REGISTRY TOKEN}}' >&2",
            &[],
        );
        let actions = LibraryActions::new(fixture.state.clone(), "9.9.9");
        let result = run(&actions, "auth", &[]).expect("run");
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(result.stdout, "[REDACTED]");
        assert_eq!(result.stderr, "warn [REDACTED]");
        assert!(!result.stdout.contains("synthetic-value-1"));
        assert!(!result.stderr.contains("synthetic-value-1"));
        // Nothing that was resolved is written back over the saved template.
        let (record, _, _) = fixture
            .state
            .repo
            .get_command("auth")
            .expect("read")
            .expect("present");
        assert!(record.command.contains("{{secret:registry token}}"));
    }

    #[test]
    fn a_locked_vault_blocks_a_secret_run_instead_of_reporting_a_missing_secret() {
        let fixture = Fixture::new("run-secret-locked");
        fixture.seed_secret("Registry Token", "synthetic-value-1");
        fixture.seed_command("auth", "Shell", "printf '{{secret:Registry Token}}'", &[]);
        fixture.state.vault.lock().expect("lock");
        let actions = LibraryActions::new(fixture.state.clone(), "9.9.9");
        let error = run(&actions, "auth", &[]).expect_err("the vault is locked");
        assert_eq!(error.to_string(), "the vault is locked");
        assert_eq!(error.code(), "locked");
    }

    #[test]
    fn a_missing_or_ambiguous_secret_is_named_without_reading_anything() {
        let fixture = Fixture::new("run-secret-lookup");
        fixture.seed_command("missing", "Shell", "printf '{{secret:absent-token}}'", &[]);
        fixture.seed_secret("duplicate-token", "synthetic-one");
        fixture.seed_secret("duplicate-token", "synthetic-two");
        fixture.seed_command(
            "ambiguous",
            "Shell",
            "printf '{{secret:duplicate-token}}'",
            &[],
        );
        let actions = LibraryActions::new(fixture.state.clone(), "9.9.9");
        let error = run(&actions, "missing", &[]).expect_err("no such secret");
        assert_eq!(
            error.to_string(),
            "no secret named “absent-token” was found"
        );
        assert_eq!(error.code(), "validation");
        let error = run(&actions, "ambiguous", &[]).expect_err("two secrets share a name");
        assert_eq!(
            error.to_string(),
            "more than one secret is named “duplicate-token”; rename one so it is unambiguous"
        );
        // Neither message may carry either value.
        assert!(!error.to_string().contains("synthetic"));
    }

    #[test]
    fn a_command_without_placeholders_runs_exactly_as_before() {
        let fixture = Fixture::new("run-plain");
        fixture.seed_command(
            "plain",
            "Shell",
            "printf 'hello'; printf 'warning' >&2; exit 4",
            &[],
        );
        let actions = LibraryActions::new(fixture.state.clone(), "9.9.9");
        let result = run(&actions, "plain", &[("ignored", "value")]).expect("run");
        assert_eq!(result.stdout, "hello");
        assert_eq!(result.stderr, "warning");
        assert_eq!(result.exit_code, Some(4));
    }

    #[test]
    fn only_an_http_or_https_link_is_handed_to_the_opener() {
        let fixture = Fixture::new("open-url");
        let actions = LibraryActions::new(fixture.state.clone(), "9.9.9");
        for rejected in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "-file=/tmp/evil",
        ] {
            assert_eq!(
                actions.open_url(rejected.into()).unwrap_err().to_string(),
                "only http(s) links can be opened"
            );
        }
    }
}
