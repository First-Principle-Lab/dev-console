//! Codex usage for the CLI Proxy tab (read-only history, plus one explicit account action).
//!
//! Two data sources, both local-first:
//!
//!   1. the ChatGPT/Codex backend (`https://chatgpt.com/backend-api/wham/usage`), called with the
//!      OAuth access tokens CLIProxyAPI already stores under `~/.cli-proxy-api/codex-*.json` - the
//!      same upstream T3 Code reads rate limits from, and the same credentials the user's proxy
//!      routes through. Every non-disabled Codex account in that folder is read and shown by
//!      default. Each account's banked reset credits, and their expiries, come from
//!      `/wham/rate-limit-reset-credits`, read the way T3 Code reads them;
//!   2. the Codex CLI's own session transcripts (`~/.codex/sessions/**/*.jsonl`), whose
//!      `token_usage_record` events carry per-response token counts. These feed the cost and token
//!      graphs; prices are applied on the frontend so the estimate stays inspectable. Only
//!      sessions whose `session_meta` names the proxy as `model_provider` count: a session on
//!      Codex's own login is not proxy usage. Transcripts do not say which proxy account served
//!      them, so this is the proxy's usage on this machine, not one account's.
//!
//! `redeem_reset_credit` is the one write: it spends one listed reset credit, after the UI has
//! asked for confirmation, with the same request id T3 Code would send for that credit. The
//! backend decides whether a reset happened. Like T3 Code, it then clears the proxy's cooldown for
//! the account through CLIProxyAPI's management API (`reset-quota`), so the proxy routes to it
//! again at once. That needs the proxy's management key, which lives in the system keyring
//! (`dev-console cliproxy set-management-key`); without it the reset still happens, and the
//! result says the cooldown was left alone.
//!
//! Nothing here logs, prints or stores the access token or the management key: both are sent to
//! curl over stdin, never in process arguments.
//!
//! Every Codex auth file is discovered, disabled ones included, so the Limits view can show them
//! and offer to re-enable them. Disabled accounts skip the upstream limits request. When the
//! management key is stored, one `auth-files` read adds the proxy's live status for each account
//! (disabled, cooldown/unavailable, why, and when it retries). That read is optional: no key, or a
//! proxy that is not answering, leaves the limits exactly as before.
//!
//! Two account controls write: [`set_account_disabled`] flips `"disabled"` in the account's auth
//! file (atomically, 0600, every other field untouched) and [`clear_account_cooldown`] asks the
//! proxy to drop the account's cooldown. Neither ever reads a token into a log.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::error::{AppError, AppResult};

const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const RESET_CREDITS_URL: &str = "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";
const RESET_CREDITS_CONSUME_URL: &str =
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume";
/// T3 Code's UUIDv5 namespace for redeem request ids. The id is derived from the account and the
/// credit, so a retry, or the same credit pressed in T3 Code, is deduplicated by the backend.
const CREDIT_REDEEM_NAMESPACE: uuid::Uuid = uuid::Uuid::from_bytes([
    0x6f, 0x1c, 0x2a, 0x9e, 0x2d, 0x4b, 0x4c, 0x1e, 0x9a, 0x7f, 0x3b, 0x8d, 0x5e, 0x0c, 0x1a, 0x42,
]);
/// CLIProxyAPI's management API at the proxy's default local address.
const MANAGEMENT_URL: &str = "http://127.0.0.1:8317/v0/management";
const FIVE_HOURS_MINS: i64 = 5 * 60;
const WEEK_MINS: i64 = 7 * 24 * 60;
const MONTH_MINS: i64 = 30 * 24 * 60;
/// The `model_provider` Codex records for a session routed through CLIProxyAPI.
const PROXY_PROVIDER: &str = "cliproxy";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliproxyUsageResponse {
    /// Every connected Codex account under `~/.cli-proxy-api`, each with its own limits and error.
    pub accounts: Vec<AccountLimits>,
    /// Set when accounts themselves could not be discovered (for example no auth files exist).
    pub limits_error: Option<String>,
    pub records: Vec<UsageRecord>,
}

impl CliproxyUsageResponse {
    /// The accounts and limits half, without the local history.
    pub fn limits_snapshot(&self) -> CliproxyLimits {
        CliproxyLimits {
            accounts: self.accounts.clone(),
            limits_error: self.limits_error.clone(),
        }
    }

    pub fn apply_limits(&mut self, limits: CliproxyLimits) {
        self.accounts = limits.accounts;
        self.limits_error = limits.limits_error;
    }
}

/// Every connected Codex account and its subscription limits, read without scanning transcripts.
#[derive(Debug, Clone, Default)]
pub struct CliproxyLimits {
    pub accounts: Vec<AccountLimits>,
    pub limits_error: Option<String>,
}

/// One connected Codex account's limits and independent error state.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountLimits {
    pub account: Account,
    pub limits: Option<LimitLimits>,
    pub limits_error: Option<String>,
    /// The proxy's own view of the account, when a management key is stored and the proxy
    /// answers. `None` means the limits were read without that extra source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxyAccountStatus>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    /// The auth file name CLIProxyAPI uses as the account id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub email: Option<String>,
    pub plan: Option<String>,
    /// Disabled in the proxy: still listed here so it can be re-enabled from Dev Console.
    #[serde(default)]
    pub disabled: bool,
}

/// What CLIProxyAPI's management API says about one auth file, when its key is stored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyAccountStatus {
    pub disabled: bool,
    /// The proxy is routing around the account (a cooldown, an error or an exhausted quota).
    #[serde(default)]
    pub unavailable: bool,
    #[serde(default)]
    pub quota_exceeded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
    /// When the proxy will try the account again, as RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_retry_after: Option<String>,
}

