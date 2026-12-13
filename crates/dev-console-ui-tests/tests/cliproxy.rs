use dev_console_core::cliproxy::{
    CliproxyLimits, CliproxyUsageResponse, ResetCreditOutcome, ResetCreditResult, ResetCredits,
};
use dev_console_core::error::AppResult;
use dev_console_core::models::{Kind, WindowIntent};
use dev_console_core::services::AppEvent;
use dev_console_desktop::library::usage::Sources;
use dev_console_ui_tests::Profile;
use rune::Tx;

/// Synthetic reads, so a refresh here never touches the owner's transcripts or the network.
fn fake_sources() -> Sources {
    fn local(_: Option<String>, _: Option<String>) -> AppResult<CliproxyUsageResponse> {
        Ok(dev_console_ui_tests::usage_fixture())
    }
    fn limits() -> CliproxyLimits {
        dev_console_ui_tests::usage_fixture().limits_snapshot()
    }
    Sources {
        local,
        limits,
        redeem: no_redeem,
        set_disabled: no_control,
        clear_cooldown: no_cooldown,
    }
}

fn no_redeem(_: &str, _: &str) -> AppResult<ResetCreditResult> {
    panic!("a test that never confirms a reset spent a credit")
}

fn no_control(_: &str, _: bool) -> AppResult<()> {
    panic!("a test that never presses Enable or Disable wrote an auth file")
}

fn no_cooldown(_: &str) -> AppResult<()> {
    panic!("a test that never clears a cooldown called the proxy")
}

#[test]
fn usage_navigation_refresh_and_return_to_commands() {
    let profile = Profile::new("usage-tabs");
    let mut stage = profile.library();
    stage.apply(|s| {
        s.usage_sources = fake_sources();
        s.usage.data = Some(dev_console_ui_tests::usage_fixture());
    });
    assert!(stage.press("tab-cliproxy"));
    assert!(stage.state().usage.open);
    assert!(stage.has("usage-chart"));
    // The T3 Code sections: figures beside the chart, totals, the type share and the table.
    for key in [
        "usage-header",
        "usage-overview",
        "usage-provider-codex",
        "usage-totals",
        "usage-type-share",
        "usage-breakdown",
        "usage-model-row-0",
        "usage-model-row-1",
    ] {
        assert!(stage.has(key), "{key} is missing");
    }
    assert!(!stage.has("usage-chart-tooltip"));
    stage.apply(|s| s.usage.hover = Some(6));
    assert!(stage.has("usage-chart-tooltip"));
    stage.apply(|s| s.usage.hover = None);
    assert!(stage.press("usage-metric-1"));
    assert_eq!(stage.state().usage.metric, 1);
    assert!(stage.press("usage-window-1"));
    assert_eq!(stage.state().usage.days, 1);
    assert!(stage.press("usage-time"));
    assert!(stage.state().usage.by_time);
    assert!(stage.press("usage-metric-2"));
    assert!(stage.has("cliproxy-limits"));
    assert!(stage.has("usage-limit-0-session"));
    assert!(stage.has("usage-limit-1-session"));
    assert_eq!(
        stage.text_of("usage-account-0").as_deref(),
        Some("synthetic@example.com")
    );
    assert_eq!(
        stage.text_of("usage-account-1").as_deref(),
        Some("second@example.com")
    );
    assert!(!stage.has("usage-periods"));
    assert!(!stage.has("usage-chart"));
    assert!(stage.press("usage-refresh"));
    assert!(!stage.state().usage.busy);
    assert!(stage.press("tab-commands"));
    assert!(!stage.state().usage.open);
    assert!(!stage.has("cliproxy-usage"));
}

#[test]
fn unsaved_draft_blocks_usage_navigation() {
    let profile = Profile::new("usage-unsaved");
    let mut stage = profile.library();
    stage.apply(|s| s.start_new());
    // Existing editor field behavior is covered by editor tests; use its public draft.
    stage.apply(|s| {
        if let Some(e) = &mut s.editing {
            e.name = rune::TextEdit::new("unsaved");
        }
    });
    stage.apply(|s| s.open_usage());
    assert!(!stage.state().usage.open);
    assert!(stage.state().editing.is_some());
}

#[test]
fn cli_proxy_is_a_tab_and_keeps_the_library_sidebar() {
    let profile = Profile::new("usage-sidebar");
    let id = profile.command("deploy", "echo deploy");
    let mut stage = profile.library();
    stage.apply(|s| s.usage.data = Some(dev_console_ui_tests::usage_fixture()));
    stage.press_ctrl('3');
    assert!(stage.state().usage.open);
    // The sidebar is the one Commands shows, with CLI Proxy beside the other two tabs.
    for key in [
        "tab-commands",
        "tab-secrets",
        "tab-cliproxy",
        "tab-search",
        "import-project",
        "open-environment",
        &format!("entry-row-{id}"),
    ] {
        assert!(stage.has(key), "{key} is missing beside the dashboard");
    }
    assert!(stage.has("cliproxy-usage"));
    // Choosing an entry leaves the dashboard for its details.
    assert!(stage.press(&format!("entry-row-{id}")));
    assert!(!stage.state().usage.open);
    assert!(!stage.has("cliproxy-usage"));
}