impl ProxyAccountStatus {
    /// Reads one `auth-files` entry. The proxy's field names have moved between versions, so the
    /// usual spellings are all accepted and an entry with none of them is simply "active".
    pub fn from_file(file: &Value) -> Self {
        let text = |key: &str| file.get(key).and_then(Value::as_str);
        let flag = |key: &str| file.get(key).and_then(Value::as_bool);
        let status = text("status")
            .or_else(|| text("state"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let status_says = |word: &str| status.split(['_', ' ', '-']).any(|part| part == word);
        let disabled = flag("disabled").unwrap_or_else(|| status_says("disabled"));
        let quota_exceeded = flag("quota_exceeded")
            .unwrap_or_else(|| status_says("quota") || status.contains("quota_exceeded"));
        let unavailable = flag("unavailable").unwrap_or_else(|| {
            quota_exceeded
                || status.contains("rate_limited")
                || ["unavailable", "cooldown", "error", "exhausted"]
                    .iter()
                    .any(|word| status_says(word))
        });
        let status_message = text("status_message")
            .or_else(|| text("message"))
            .or_else(|| text("error"))
            .filter(|message| !message.trim().is_empty())
            .map(str::to_string);
        let next_retry_after = file
            .get("next_retry_after")
            .or_else(|| file.get("next_retry_at"))
            .and_then(|value| match value {
                Value::String(text) => Some(text.clone()),
                // Epoch seconds, the other shape the proxy has used.
                Value::Number(number) => number.as_f64().and_then(iso_from_epoch_seconds),
                _ => None,
            });
        Self {
            disabled,
            unavailable,
            quota_exceeded,
            status_message,
            next_retry_after,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitLimits {
    pub checked_at: String,
    pub plan: Option<String>,
    pub windows: Vec<LimitWindow>,
    pub reset_credits: Option<ResetCredits>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitWindow {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub used_percent: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_duration_mins: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResetCredits {
    pub available_count: u64,
    /// The credit a reset spends: the one that expires soonest.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_credit_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_expires_at: Option<String>,
}

/// What the backend did when the account spent a reset credit. The wire codes are snake_case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ResetCreditOutcome {
    Reset,
    NothingToReset,
    NoCredit,
    AlreadyRedeemed,
}

impl ResetCreditOutcome {
    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "reset" => Some(Self::Reset),
            "nothing_to_reset" => Some(Self::NothingToReset),
            "no_credit" => Some(Self::NoCredit),
            "already_redeemed" => Some(Self::AlreadyRedeemed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetCreditResult {
    pub outcome: ResetCreditOutcome,
    /// Set when the credit was spent but the proxy's cooldown for the account was not cleared.
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageRecord {
    pub ts: String,
    pub session: String,
    pub model: String,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_creation_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
}

fn home() -> AppResult<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| AppError::Other("HOME is not set".to_string()))
}

fn iso_from_epoch_seconds(value: f64) -> Option<String> {
    let secs = value as i64;
    if !value.is_finite() || secs <= 0 {
        return None;
    }
    OffsetDateTime::from_unix_timestamp(secs)
        .ok()?
        .format(&Rfc3339)
        .ok()
}

fn iso_now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default()
}

/// `kind`/`label` follow T3's codex window mapping: 5-hour and shorter windows
/// are a session, anything past a week is weekly or monthly.
fn kind_for_duration(mins: i64) -> (&'static str, &'static str) {
    if mins >= MONTH_MINS {
        ("monthly", "Monthly")
    } else if mins >= WEEK_MINS {
        ("weekly", "Weekly")
    } else {
        ("session", "Session")
    }
}

struct CodexAuth {
    /// The auth file's name, which CLIProxyAPI uses as the account id.
    id: String,
    access_token: String,
    account_id: Option<String>,
    email: Option<String>,
    plan: Option<String>,
    /// Disabled in the proxy. Its limits are not fetched; it is listed so it can be re-enabled.
    disabled: bool,
}

impl CodexAuth {
    fn to_account(&self) -> Account {
        Account {
            id: Some(self.id.clone()),
            email: self.email.clone(),
            plan: self.plan.clone(),
            disabled: self.disabled,
        }
    }
}

/// Every Codex auth file under `~/.cli-proxy-api`, disabled ones included.
fn read_codex_auths() -> AppResult<Vec<CodexAuth>> {
    read_codex_auths_in(&home()?.join(".cli-proxy-api"))
}

fn read_codex_auths_in(dir: &Path) -> AppResult<Vec<CodexAuth>> {
    let mut candidates: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|error| AppError::Other(format!("cannot list {}: {error}", dir.display())))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".json"))
        })
        .collect();
    candidates.sort();
    let mut auths = Vec::new();
    for path in candidates {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let is_codex = match value.get("type").and_then(Value::as_str) {
            Some(kind) => kind == "codex",
            None => name.starts_with("codex-"),
        };
        if !is_codex {
            continue;
        }
        let disabled = value.get("disabled").and_then(Value::as_bool) == Some(true);
        let token = value
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or_default();
        auths.push(CodexAuth {
            id: name.to_string(),
            access_token: token.to_string(),
            account_id: value
                .get("account_id")
                .and_then(Value::as_str)
                .map(str::to_string),
            email: value
                .get("email")
                .and_then(Value::as_str)
                .map(str::to_string),
            plan: value
                .get("plan_type")
                .and_then(Value::as_str)
                .map(str::to_string),
            disabled,
        });
    }
    if auths.is_empty() {
        return Err(AppError::Other(
            "no Codex auth file in ~/.cli-proxy-api; sign in through the proxy first".to_string(),
        ));
    }
    auths.sort_by(|left, right| {
        (
            left.email.is_none(),
            left.email.as_deref().unwrap_or_default().to_lowercase(),
            &left.id,
        )
            .cmp(&(
                right.email.is_none(),
                right.email.as_deref().unwrap_or_default().to_lowercase(),
                &right.id,
            ))
    });
    Ok(auths)
}

fn read_codex_auth_by_id(account_id: &str) -> AppResult<CodexAuth> {
    read_codex_auths()?
        .into_iter()
        .find(|auth| auth.id == account_id)
        .ok_or_else(|| {
            AppError::Other(format!(
                "Codex auth file {account_id} is no longer in ~/.cli-proxy-api"
            ))
        })
}

/// GET through curl, returning (status, body). curl is a hard dependency of the
/// Linux desktop already; adding an HTTP client crate for one call is not.
fn https_get(url: &str, auth: &CodexAuth) -> AppResult<(u16, String)> {
    curl(url, &codex_headers(auth), CODEX_CLIENT_HEADERS, None)
}

/// POST a JSON body through curl. The body carries only a request id and a credit id, so it can be
/// an argument; the token still travels over stdin.
fn https_post(url: &str, auth: &CodexAuth, body: &str) -> AppResult<(u16, String)> {
    curl(url, &codex_headers(auth), CODEX_CLIENT_HEADERS, Some(body))
}

/// The client headers T3 Code sends to the Codex backend.
const CODEX_CLIENT_HEADERS: &[&str] = &["OpenAI-Beta: codex-1", "Originator: Codex Desktop"];

fn codex_headers(auth: &CodexAuth) -> Vec<(&'static str, String)> {
    let mut headers = vec![("Authorization", format!("Bearer {}", auth.access_token))];
    if let Some(id) = &auth.account_id {
        headers.push(("Chatgpt-Account-Id", id.clone()));
    }
    headers
}

/// One request through curl. `secret_headers` go through curl's config on private stdin, so
/// bearer credentials never show in /proc; `headers` are not secret and are plain arguments.
fn curl(
    url: &str,
    secret_headers: &[(&str, String)],
    headers: &[&str],
    body: Option<&str>,
) -> AppResult<(u16, String)> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let quote = |value: &str| value.replace('\\', "\\\\").replace('"', "\\\"");
    let mut config = String::new();
    for (name, value) in secret_headers {
        if value.contains(['\r', '\n']) {
            return Err(AppError::Other("invalid credential header".into()));
        }
        config.push_str(&format!("header = \"{name}: {}\"\n", quote(value)));
    }
    let mut command = Command::new("curl");
    command.args([
        "-q",
        "-sS",
        "--max-time",
        "25",
        "--config",
        "-",
        "-w",
        "\n%{http_code}",
        "-H",
        "Accept: application/json",
    ]);
    for header in headers {
        command.args(["-H", header]);
    }
    if let Some(body) = body {
        command.args([
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "--data-binary",
            body,
        ]);
    }
    let mut child = command
        .arg(url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| AppError::Other("could not start request".into()))?;
    child
        .stdin
        .take()
        .ok_or_else(|| AppError::Other("request input unavailable".into()))?
        .write_all(config.as_bytes())
        .map_err(|_| AppError::Other("could not send request".into()))?;
    let output = child
        .wait_with_output()
        .map_err(|_| AppError::Other("request failed".into()))?;
    if !output.status.success() {
        return Err(AppError::Other(
            "request timed out or could not connect".into(),
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let (body, code) = match text.rsplit_once('\n') {
        Some((body, code)) => (body.to_string(), code.trim().parse::<u16>().unwrap_or(0)),
        None => (text.to_string(), 0),
    };
    Ok((code, body))
}

/// T3's codex window mapping: primary is the 5-hour session window, secondary
/// the weekly one; free/go plans report monthly windows instead.
fn codex_windows(rate_limit: &Value, plan: &str) -> Vec<LimitWindow> {
    let is_monthly_plan = plan == "free" || plan == "go";
    let fallback_mins = if is_monthly_plan {
        MONTH_MINS
    } else {
        FIVE_HOURS_MINS
    };
    let mut windows = Vec::new();
    for (id, key, fallback) in [
        ("primary", "primary_window", fallback_mins),
        ("secondary", "secondary_window", WEEK_MINS),
    ] {
        let Some(window) = rate_limit.get(key) else {
            continue;
        };
        if window.is_null() {
            continue;
        }
        let Some(used_percent) = window.get("used_percent").and_then(Value::as_f64) else {
            continue;
        };
        let duration_secs = window
            .get("limit_window_seconds")
            .and_then(Value::as_f64)
            .filter(|value| *value > 0.0);
        let window_duration_mins = duration_secs
            .map(|secs| (secs / 60.0) as i64)
            .filter(|mins| *mins > 0)
            .unwrap_or(fallback);
        let (kind, label) = kind_for_duration(window_duration_mins);
        windows.push(LimitWindow {
            id: id.to_string(),
            kind: kind.to_string(),
            label: label.to_string(),
            used_percent: used_percent.clamp(0.0, 100.0),
            window_duration_mins: Some(window_duration_mins),
            resets_at: window
                .get("reset_at")
                .and_then(Value::as_f64)
                .and_then(iso_from_epoch_seconds),
        });
    }
    windows
}

fn fetch_limits(auth: &CodexAuth) -> Result<LimitLimits, String> {
    let (status, body) = https_get(USAGE_URL, auth).map_err(|error| error.to_string())?;
    if status != 200 {
        return Err(if status == 401 {
            "the Codex token was rejected (401); refresh the sign-in through the proxy".to_string()
        } else {
            format!("the Codex usage endpoint answered {status}")
        });
    }
    let value: Value = serde_json::from_str(&body)
        .map_err(|error| format!("unreadable usage response: {error}"))?;
    let plan = value
        .get("plan_type")
        .and_then(Value::as_str)
        .map(str::to_string);
    let windows = value
        .get("rate_limit")
        .filter(|limit| !limit.is_null())
        .map(|limit| codex_windows(limit, plan.as_deref().unwrap_or_default()))
        .unwrap_or_default();
    // Like T3 Code, an unreadable credit list hides the credits rather than failing the limits.
    let reset_credits = https_get(RESET_CREDITS_URL, auth)
        .ok()
        .filter(|(status, _)| (200..300).contains(status))
        .and_then(|(_, body)| reset_credits_from(&body, OffsetDateTime::now_utc()));
    Ok(LimitLimits {
        checked_at: iso_now(),
        plan: plan.or_else(|| auth.plan.clone()),
        windows,
        reset_credits,
    })
}

/// The credits a reset can spend, as T3 Code lists them: Codex rate-limit resets that are still
/// available and not yet expired, soonest expiry first.
fn reset_credits_from(body: &str, now: OffsetDateTime) -> Option<ResetCredits> {
    let value: Value = serde_json::from_str(body).ok()?;
    let mut available: Vec<(OffsetDateTime, &str)> = value
        .get("credits")?
        .as_array()?
        .iter()
        .filter(|credit| {
            credit.get("reset_type").and_then(Value::as_str) == Some("codex_rate_limits")
                && credit.get("status").and_then(Value::as_str) == Some("available")
        })
        .filter_map(|credit| {
            let expires = credit.get("expires_at").and_then(Value::as_str)?;
            let expires = OffsetDateTime::parse(expires, &Rfc3339).ok()?;
            Some((expires, credit.get("id").and_then(Value::as_str)?))
        })
        .filter(|(expires, _)| *expires > now)
        .collect();
    available.sort();
    let next = available.first();
    Some(ResetCredits {
        available_count: available.len() as u64,
        next_credit_id: next.map(|(_, id)| id.to_string()),
        next_expires_at: next.and_then(|(expires, _)| expires.format(&Rfc3339).ok()),
    })
}

/// T3 Code's redeem request id for one credit of one account.
fn redeem_request_id(account: &str, credit_id: &str) -> String {
    uuid::Uuid::new_v5(
        &CREDIT_REDEEM_NAMESPACE,
        format!("{account}:{credit_id}").as_bytes(),
    )
    .to_string()
}

/// One request to CLIProxyAPI's management API, authorised with the stored management key.
fn management(path: &str, key: &str, body: Option<&Value>) -> Result<Value, String> {
    let body = body.map(Value::to_string);
    let (status, response) = curl(
        &format!("{MANAGEMENT_URL}/{path}"),
        &[("Authorization", format!("Bearer {key}"))],
        &["Content-Type: application/json"],
        body.as_deref(),
    )
    .map_err(|_| "the proxy is not answering on 127.0.0.1:8317".to_string())?;
    match status {
        200..=299 => serde_json::from_str(&response)
            .map_err(|_| "the proxy gave an unreadable answer".to_string()),
        401 | 403 => Err("the proxy refused the stored management key".to_string()),
        404 if path == "auth-files" => {
            Err("the proxy's management API is turned off (no secret-key)".to_string())
        }
        status => Err(format!("the proxy answered {status}")),
    }
}

/// The proxy's handle for the account a Dev Console auth file holds. CLIProxyAPI names each
/// account after its auth file.
fn proxy_auth_index(files: &Value, auth_id: &str) -> Option<String> {
    files
        .get("files")?
        .as_array()?
        .iter()
        .find(|file| {
            file.get("id").and_then(Value::as_str) == Some(auth_id)
                || file.get("name").and_then(Value::as_str) == Some(auth_id)
        })?
        .get("auth_index")?
        .as_str()
        .map(str::to_string)
}

fn stored_management_key() -> Result<String, String> {
    crate::keyring::read_secret(crate::keyring::CLIPROXY_MANAGEMENT_ACCOUNT)?.ok_or_else(|| {
        "no proxy management key is stored; run `dev-console cliproxy set-management-key`"
            .to_string()
    })
}

/// Tells the proxy the account is usable again, as T3 Code does after a reset, so it stops
/// routing around the account's cooldown.
fn reset_quota(account_id: &str) -> Result<(), String> {
    let key = stored_management_key()?;
    let files = management("auth-files", &key, None)?;
    let index = proxy_auth_index(&files, account_id)
        .ok_or_else(|| format!("the proxy does not list {account_id}"))?;
    management(
        "reset-quota",
        &key,
        Some(&serde_json::json!({ "auth_index": index })),
    )
    .map(drop)
}

fn clear_proxy_cooldown(auth: &CodexAuth) -> Result<(), String> {
    reset_quota(&auth.id)
}

/// Clears CLIProxyAPI's cooldown for `account_id`, so it routes to the account again at once.
///
/// Needs the management key from the keyring (`dev-console cliproxy set-management-key`).
pub fn clear_account_cooldown(account_id: &str) -> AppResult<()> {
    reset_quota(account_id).map_err(AppError::Other)
}

/// The auth file a proxy account id names. The id is a file name in `~/.cli-proxy-api`, and
/// anything with a path separator is refused so a caller cannot reach another file.
fn auth_file_path(dir: &Path, account_id: &str) -> AppResult<PathBuf> {
    let plain = !account_id.is_empty()
        && account_id != "."
        && account_id != ".."
        && !account_id.contains(['/', '\\', '\0']);
    if !plain {
        return Err(AppError::Validation(
            "an account id is one auth file name in ~/.cli-proxy-api".into(),
        ));
    }
    Ok(dir.join(account_id))
}

/// Enables or disables one proxy account by rewriting `"disabled"` in its auth file.
///
/// Every other field is preserved, the write is atomic, and the file stays 0600. The token in the
/// file is never read out, logged or returned.
pub fn set_account_disabled(account_id: &str, disabled: bool) -> AppResult<()> {
    set_account_disabled_in(&home()?.join(".cli-proxy-api"), account_id, disabled)
}

fn set_account_disabled_in(dir: &Path, account_id: &str, disabled: bool) -> AppResult<()> {
    let path = auth_file_path(dir, account_id)?;
    let text = std::fs::read_to_string(&path).map_err(|error| {
        AppError::Other(format!(
            "cannot read {}: {error}",
            path.file_name().unwrap_or_default().to_string_lossy()
        ))
    })?;
    let mut value: Value = serde_json::from_str(&text)
        .map_err(|_| AppError::Validation("the account's auth file is not valid JSON".into()))?;
    let object = value.as_object_mut().ok_or_else(|| {
        AppError::Validation("the account's auth file is not a JSON object".into())
    })?;
    object.insert("disabled".into(), Value::Bool(disabled));
    let mut serialized = serde_json::to_string_pretty(&value)?;
    serialized.push('\n');
    crate::paths::write_private_atomic(&path, serialized.as_bytes())
}

/// Every account the proxy lists, with its live status, keyed by both the entry's `id` and its
/// `name`. `None` whenever the key is not stored or the proxy cannot be asked: limits must never
/// depend on this.
fn proxy_statuses() -> Option<std::collections::BTreeMap<String, ProxyAccountStatus>> {
    let key = stored_management_key().ok()?;
    let files = management("auth-files", &key, None).ok()?;
    let mut statuses = std::collections::BTreeMap::new();
    for file in files.get("files")?.as_array()? {
        let status = ProxyAccountStatus::from_file(file);
        for key in ["id", "name"] {
            if let Some(id) = file.get(key).and_then(Value::as_str) {
                statuses.insert(id.to_string(), status.clone());
            }
        }
    }
    Some(statuses)
}

/// Whether a reset can also clear the proxy's cooldown: the key is stored, the proxy accepts it,
/// and it lists every enabled Codex account Dev Console reads. Answers their file names. A
/// disabled account is not required: the proxy may hide it while it is off, and it can still be
/// re-enabled from its own auth file.
pub fn check_proxy_management() -> Result<Vec<String>, String> {
    let auths: Vec<CodexAuth> = read_codex_auths()
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter(|auth| !auth.disabled)
        .collect();
    let files = management("auth-files", &stored_management_key()?, None)?;
    let missing: Vec<&str> = auths
        .iter()
        .filter(|auth| proxy_auth_index(&files, &auth.id).is_none())
        .map(|auth| auth.id.as_str())
        .collect();
    if !missing.is_empty() {
        return Err(format!("the proxy does not list {}", missing.join(", ")));
    }
    Ok(auths.into_iter().map(|auth| auth.id).collect())
}

/// Spends one listed reset credit on the ChatGPT backend for `account_id`, then, when the
/// account's limits were cleared, clears the proxy's cooldown for it.
pub fn redeem_reset_credit(account_id: &str, credit_id: &str) -> AppResult<ResetCreditResult> {
    let auth = read_codex_auth_by_id(account_id)?;
    let account = auth.account_id.as_deref().unwrap_or(&auth.id);
    let body = serde_json::json!({
        "redeem_request_id": redeem_request_id(account, credit_id),
        "credit_id": credit_id,
    })
    .to_string();
    let (status, response) = https_post(RESET_CREDITS_CONSUME_URL, &auth, &body)?;
    if status == 401 {
        return Err(AppError::Other(
            "the Codex token was rejected (401); refresh the sign-in through the proxy".into(),
        ));
    }
    if !(200..300).contains(&status) {
        return Err(AppError::Other(format!(
            "the Codex reset endpoint answered {status}"
        )));
    }
    let outcome = parse_reset_outcome(&response)?;
    let cleared = matches!(
        outcome,
        ResetCreditOutcome::Reset | ResetCreditOutcome::AlreadyRedeemed
    );
    Ok(ResetCreditResult {
        outcome,
        warning: if cleared {
            clear_proxy_cooldown(&auth).err().map(|error| {
                format!(
                    "Credit redeemed, but the proxy cooldown was not cleared: {error}. Routing may resume after its cooldown expires."
                )
            })
        } else {
            None
        },
    })
}

fn parse_reset_outcome(body: &str) -> AppResult<ResetCreditOutcome> {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| ResetCreditOutcome::from_code(value.get("code")?.as_str()?))
        .ok_or_else(|| AppError::Other("the Codex reset endpoint gave an unexpected answer".into()))
}

struct WindowRange {
    since: Option<i64>,
    until: i64,
}

fn parse_iso(value: Option<&str>) -> Option<i64> {
    let text = value?;
    OffsetDateTime::parse(text, &Rfc3339)
        .map(|dt| dt.unix_timestamp())
        .ok()
}

/// Walks `~/.codex/sessions` and collects the `token_usage_record` events whose
/// timestamp falls inside the range. Files older than the window are skipped by
/// modified time, which is safe because a file only ever grows forward.
fn scan_sessions(root: &Path, range: &WindowRange) -> Vec<UsageRecord> {
    let mut records = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            if let Some(since) = range.since {
                let modified = entry
                    .metadata()
                    .and_then(|meta| meta.modified())
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|elapsed| elapsed.as_secs() as i64);
                if modified.is_some_and(|modified| modified < since) {
                    continue;
                }
            }
            collect_records(&path, range, &mut records);
        }
    }
    records.sort_by(|left, right| left.ts.cmp(&right.ts));
    records
}

fn collect_records(path: &Path, range: &WindowRange, records: &mut Vec<UsageRecord>) {
    let Ok(file) = File::open(path) else {
        return;
    };
    let mut model = String::new();
    let mut session = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut seen = std::collections::HashSet::new();
    let mut provider = None;
    let mut own = Vec::new();
    let mut legacy = Vec::new();
    let mut last_total: Option<Value> = None;
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else { break };
        // Cheap byte filter first: the full JSON parse only runs on the two
        // record types this scan needs.
        if line.contains("\"token_usage_record\"") {
            if let Some(mut record) = parse_usage_record(&line, &model, range) {
                let identity = serde_json::from_str::<Value>(&line)
                    .ok()
                    .and_then(|v| v["payload"]["response_id"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| line.clone());
                if !seen.insert(identity) {
                    continue;
                }
                record.session = session.clone();
                own.push(record);
            }
        } else if line.contains("\"token_count\"") {
            if let Ok(value) = serde_json::from_str::<Value>(&line) {
                let info = &value["payload"]["info"];
                let total = &info["total_token_usage"];
                if total.is_object() && last_total.as_ref() == Some(total) {
                    continue;
                }
                let usage = if total.is_object() {
                    let mut delta = serde_json::Map::new();
                    for key in [
                        "input_tokens",
                        "cached_input_tokens",
                        "cache_write_input_tokens",
                        "output_tokens",
                        "reasoning_output_tokens",
                    ] {
                        let current = total[key].as_u64().unwrap_or(0);
                        let prior = last_total
                            .as_ref()
                            .and_then(|v| v[key].as_u64())
                            .unwrap_or(0);
                        delta.insert(key.into(), Value::from(current.saturating_sub(prior)));
                    }
                    last_total = Some(total.clone());
                    Value::Object(delta)
                } else {
                    info["last_token_usage"].clone()
                };
                if usage.is_object() {
                    let normalized = serde_json::json!({"timestamp":value["timestamp"],"payload":{"usage":usage}}).to_string();
                    if let Some(mut record) = parse_usage_record(&normalized, &model, range) {
                        record.session = session.clone();
                        legacy.push(record);
                    }
                }
            }
        } else if line.contains("\"turn_context\"") || line.contains("\"session_meta\"") {
            if let Ok(value) = serde_json::from_str::<Value>(&line) {
                if value["type"] == "session_meta" {
                    if let Some(id) = value["payload"]["id"].as_str() {
                        session = id.to_owned();
                    }
                    if let Some(name) = value["payload"]["model_provider"].as_str() {
                        // A session's provider is fixed in its metadata. Avoid reading
                        // large unrelated transcripts just to discard them at EOF.
                        if name != PROXY_PROVIDER {
                            return;
                        }
                        provider = Some(name.to_owned());
                    }
                }
                if let Some(next) = value
                    .get("payload")
                    .and_then(|payload| payload.get("model"))
                    .and_then(Value::as_str)
                {
                    model = next.to_string();
                }
            }
        }
    }
    // A session on Codex's own login, or one that never says, is not proxy usage.
    if provider.as_deref() != Some(PROXY_PROVIDER) {
        return;
    }
    // Current Codex emits both representations. Prefer per-response records when present,
    // never add cumulative snapshots a second time. Older files use snapshots only.
    records.extend(if own.is_empty() { legacy } else { own });
}