#[test]
fn a_narrow_window_shows_the_dashboard_alone_with_a_way_back() {
    let profile = Profile::new("usage-narrow");
    let mut stage = profile.library();
    stage.apply(|s| s.set_width(600.0));
    stage.apply(|s| s.usage.data = Some(dev_console_ui_tests::usage_fixture()));
    assert!(stage.press("tab-cliproxy"));
    assert!(stage.has("cliproxy-usage"));
    assert!(!stage.has("list-pane"));
    assert!(stage.press("back-to-list"));
    assert!(!stage.state().usage.open);
    assert!(stage.has("list-pane"));
}

#[test]
fn opening_an_entry_from_outside_leaves_the_dashboard() {
    let profile = Profile::new("usage-intent");
    let id = profile.command("deploy", "echo deploy");
    let mut stage = profile.library();
    stage.apply(|s| s.usage.data = Some(dev_console_ui_tests::usage_fixture()));
    assert!(stage.press("tab-cliproxy"));
    let intent = WindowIntent {
        action: "show",
        kind: Kind::Command,
        entry_id: Some(id.clone()),
    };
    stage.apply(|s| s.on_event(&AppEvent::WindowIntent(intent), &mut Tx::default()));
    assert!(!stage.state().usage.open);
    assert!(!stage.has("cliproxy-usage"));
    assert_eq!(stage.state().selected_id.as_deref(), Some(id.as_str()));
}

#[test]
fn pending_history_never_draws_zero_totals() {
    let profile = Profile::new("usage-loading");
    let mut stage = profile.library();
    // Hold the initial read pending, as a slow disk would.
    stage.apply(|s| {
        s.usage.busy = true;
        s.open_usage();
    });
    assert!(stage.has("usage-loading"));
    assert!(!stage.has("usage-overview"));
    assert!(!stage.has("usage-totals"));
    assert!(!stage.shows("$0.00"));
    stage.apply(|s| {
        s.usage.busy = false;
        s.usage.error = Some("Synthetic read failure".into());
    });
    assert!(stage.shows("Synthetic read failure"));
    assert!(!stage.has("usage-totals"));
    stage.apply(|s| {
        s.usage.error = None;
        s.usage.data = Some(dev_console_ui_tests::usage_fixture());
    });
    assert!(stage.has("usage-totals"));
    assert!(stage.has("usage-model-row-0"));
    assert!(!stage.has("usage-loading"));
}

#[test]
fn local_totals_are_visible_while_online_limits_are_pending() {
    let profile = Profile::new("usage-local-first");
    let mut stage = profile.library();
    stage.apply(|s| {
        let mut data = dev_console_ui_tests::usage_fixture();
        data.accounts.clear();
        s.usage.data = Some(data);
        s.usage.limits_busy = true;
        s.open_usage();
    });
    assert!(stage.has("usage-totals"));
    assert!(stage.has("usage-model-row-0"));
    assert!(stage.press("usage-metric-2"));
    assert!(stage.shows("Loading Codex limits…"));
    assert!(!stage.shows("Codex reports no subscription limits."));
    stage.apply(|s| {
        s.usage.limits_busy = false;
        s.usage.data.as_mut().unwrap().limits_error = Some("Synthetic network timeout".into());
    });
    assert!(stage.shows("Synthetic network timeout"));
    assert!(stage.press("usage-metric-0"));
    assert!(stage.has("usage-model-row-0"));
    // A refresh keeps the previous totals instead of flashing back to zero.
    stage.apply(|s| s.usage.busy = true);
    assert!(stage.has("usage-totals"));
    assert!(!stage.has("usage-loading"));
}