fn parse_usage_record(line: &str, model: &str, range: &WindowRange) -> Option<UsageRecord> {
    let value = serde_json::from_str::<Value>(line).ok()?;
    let ts = value.get("timestamp")?.as_str()?.to_string();
    let at = parse_iso(Some(&ts))?;
    if let Some(since) = range.since {
        if at < since {
            return None;
        }
    }
    if at > range.until {
        return None;
    }
    let payload = value.get("payload")?;
    let usage = payload.get("usage")?;
    let session = payload
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let number = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    Some(UsageRecord {
        ts,
        session,
        model: model.to_string(),
        input_tokens: number("input_tokens")
            .saturating_sub(number("cached_input_tokens"))
            .saturating_sub(number("cache_write_input_tokens")),
        cached_input_tokens: number("cached_input_tokens"),
        cache_creation_tokens: number("cache_write_input_tokens"),
        output_tokens: number("output_tokens"),
        reasoning_tokens: number("reasoning_output_tokens"),
    })
}

/// Combined response for the web companion. The native shell loads local history
/// separately so the online limits request cannot delay cost and token totals.
pub fn cliproxy_usage(
    since: Option<String>,
    until: Option<String>,
) -> AppResult<CliproxyUsageResponse> {
    let mut usage = cliproxy_local_usage(since, until)?;
    usage.apply_limits(cliproxy_limits());
    Ok(usage)
}