#[test]
fn refresh_on_the_limits_tab_reads_only_limits() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static LOCAL: AtomicUsize = AtomicUsize::new(0);
    static ONLINE: AtomicUsize = AtomicUsize::new(0);
    fn local(_: Option<String>, _: Option<String>) -> AppResult<CliproxyUsageResponse> {
        LOCAL.fetch_add(1, Ordering::SeqCst);
        Ok(dev_console_ui_tests::usage_fixture())
    }
    fn limits() -> CliproxyLimits {
        ONLINE.fetch_add(1, Ordering::SeqCst);
        let mut data = dev_console_ui_tests::usage_fixture();
        data.accounts[0].limits.as_mut().unwrap().plan = Some("refreshed".into());
        data.limits_snapshot()
    }
    let profile = Profile::new("usage-limits-only");
    let mut stage = profile.library();
    stage.apply(|s| {
        s.usage_sources = Sources {
            local,
            limits,
            redeem: no_redeem,
            set_disabled: no_control,
            clear_cooldown: no_cooldown,
        };
        s.usage.data = Some(dev_console_ui_tests::usage_fixture());
        s.open_usage();
        s.usage.metric = 2;
    });
    assert!(stage.press("usage-refresh"));
    // The Limits tab shows limits, so its refresh must not rescan local history.
    assert_eq!(
        LOCAL.load(Ordering::SeqCst),
        0,
        "limits refresh rescanned history"
    );
    assert_eq!(ONLINE.load(Ordering::SeqCst), 1);
    assert!(!stage.state().usage.limits_busy);
    assert_eq!(
        stage.state().usage.data.as_ref().unwrap().accounts[0]
            .limits
            .as_ref()
            .unwrap()
            .plan
            .as_deref(),
        Some("refreshed")
    );
    // Cost and Tokens still refresh both halves.
    stage.apply(|s| s.usage.metric = 0);
    assert!(stage.press("usage-refresh"));
    assert_eq!(LOCAL.load(Ordering::SeqCst), 1);
    assert_eq!(ONLINE.load(Ordering::SeqCst), 2);
}

#[test]
fn banked_reset_credits_are_spent_only_after_confirmation() {
    use std::sync::Mutex;
    static REDEEMED: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
    fn with_credits() -> CliproxyUsageResponse {
        let mut data = dev_console_ui_tests::usage_fixture();
        data.accounts[0].limits.as_mut().unwrap().reset_credits = Some(ResetCredits {
            available_count: 1,
            next_credit_id: Some("synthetic-credit-first".into()),
            next_expires_at: None,
        });
        data.accounts[1].limits.as_mut().unwrap().reset_credits = Some(ResetCredits {
            available_count: 2,
            next_credit_id: Some("synthetic-credit-second".into()),
            next_expires_at: None,
        });
        data
    }
    fn local(_: Option<String>, _: Option<String>) -> AppResult<CliproxyUsageResponse> {
        Ok(with_credits())
    }
    fn limits() -> CliproxyLimits {
        with_credits().limits_snapshot()
    }
    fn redeem(account_id: &str, credit_id: &str) -> AppResult<ResetCreditResult> {
        REDEEMED
            .lock()
            .unwrap()
            .push((account_id.to_string(), credit_id.to_string()));
        Ok(ResetCreditResult {
            outcome: ResetCreditOutcome::NothingToReset,
            warning: None,
        })
    }
    let profile = Profile::new("usage-reset-credits");
    let mut stage = profile.library();
    stage.apply(|s| {
        s.usage_sources = Sources {
            local,
            limits,
            redeem,
            set_disabled: no_control,
            clear_cooldown: no_cooldown,
        };
        s.usage.data = Some(with_credits());
        s.open_usage();
    });
    assert!(stage.press("usage-metric-2"));
    assert!(stage.has("usage-reset-credits-0"));
    assert!(stage.has("usage-reset-credits-1"));
    assert!(stage.shows("2 reset credits banked"));
    assert!(stage.press("usage-use-reset-1"));
    assert!(stage.has("reset-dialog"));
    assert!(stage.shows("second@example.com"));
    assert!(stage.press("cancel-reset"));
    assert!(!stage.has("reset-dialog"));
    assert!(REDEEMED.lock().unwrap().is_empty());
    assert!(stage.press("usage-use-reset-1"));
    assert!(stage.press("confirm-reset"));
    assert!(!stage.has("reset-dialog"));
    assert_eq!(
        *REDEEMED.lock().unwrap(),
        [(
            "codex-synthetic-2.json".to_string(),
            "synthetic-credit-second".to_string()
        )]
    );
    // The backend's answer is shown on the account that redeemed the credit.
    assert!(!stage.has("usage-reset-message-0"));
    assert!(stage.has("usage-reset-message-1"));
    assert!(stage.shows("Nothing to reset right now."));
}

#[test]
fn an_account_without_credits_says_so_and_offers_no_reset() {
    let profile = Profile::new("usage-no-credits");
    let mut stage = profile.library();
    stage.apply(|s| {
        let mut data = dev_console_ui_tests::usage_fixture();
        data.accounts[0].limits.as_mut().unwrap().reset_credits = Some(ResetCredits {
            available_count: 0,
            next_credit_id: None,
            next_expires_at: None,
        });
        s.usage.data = Some(data);
        s.open_usage();
        s.usage.metric = 2;
    });
    assert!(stage.shows("No reset credits banked"));
    assert!(!stage.has("usage-use-reset-0"));
}