fn fetch_account_limits(auth: &CodexAuth) -> AccountLimits {
    if auth.disabled {
        // A disabled account has no upstream limits to ask for; listing it with no error lets the
        // view show its badge and offer to re-enable it.
        return AccountLimits {
            account: auth.to_account(),
            limits: None,
            limits_error: None,
            proxy: None,
        };
    }
    let limits = if auth.access_token.trim().is_empty() {
        Err("No access token. Sign in again through CLI Proxy.".to_owned())
    } else {
        fetch_limits(auth)
    };
    let limits_error = limits
        .as_ref()
        .err()
        .map(|message| format!("Codex limits: {message}"));
    AccountLimits {
        account: auth.to_account(),
        limits: limits.ok(),
        limits_error,
        proxy: None,
    }
}

/// Connected accounts and their subscription limits only; never scans session transcripts.
pub fn cliproxy_limits() -> CliproxyLimits {
    let auths = match read_codex_auths() {
        Ok(auths) => auths,
        Err(error) => {
            return CliproxyLimits {
                accounts: Vec::new(),
                limits_error: Some(format!("Codex limits: {error}")),
            };
        }
    };
    // One optional management read for every account's live status. No key, or a proxy that is
    // not answering, leaves this empty and changes nothing else.
    let statuses = proxy_statuses();
    let accounts = std::thread::scope(|scope| {
        let handles: Vec<_> = auths
            .iter()
            .map(|auth| scope.spawn(|| fetch_account_limits(auth)))
            .collect();
        handles
            .into_iter()
            .zip(&auths)
            .map(|(handle, auth)| {
                let mut entry = match handle.join() {
                    Ok(entry) => entry,
                    Err(_) => AccountLimits {
                        account: auth.to_account(),
                        limits: None,
                        limits_error: Some(
                            "Codex limits: account check failed unexpectedly".into(),
                        ),
                        proxy: None,
                    },
                };
                if let Some(status) = statuses.as_ref().and_then(|map| map.get(&auth.id)) {
                    // The proxy can also disable an account out of band.
                    entry.account.disabled |= status.disabled;
                    entry.proxy = Some(status.clone());
                }
                if entry.account.disabled {
                    entry.limits = None;
                    entry.limits_error = None;
                }
                entry
            })
            .collect()
    });
    CliproxyLimits {
        accounts,
        limits_error: None,
    }
}

/// Local cost/token history only. This path must never make a network request.
pub fn cliproxy_local_usage(
    since: Option<String>,
    until: Option<String>,
) -> AppResult<CliproxyUsageResponse> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default();
    let range = WindowRange {
        since: parse_iso(since.as_deref()).or(Some(0)),
        until: parse_iso(until.as_deref()).unwrap_or(now),
    };
    let home = home()?;
    let mut roots = vec![
        home.join(".codex/sessions"),
        home.join(".codex-cliproxy/sessions"),
    ];
    if let Some(root) = std::env::var_os("CODEX_HOME") {
        roots.push(PathBuf::from(root).join("sessions"));
    }
    let mut visited = std::collections::HashSet::new();
    let mut records = Vec::new();
    for root in roots {
        if let Ok(root) = root.canonicalize() {
            if visited.insert(root.clone()) {
                records.extend(scan_sessions(&root, &range));
            }
        }
    }
    records.sort_by(|a, b| a.ts.cmp(&b.ts));
    Ok(CliproxyUsageResponse {
        accounts: Vec::new(),
        limits_error: None,
        records,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reset_credits_are_the_unexpired_codex_credits_soonest_first() {
        let now = OffsetDateTime::parse("2026-11-23T12:00:00Z", &Rfc3339).unwrap();
        let body = json!({"credits": [
            {"id": "later", "status": "available", "reset_type": "codex_rate_limits",
             "expires_at": "2026-12-20T09:00:00Z"},
            {"id": "soonest", "status": "available", "reset_type": "codex_rate_limits",
             "expires_at": "2026-12-05T19:46:40Z"},
            {"id": "spent", "status": "redeemed", "reset_type": "codex_rate_limits",
             "expires_at": "2026-11-30T00:00:00Z"},
            {"id": "expired", "status": "available", "reset_type": "codex_rate_limits",
             "expires_at": "2026-11-23T11:59:59Z"},
            {"id": "other", "status": "available", "reset_type": "something_else",
             "expires_at": "2026-11-25T00:00:00Z"},
        ]})
        .to_string();
        let credits = reset_credits_from(&body, now).expect("a credit list");
        assert_eq!(credits.available_count, 2);
        assert_eq!(credits.next_credit_id.as_deref(), Some("soonest"));
        assert_eq!(
            credits.next_expires_at.as_deref(),
            Some("2026-12-05T19:46:40Z")
        );
        // An empty list still answers, so the UI can say none are banked.
        let none = reset_credits_from(r#"{"credits":[]}"#, now).expect("a credit list");
        assert_eq!(none.available_count, 0);
        assert_eq!(none.next_credit_id, None);
        assert!(reset_credits_from("not json", now).is_none());
    }

    #[test]
    fn the_proxy_account_is_found_by_its_auth_file_name() {
        let files = json!({"files": [
            {"id": "codex-other.json", "name": "codex-other.json", "auth_index": "1111"},
            {"id": "codex-synthetic.json", "name": "codex-synthetic.json", "auth_index": "2222"},
        ]});
        assert_eq!(
            proxy_auth_index(&files, "codex-synthetic.json").as_deref(),
            Some("2222")
        );
        assert_eq!(proxy_auth_index(&files, "codex-missing.json"), None);
        assert_eq!(proxy_auth_index(&json!({}), "codex-synthetic.json"), None);
    }

    #[test]
    fn the_redeem_request_id_matches_t3_codes_uuid_v5() {
        // Python's uuid.uuid5 over the same namespace and "account:credit" name.
        assert_eq!(
            redeem_request_id("acct-1", "credit-1"),
            "2472b232-eb38-5124-a485-dc9b3151e444"
        );
    }

    #[test]
    fn reset_outcomes_map_from_the_backend_codes() {
        for (code, outcome) in [
            ("reset", ResetCreditOutcome::Reset),
            ("nothing_to_reset", ResetCreditOutcome::NothingToReset),
            ("no_credit", ResetCreditOutcome::NoCredit),
            ("already_redeemed", ResetCreditOutcome::AlreadyRedeemed),
        ] {
            assert_eq!(ResetCreditOutcome::from_code(code), Some(outcome));
            let body = json!({ "code": code }).to_string();
            assert_eq!(parse_reset_outcome(&body).unwrap(), outcome);
        }
        assert!(parse_reset_outcome(r#"{"code":"surprise"}"#).is_err());
        assert!(parse_reset_outcome("{}").is_err());
    }

    #[test]
    fn limits_merge_into_history_without_dropping_either_half() {
        let mut usage = CliproxyUsageResponse {
            accounts: Vec::new(),
            limits_error: None,
            records: Vec::new(),
        };
        usage.apply_limits(CliproxyLimits {
            accounts: vec![
                AccountLimits {
                    account: Account {
                        id: Some("codex-1.json".into()),
                        email: Some("first@example.com".into()),
                        plan: Some("plus".into()),
                        disabled: false,
                    },
                    limits: None,
                    limits_error: Some("synthetic timeout".into()),
                    proxy: None,
                },
                AccountLimits {
                    account: Account {
                        id: Some("codex-2.json".into()),
                        email: Some("second@example.com".into()),
                        plan: Some("pro".into()),
                        disabled: true,
                    },
                    limits: None,
                    limits_error: None,
                    proxy: Some(ProxyAccountStatus {
                        disabled: true,
                        ..Default::default()
                    }),
                },
            ],
            limits_error: None,
        });
        assert_eq!(usage.accounts.len(), 2);
        assert_eq!(
            usage.accounts[0].account.email.as_deref(),
            Some("first@example.com")
        );
        assert_eq!(
            usage.accounts[0].limits_error.as_deref(),
            Some("synthetic timeout")
        );
        assert!(!usage.accounts[0].account.disabled);
        assert!(usage.accounts[1].account.disabled);
        let kept = usage.limits_snapshot();
        assert_eq!(kept.accounts.len(), 2);
        assert_eq!(kept.accounts[1].account.plan.as_deref(), Some("pro"));
        assert_eq!(
            kept.accounts[0].limits_error.as_deref(),
            Some("synthetic timeout")
        );
        assert!(kept.accounts[1]
            .proxy
            .as_ref()
            .is_some_and(|proxy| proxy.disabled));
    }

    #[test]
    fn reads_every_codex_auth_file_including_disabled_ones() {
        let dir = tempfile::tempdir().unwrap();
        // Second alphabetically by filename, first by email.
        std::fs::write(
            dir.path().join("codex-zzz-alpha.json"),
            json!({
                "type": "codex",
                "disabled": false,
                "access_token": "synthetic-token-alpha",
                "account_id": "acct-alpha",
                "email": "alpha@example.com",
                "plan_type": "plus"
            })
            .to_string(),
        )
        .unwrap();
        // First alphabetically by filename, second by email.
        std::fs::write(
            dir.path().join("codex-aaa-beta.json"),
            json!({
                "type": "codex",
                "disabled": false,
                "access_token": "synthetic-token-beta",
                "account_id": "acct-beta",
                "email": "Beta@example.com",
                "plan_type": "pro"
            })
            .to_string(),
        )
        .unwrap();
        // A disabled account is listed, so it can be re-enabled, even without a live token.
        std::fs::write(
            dir.path().join("codex-disabled.json"),
            json!({
                "type": "codex",
                "disabled": true,
                "access_token": "",
                "email": "disabled@example.com"
            })
            .to_string(),
        )
        .unwrap();
        // An enabled account with no token has nothing to ask the backend with.
        std::fs::write(
            dir.path().join("codex-empty.json"),
            json!({
                "type": "codex",
                "disabled": false,
                "access_token": "",
                "email": "empty@example.com"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("claude-other.json"),
            json!({
                "type": "claude",
                "disabled": false,
                "access_token": "synthetic-token-claude",
                "email": "claude@example.com"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(dir.path().join("codex-aaa-beta.json.lock"), "").unwrap();

        let auths = read_codex_auths_in(dir.path()).unwrap();
        assert_eq!(auths.len(), 4);
        let empty = fetch_account_limits(&auths[3]);
        assert_eq!(empty.account.id.as_deref(), Some("codex-empty.json"));
        assert!(empty.limits_error.unwrap().contains("Sign in again"));
        assert_eq!(auths[0].id, "codex-zzz-alpha.json");
        assert_eq!(auths[0].email.as_deref(), Some("alpha@example.com"));
        assert!(!auths[0].disabled);
        assert_eq!(auths[1].id, "codex-aaa-beta.json");
        assert_eq!(auths[1].email.as_deref(), Some("Beta@example.com"));
        assert!(!auths[1].disabled);
        assert_eq!(auths[2].id, "codex-disabled.json");
        assert!(auths[2].disabled);
        assert_eq!(
            auths[2].to_account().email.as_deref(),
            Some("disabled@example.com")
        );
        assert!(auths[2].to_account().disabled);
    }

    #[test]
    fn a_disabled_account_is_listed_without_asking_the_backend() {
        let auth = CodexAuth {
            id: "codex-disabled.json".into(),
            access_token: String::new(),
            account_id: None,
            email: Some("disabled@example.com".into()),
            plan: Some("plus".into()),
            disabled: true,
        };
        let entry = fetch_account_limits(&auth);
        // No limits and no error: disabled is a state, not a failure.
        assert!(entry.limits.is_none());
        assert!(entry.limits_error.is_none());
        assert!(entry.account.disabled);
    }

    #[test]
    fn proxy_status_reads_the_versions_of_the_management_payload() {
        let disabled = ProxyAccountStatus::from_file(&json!({
            "id": "codex-disabled.json",
            "status": "disabled",
            "status_message": "turned off here"
        }));
        assert!(disabled.disabled);
        assert!(!disabled.unavailable);
        assert_eq!(disabled.status_message.as_deref(), Some("turned off here"));

        let quota = ProxyAccountStatus::from_file(&json!({
            "id": "codex-quota.json",
            "status": "quota_exceeded",
            "next_retry_after": 1794500000
        }));
        assert!(!quota.disabled);
        assert!(quota.quota_exceeded);
        assert!(quota.unavailable, "an exhausted quota is routing around it");
        assert_eq!(
            quota.next_retry_after.as_deref(),
            Some("2026-11-12T16:13:20Z")
        );

        let cooling = ProxyAccountStatus::from_file(&json!({
            "name": "codex-cooling.json",
            "unavailable": true,
            "message": "rate limited",
            "next_retry_after": "2026-12-01T09:00:00Z"
        }));
        assert!(cooling.unavailable);
        assert_eq!(cooling.status_message.as_deref(), Some("rate limited"));
        assert_eq!(
            cooling.next_retry_after.as_deref(),
            Some("2026-12-01T09:00:00Z")
        );

        let active = ProxyAccountStatus::from_file(&json!({"id": "codex-active.json"}));
        assert_eq!(active, ProxyAccountStatus::default());
        assert!(ProxyAccountStatus::from_file(&json!({"status": "rate_limited"})).unavailable);
        assert!(ProxyAccountStatus::from_file(&json!({"state": "cooldown"})).unavailable);
    }

    #[test]
    fn disabling_an_account_rewrites_only_the_flag_and_keeps_the_file_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("codex-synthetic.json");
        let original = json!({
            "type": "codex",
            "disabled": false,
            "access_token": "synthetic-token",
            "account_id": "acct-synthetic",
            "email": "synthetic@example.com",
            "plan_type": "plus",
            "extra": {"nested": [1, 2, 3]}
        });
        std::fs::write(&path, original.to_string()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        set_account_disabled_in(dir.path(), "codex-synthetic.json", true).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        let parsed: Value = serde_json::from_str(&after).unwrap();
        assert_eq!(parsed.get("disabled").and_then(Value::as_bool), Some(true));
        // Every other field is untouched.
        for key in [
            "type",
            "access_token",
            "account_id",
            "email",
            "plan_type",
            "extra",
        ] {
            assert_eq!(parsed.get(key), original.get(key), "{key} changed");
        }
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600,
            "the auth file is rewritten private"
        );

        set_account_disabled_in(dir.path(), "codex-synthetic.json", false).unwrap();
        let after: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(after.get("disabled").and_then(Value::as_bool), Some(false));
        assert_eq!(after.get("access_token"), original.get("access_token"));
    }

    #[test]
    fn an_account_id_must_be_one_auth_file_name() {
        let dir = tempfile::tempdir().unwrap();
        for id in [
            "",
            ".",
            "..",
            "../escape.json",
            "sub/escape.json",
            "bad\\name.json",
        ] {
            assert!(
                set_account_disabled_in(dir.path(), id, true).is_err(),
                "{id:?} should be refused"
            );
        }
        // A plain but missing file is an honest read error, not a path escape.
        assert!(set_account_disabled_in(dir.path(), "codex-missing.json", true).is_err());
    }

    #[test]
    fn a_disabled_flag_survives_an_invalid_json_file_and_leaves_it_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("codex-broken.json");
        std::fs::write(&path, "not json").unwrap();
        assert!(set_account_disabled_in(dir.path(), "codex-broken.json", true).is_err());
        // A failed rewrite must not truncate or replace the original.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not json");
    }

    #[test]
    fn maps_windows_without_inventing_reset_times() {
        let windows = codex_windows(
            &json!({"primary_window":{"used_percent":130},"secondary_window":{"used_percent":12,"limit_window_seconds":604800,"reset_at":1794500000}}),
            "plus",
        );
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].used_percent, 100.0);
        assert_eq!(windows[0].resets_at, None);
        assert_eq!(windows[1].kind, "weekly");
        let free = codex_windows(&json!({"primary_window":{"used_percent":0}}), "free");
        assert_eq!(free[0].kind, "monthly");
    }
    #[test]
    fn cached_input_is_not_counted_twice_and_reasoning_is_not_added_to_output() {
        let line = json!({"type":"token_usage_record","timestamp":"2026-11-12T10:00:00Z","payload":{"usage":{"input_tokens":1000,"cached_input_tokens":800,"output_tokens":100,"reasoning_output_tokens":60}}}).to_string();
        let r = parse_usage_record(
            &line,
            "model",
            &WindowRange {
                since: None,
                until: i64::MAX,
            },
        )
        .unwrap();
        assert_eq!(r.input_tokens, 200);
        assert_eq!(r.cached_input_tokens, 800);
        assert_eq!(r.output_tokens, 100);
        assert!(parse_usage_record(
            &line,
            "model",
            &WindowRange {
                since: None,
                until: 0
            }
        )
        .is_none());
    }
    #[test]
    fn scan_keeps_session_identity_and_deduplicates_response_ids() {
        let dir = tempfile::tempdir().unwrap();
        let header = json!({"type":"session_meta","payload":{"id":"synthetic-session","model_provider":"cliproxy"}});
        let context = json!({"type":"turn_context","payload":{"model":"gpt-6-sol"}});
        let record = json!({"type":"token_usage_record","timestamp":"2026-11-12T10:00:00Z","payload":{"response_id":"synthetic-response","usage":{"input_tokens":100}}});
        std::fs::write(
            dir.path().join("session.jsonl"),
            format!("{header}\n{context}\n{record}\n{record}\nmalformed\n"),
        )
        .unwrap();
        let r = scan_sessions(
            dir.path(),
            &WindowRange {
                since: None,
                until: i64::MAX,
            },
        );
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].session, "synthetic-session");
        assert_eq!(r[0].model, "gpt-6-sol");
    }
    #[test]
    fn only_sessions_routed_through_the_proxy_count() {
        let dir = tempfile::tempdir().unwrap();
        let record = json!({"type":"token_usage_record","timestamp":"2026-11-12T10:00:00Z","payload":{"usage":{"input_tokens":100}}});
        for (name, provider) in [
            ("proxy", Some("cliproxy")),
            ("own-login", Some("openai")),
            ("unknown", None),
        ] {
            let mut payload = json!({"id": name});
            if let Some(provider) = provider {
                payload["model_provider"] = json!(provider);
            }
            let header = json!({"type":"session_meta","payload":payload});
            std::fs::write(
                dir.path().join(format!("{name}.jsonl")),
                format!("{header}\n{record}\n"),
            )
            .unwrap();
        }
        let r = scan_sessions(
            dir.path(),
            &WindowRange {
                since: None,
                until: i64::MAX,
            },
        );
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].session, "proxy");
    }
}