#[test]
fn one_failing_account_does_not_hide_other_connected_accounts() {
    let profile = Profile::new("usage-partial-error");
    let mut stage = profile.library();
    stage.apply(|s| {
        let mut data = dev_console_ui_tests::usage_fixture();
        data.accounts[0].limits = None;
        data.accounts[0].limits_error =
            Some("Codex limits: the Codex token was rejected (401)".into());
        s.usage.data = Some(data);
        s.open_usage();
        s.usage.metric = 2;
    });
    assert_eq!(
        stage.text_of("usage-account-0").as_deref(),
        Some("synthetic@example.com")
    );
    assert!(stage.shows("the Codex token was rejected (401)"));
    assert_eq!(
        stage.text_of("usage-account-1").as_deref(),
        Some("second@example.com")
    );
    assert!(stage.has("usage-limit-1-session"));
}

/// Accounts carry a live badge, can be enabled/disabled from the Limits view, and offer to clear
/// a cooldown the proxy reports. Every callback here is synthetic.
#[test]
fn accounts_can_be_enabled_disabled_and_their_cooldown_cleared() {
    use dev_console_core::cliproxy::ProxyAccountStatus;
    use std::sync::Mutex;
    static TOGGLED: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());
    static CLEARED: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn data() -> CliproxyUsageResponse {
        let mut data = dev_console_ui_tests::usage_fixture();
        // The first account is disabled in the proxy: no limits, and an Enable button.
        data.accounts[0].account.disabled = true;
        data.accounts[0].limits = None;
        // The second is in a cooldown the proxy reports.
        data.accounts[1].proxy = Some(ProxyAccountStatus {
            disabled: false,
            unavailable: true,
            quota_exceeded: true,
            status_message: Some("quota used up".into()),
            next_retry_after: None,
        });
        data
    }
    fn local(_: Option<String>, _: Option<String>) -> AppResult<CliproxyUsageResponse> {
        Ok(data())
    }
    fn limits() -> CliproxyLimits {
        data().limits_snapshot()
    }
    fn set_disabled(account_id: &str, disabled: bool) -> AppResult<()> {
        TOGGLED
            .lock()
            .unwrap()
            .push((account_id.to_string(), disabled));
        Ok(())
    }
    fn clear_cooldown(account_id: &str) -> AppResult<()> {
        CLEARED.lock().unwrap().push(account_id.to_string());
        Ok(())
    }

    let profile = Profile::new("usage-account-controls");
    let mut stage = profile.library();
    stage.apply(|s| {
        s.usage_sources = Sources {
            local,
            limits,
            redeem: no_redeem,
            set_disabled,
            clear_cooldown,
        };
        s.usage.data = Some(data());
        s.open_usage();
        s.usage.metric = 2;
    });

    // The header badge follows the proxy's view.
    for key in ["usage-status-0", "usage-status-1"] {
        assert!(stage.has(key), "{key} is missing");
    }
    assert!(stage.shows("Disabled"));
    assert!(stage.shows("Cooldown"));
    assert!(stage.shows("routing around this account"));
    // A disabled account says why it has no limits and offers Enable, not a cooldown action.
    assert!(stage.press("usage-toggle-disabled-0"));
    assert!(
        stage.text_inside("usage-toggle-disabled-0"),
        "the control names its action"
    );
    assert_eq!(
        *TOGGLED.lock().unwrap(),
        [("codex-synthetic-1.json".to_string(), false)],
        "Enable sends disabled = false for the chosen account"
    );
    assert!(stage.shows("Enabled. Its limits will be read again."));

    // The cooling account offers Clear cooldown, which asks the proxy for that account only.
    assert!(stage.press("usage-clear-cooldown-1"));
    assert_eq!(
        *CLEARED.lock().unwrap(),
        ["codex-synthetic-2.json".to_string()]
    );
    assert!(stage.shows("Cooldown cleared. The proxy will route to this account again."));
    // A successful action re-reads the limits.
    assert!(!stage.state().usage.limits_busy);
}

#[test]
fn refresh_keeps_an_account_awaiting_sign_in_beside_healthy_limits() {
    let profile = Profile::new("usage-token-missing");
    let mut stage = profile.library();
    stage.apply(|s| {
        s.usage_sources = fake_sources();
        s.usage_sources.limits = || {
            let mut data = dev_console_ui_tests::usage_fixture();
            data.accounts[0].limits = None;
            data.accounts[0].limits_error =
                Some("No access token. Sign in again through CLI Proxy.".into());
            data.limits_snapshot()
        };
        s.usage.data = Some(dev_console_ui_tests::usage_fixture());
        s.open_usage();
        s.usage.metric = 2;
        s.refresh_limits();
    });
    assert!(stage.shows("Sign in again"));
    assert!(stage.has("usage-toggle-disabled-0"));
    assert!(stage.has("usage-limit-1-session"));
    assert!(stage.shows("second@example.com"));
}
