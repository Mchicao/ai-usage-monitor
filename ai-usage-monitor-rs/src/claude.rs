//! Cuota y créditos de reset del plan Claude (Pro/Max) consumida por Claude Code.
//!
//! Lee el token OAuth que Claude Code guarda en `~/.claude/.credentials.json`
//! y consulta `GET https://api.anthropic.com/api/oauth/usage?cedar_ember=1`
//! (solo lectura, no consume cuota). Nunca refresca ni reescribe el token:
//! hacerlo rotaría el refresh token y podría cerrar la sesión de Claude Code.
//!
//! Cuando `--auto-redeem-resets` está activo (por defecto), canjea un crédito
//! `cedar_ember` elegible durante los últimos 10 minutos antes de su vencimiento
//! mediante `POST /api/organizations/{organizationUuid}/reset_rate_limits`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, Utc};
use serde_json::{json, Value};

use crate::models::{
    format_countdown, ClaudeData, ClaudeWindow, ResetCredit, ResetCredits, ServiceResult,
};

const API_BASE: &str = "https://api.anthropic.com";
const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage?cedar_ember=1";
const SOURCE: &str = "Claude Code OAuth";
const FALLBACK_CLAUDE_CLI_VERSION: &str = "2.1.340";
const MIN_POLL_INTERVAL: Duration = Duration::from_secs(300); // 5 min TTL like T3 Code
const RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(600); // 10 min backoff on HTTP 429
const LEAD_SECONDS: i64 = 600;

struct CacheState {
    data: ClaudeData,
    fetched_at_label: String,
    fetched_at: Instant,
    backoff_until: Option<Instant>,
}

/// Último resultado válido + ventana de caché/backoff para evitar HTTP 429.
static LAST_GOOD: Mutex<Option<CacheState>> = Mutex::new(None);
static BACKOFF_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);
static AUTO_STATUS: AtomicU8 = AtomicU8::new(0);
static CLAUDE_CLI_VERSION: OnceLock<String> = OnceLock::new();

pub fn auto_reset_status() -> &'static str {
    if !crate::auto_reset::ENABLED.load(Ordering::Relaxed) {
        return "Canje auto Claude desactivado";
    }
    match AUTO_STATUS.load(Ordering::Relaxed) {
        1 => "Canje auto Claude: último reset aplicado",
        2 => "Canje auto Claude: error; revisa el registro",
        _ => "Canje auto Claude: 10 min antes",
    }
}

struct Credentials {
    access_token: String,
    expires_at_ms: Option<i64>,
    plan: Option<String>,
}

fn claude_config_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("CLAUDE_CONFIG_DIR") {
        if !dir.trim().is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    std::env::var("USERPROFILE")
        .ok()
        .map(|home| PathBuf::from(home).join(".claude"))
}

fn credentials_path() -> Option<PathBuf> {
    claude_config_dir().map(|dir| dir.join(".credentials.json"))
}

fn account_config_path() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("CLAUDE_CONFIG_DIR") {
        if !dir.trim().is_empty() {
            return Some(PathBuf::from(dir).join(".claude.json"));
        }
    }
    std::env::var("USERPROFILE")
        .ok()
        .map(|home| PathBuf::from(home).join(".claude.json"))
}

fn read_credentials() -> Result<Credentials, String> {
    let path = credentials_path().ok_or("No se pudo ubicar el perfil de usuario")?;
    let raw = std::fs::read_to_string(&path)
        .map_err(|_| "Claude Code sin sesión (no hay .credentials.json)".to_string())?;
    let json: Value =
        serde_json::from_str(&raw).map_err(|_| "Credenciales de Claude Code ilegibles".to_string())?;
    let oauth = json
        .get("claudeAiOauth")
        .ok_or("Claude Code no usa login de suscripción")?;
    let access_token = oauth
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or("Claude Code sin token OAuth")?
        .to_string();
    Ok(Credentials {
        access_token,
        expires_at_ms: oauth.get("expiresAt").and_then(Value::as_i64),
        plan: oauth
            .get("subscriptionType")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

fn read_organization_uuid() -> Result<String, String> {
    let path = account_config_path().ok_or("No se pudo ubicar .claude.json")?;
    let raw = std::fs::read_to_string(&path)
        .map_err(|_| "No se pudo leer ~/.claude.json para el canje de Claude".to_string())?;
    let json: Value =
        serde_json::from_str(&raw).map_err(|_| "~/.claude.json ilegible".to_string())?;
    json.pointer("/oauthAccount/organizationUuid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "No se encontró organizationUuid en ~/.claude.json".to_string())
}

fn detect_claude_cli_version() -> &'static str {
    CLAUDE_CLI_VERSION.get_or_init(|| {
        let mut cmd = std::process::Command::new("claude");
        cmd.arg("--version");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }
        if let Ok(output) = cmd.output() {
            if output.status.success() {
                let text = String::from_utf8_lossy(&output.stdout);
                if let Some(ver) = text
                    .split_whitespace()
                    .find(|tok| tok.chars().next().is_some_and(|c| c.is_ascii_digit()))
                {
                    return ver.trim().to_string();
                }
            }
        }
        FALLBACK_CLAUDE_CLI_VERSION.to_string()
    })
}

fn claude_user_agent() -> String {
    format!("claude-cli/{} (external, cli)", detect_claude_cli_version())
}

fn is_valid_grant_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 40
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn build_request_id(grant_id: &str, expires_at: &str) -> String {
    let ts = DateTime::parse_from_rfc3339(expires_at)
        .map(|d| d.timestamp())
        .unwrap_or(0);
    let raw = format!("aum_claude_{}_{}", grant_id, ts);
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(64)
        .collect()
}

fn grant_kind(grant: &Value) -> &'static str {
    if grant
        .get("gives_back_weekly")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return "fable";
    }
    match grant.get("type").and_then(Value::as_str) {
        Some("session") => return "session",
        Some("weekly") => return "weekly",
        Some("full") => return "full",
        _ => {}
    }
    let clears = grant.get("clears").and_then(Value::as_array);
    let has_five_hour = clears.is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("five_hour")));
    let has_other = clears.is_some_and(|arr| arr.iter().any(|v| v.as_str() != Some("five_hour")));
    if has_five_hour && !has_other {
        "session"
    } else if has_other && !has_five_hour {
        "weekly"
    } else {
        "full"
    }
}

fn parse_reset_credits(body: &Value, now_ts: i64) -> Option<ResetCredits> {
    let cedar = body.get("cedar_ember")?.as_object()?;
    if !cedar.get("eligible").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    let grants = cedar.get("grants").and_then(Value::as_array)?;
    let mut total_available: i64 = 0;
    let mut credits = Vec::new();

    for grant in grants {
        let Some(id) = grant.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !is_valid_grant_id(id) {
            continue;
        }
        let paused = grant.get("paused").and_then(Value::as_bool).unwrap_or(false);
        let usable_now = grant.get("usable_now").and_then(Value::as_bool).unwrap_or(false);
        let resets_left = grant.get("resets_left").and_then(Value::as_i64).unwrap_or(0);
        if paused || !usable_now || resets_left <= 0 {
            continue;
        }
        let ends_at = grant
            .get("ends_at")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(ref ts_str) = ends_at {
            let Ok(dt) = DateTime::parse_from_rfc3339(ts_str) else {
                continue;
            };
            if dt.timestamp() <= now_ts {
                continue;
            }
        }
        total_available += resets_left;
        credits.push(ResetCredit {
            id: Some(id.to_string()),
            expires_at: ends_at,
            kind: Some(grant_kind(grant).to_string()),
        });
    }

    if total_available <= 0 {
        return None;
    }

    Some(ResetCredits {
        available_count: Some(total_available),
        credits,
    })
}

fn parse_window(body: &Value, key: &str, label: &str) -> Option<ClaudeWindow> {
    let window = body.get(key).filter(|w| w.is_object())?;
    let used = window.get("utilization").and_then(Value::as_f64)?;
    let resets_at = window.get("resets_at").and_then(Value::as_str).map(str::to_owned);
    Some(ClaudeWindow {
        label: label.to_string(),
        used_percent: Some(used),
        remaining_percent: Some(((100.0 - used).clamp(0.0, 100.0) * 10.0).round() / 10.0),
        resets_in: Some(format_countdown(resets_at.as_deref())),
        resets_at,
    })
}

pub fn parse_usage(body: &Value, plan: Option<String>) -> ClaudeData {
    parse_usage_at(body, plan, Utc::now().timestamp())
}

fn parse_usage_at(body: &Value, plan: Option<String>, now_ts: i64) -> ClaudeData {
    let windows = [
        ("five_hour", "5h"),
        ("seven_day", "7d"),
        ("seven_day_opus", "7d Opus"),
        ("seven_day_sonnet", "7d Sonnet"),
    ]
    .iter()
    .filter_map(|(key, label)| parse_window(body, key, label))
    .collect();
    let extra_usage_enabled = body
        .get("extra_usage")
        .and_then(|e| e.get("is_enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reset_credits = parse_reset_credits(body, now_ts);
    ClaudeData {
        plan,
        windows,
        extra_usage_enabled,
        reset_credits,
    }
}

fn has_used_quota_for_kind(data: &ClaudeData, kind: Option<&str>) -> bool {
    let is_used = |w: &ClaudeWindow| {
        w.remaining_percent
            .is_some_and(|rem| rem.is_finite() && rem < 100.0)
    };
    match kind {
        Some("session") => data.windows.iter().any(|w| w.label == "5h" && is_used(w)),
        Some("weekly") => data.windows.iter().any(|w| w.label.starts_with("7d") && is_used(w)),
        _ => data.windows.iter().any(is_used),
    }
}

fn due_credit(data: &ClaudeData, now_ts: i64) -> Option<&ResetCredit> {
    let credits = data.reset_credits.as_ref()?;
    if credits.available_count.unwrap_or(0) <= 0 {
        return None;
    }
    credits
        .credits
        .iter()
        .filter_map(|credit| {
            let id = credit.id.as_deref()?;
            if !is_valid_grant_id(id) {
                return None;
            }
            let expiry = DateTime::parse_from_rfc3339(credit.expires_at.as_deref()?)
                .ok()?
                .timestamp();
            let remaining = expiry.checked_sub(now_ts)?;
            if !(1..=LEAD_SECONDS).contains(&remaining) {
                return None;
            }
            if !has_used_quota_for_kind(data, credit.kind.as_deref()) {
                return None;
            }
            Some((expiry, credit))
        })
        .min_by_key(|(expiry, _)| *expiry)
        .map(|(_, credit)| credit)
}

enum FetchError {
    RateLimited,
    Other(String),
}

async fn fetch_live(client: &reqwest::Client) -> Result<ClaudeData, FetchError> {
    let creds = read_credentials().map_err(FetchError::Other)?;
    if creds
        .expires_at_ms
        .is_some_and(|exp| exp <= Utc::now().timestamp_millis())
    {
        return Err(FetchError::Other(
            "Token de Claude Code vencido: abre Claude Code para renovarlo".into(),
        ));
    }

    let response = client
        .get(USAGE_URL)
        .header("Authorization", format!("Bearer {}", creds.access_token))
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("Accept", "application/json")
        .header("User-Agent", claude_user_agent())
        .send()
        .await
        .map_err(|e| FetchError::Other(format!("Error de red: {}", e)))?;

    let status = response.status();
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err(FetchError::Other(format!(
            "Token rechazado (HTTP {}): abre Claude Code para renovarlo",
            status.as_u16()
        )));
    }
    if status.as_u16() == 429 {
        return Err(FetchError::RateLimited);
    }
    if !status.is_success() {
        return Err(FetchError::Other(format!("HTTP {}", status)));
    }

    let body: Value = response
        .json()
        .await
        .map_err(|e| FetchError::Other(format!("Respuesta inválida: {}", e)))?;
    let data = parse_usage(&body, creds.plan);
    if data.windows.is_empty() {
        return Err(FetchError::Other(
            "La API no devolvió ventanas de cuota".into(),
        ));
    }
    Ok(data)
}

/// Recalcula las cuentas regresivas de un resultado guardado.
fn refresh_countdowns(mut data: ClaudeData) -> ClaudeData {
    for window in &mut data.windows {
        window.resets_in = Some(format_countdown(window.resets_at.as_deref()));
    }
    data
}

pub async fn fetch_claude_quota(client: &reqwest::Client) -> ServiceResult<ClaudeData> {
    let now = Instant::now();

    // Serve fresh cache within the 5-minute TTL (matches T3 Code) or active 429 backoff.
    if let Ok(guard) = LAST_GOOD.lock() {
        if let Some(ref state) = *guard {
            let within_ttl = now.duration_since(state.fetched_at) < MIN_POLL_INTERVAL;
            let in_backoff = state.backoff_until.is_some_and(|until| now < until);
            if within_ttl || in_backoff {
                return ServiceResult {
                    status: "ok".into(),
                    data: Some(refresh_countdowns(state.data.clone())),
                    source: Some(SOURCE.into()),
                    error: None,
                };
            }
        }
    }
    if let Ok(guard) = BACKOFF_UNTIL.lock() {
        if guard.is_some_and(|until| now < until) {
            return ServiceResult {
                status: "error".into(),
                data: None,
                source: Some(SOURCE.into()),
                error: Some("Esperando límite temporal de Claude (HTTP 429)".into()),
            };
        }
    }

    match fetch_live(client).await {
        Ok(data) => {
            if let Ok(mut b) = BACKOFF_UNTIL.lock() {
                *b = None;
            }
            if let Ok(mut last) = LAST_GOOD.lock() {
                *last = Some(CacheState {
                    data: data.clone(),
                    fetched_at_label: Local::now().format("%H:%M").to_string(),
                    fetched_at: Instant::now(),
                    backoff_until: None,
                });
            }
            ServiceResult {
                status: "ok".into(),
                data: Some(data),
                source: Some(SOURCE.into()),
                error: None,
            }
        }
        Err(err) => {
            let (is_429, error_msg) = match err {
                FetchError::RateLimited => (true, "Demasiadas consultas (HTTP 429)".to_string()),
                FetchError::Other(msg) => (false, msg),
            };
            let until = is_429.then(|| Instant::now() + RATE_LIMIT_BACKOFF);
            if is_429 {
                if let Ok(mut b) = BACKOFF_UNTIL.lock() {
                    *b = until;
                }
            }
            let cached = LAST_GOOD.lock().ok().and_then(|mut guard| {
                if let Some(ref mut state) = *guard {
                    if is_429 {
                        state.backoff_until = until;
                    }
                    Some((state.data.clone(), state.fetched_at_label.clone()))
                } else {
                    None
                }
            });
            match cached {
                Some((data, at)) => ServiceResult {
                    status: "ok".into(),
                    data: Some(refresh_countdowns(data)),
                    source: Some(format!("{} (caché {})", SOURCE, at)),
                    error: if is_429 {
                        None
                    } else {
                        Some(format!("Datos de las {} · {}", at, error_msg))
                    },
                },
                None => ServiceResult {
                    status: "error".into(),
                    data: None,
                    source: Some(SOURCE.into()),
                    error: Some(error_msg),
                },
            }
        }
    }
}

async fn redeem_checked(client: &reqwest::Client, previous: &ClaudeData) -> Result<bool, String> {
    if due_credit(previous, Utc::now().timestamp()).is_none() {
        return Ok(false);
    }

    // Re-read fresh quota & grants before consuming any credit.
    let fresh = fetch_live(client).await.map_err(|e| match e {
        FetchError::RateLimited => "Claude limitó la revalidación antes del canje (HTTP 429).".into(),
        FetchError::Other(m) => m,
    })?;
    let Some(credit) = due_credit(&fresh, Utc::now().timestamp()) else {
        return Ok(false);
    };
    let grant_id = credit
        .id
        .as_deref()
        .ok_or("Crédito Claude sin grant_id.")?;
    let expires_at = credit
        .expires_at
        .as_deref()
        .ok_or("Crédito Claude sin vencimiento.")?;
    let creds = read_credentials()?;
    let org_uuid = read_organization_uuid()?;
    let request_id = build_request_id(grant_id, expires_at);
    let url = format!("{}/api/organizations/{}/reset_rate_limits", API_BASE, org_uuid);

    let response = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", creds.access_token))
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("Accept", "application/json")
        .header("User-Agent", claude_user_agent())
        .json(&json!({
            "program": "cedar_ember",
            "grant_id": grant_id,
            "request_id": request_id,
        }))
        .timeout(Duration::from_secs(25))
        .send()
        .await
        .map_err(|_| "El canje Claude no se confirmó; se reintentará con el mismo request_id.".to_string())?;

    let status = response.status();
    if status.as_u16() == 429 {
        return Err("Claude limitó el canje de reset (HTTP 429).".into());
    }
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err(format!("Sesión Claude rechazada al canjear (HTTP {}).", status.as_u16()));
    }
    if !status.is_success() {
        return Err(format!("Canje Claude: HTTP {}", status.as_u16()));
    }

    let body: Value = response
        .json()
        .await
        .map_err(|_| "Canje Claude devolvió una respuesta no válida.".to_string())?;
    match body.get("result").and_then(Value::as_str) {
        Some("reset" | "already_used") => {
            // Invalidate cache so caller fetches fresh post-reset numbers immediately.
            if let Ok(mut last) = LAST_GOOD.lock() {
                *last = None;
            }
            Ok(true)
        }
        Some("not_limited") => Err("Claude aún no permite aplicar este reset (not_limited).".into()),
        Some("cooldown") => Err("Resets de Claude en enfriamiento (cooldown).".into()),
        Some("ineligible") => Err("Crédito Claude no elegible para canje.".into()),
        Some("unavailable") => Err("Claude no pudo confirmar el reset (unavailable).".into()),
        _ => Err("Claude devolvió un resultado de canje desconocido.".into()),
    }
}

pub async fn redeem_due(
    client: &reqwest::Client,
    result: &ServiceResult<ClaudeData>,
) -> Result<bool, String> {
    if !crate::auto_reset::ENABLED.load(Ordering::Relaxed) {
        return Ok(false);
    }
    if result.status != "ok" {
        return Ok(false);
    }
    let Some(data) = result.data.as_ref() else {
        return Ok(false);
    };
    let outcome = redeem_checked(client, data).await;
    match &outcome {
        Ok(true) => AUTO_STATUS.store(1, Ordering::Relaxed),
        Err(_) => AUTO_STATUS.store(2, Ordering::Relaxed),
        _ => {}
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_windows_and_skips_null_ones() {
        let body = json!({
            "five_hour": {"utilization": 35.0, "resets_at": "2099-11-03T05:00:00.433320+00:00"},
            "seven_day": {"utilization": 5.0, "resets_at": "2099-11-09T04:00:00.433340+00:00"},
            "seven_day_opus": null,
            "seven_day_sonnet": null,
            "extra_usage": {"is_enabled": false}
        });
        let data = parse_usage(&body, Some("pro".into()));
        assert_eq!(data.windows.len(), 2);
        assert_eq!(data.windows[0].label, "5h");
        assert_eq!(data.windows[0].remaining_percent, Some(65.0));
        assert_eq!(data.windows[1].label, "7d");
        assert_eq!(data.windows[1].remaining_percent, Some(95.0));
        assert_eq!(data.min_remaining(), Some(65.0));
        assert!(data.windows[0].resets_in.as_deref().is_some_and(|r| r.contains('h')));
        assert!(!data.extra_usage_enabled);
        assert!(data.reset_credits.is_none());
    }

    #[test]
    fn clamps_over_limit_utilization() {
        let body = json!({"five_hour": {"utilization": 112.0, "resets_at": null}});
        let data = parse_usage(&body, None);
        assert_eq!(data.windows[0].remaining_percent, Some(0.0));
        assert_eq!(data.windows[0].resets_in.as_deref(), Some("N/A"));
    }

    #[test]
    fn parses_cedar_ember_grants_and_selects_due_credit_only_when_used() {
        let now = 1_900_000_000_i64;
        let soon = DateTime::<Utc>::from_timestamp(now + 300, 0)
            .unwrap()
            .to_rfc3339();
        let later = DateTime::<Utc>::from_timestamp(now + 1200, 0)
            .unwrap()
            .to_rfc3339();

        let body = json!({
            "five_hour": {"utilization": 40.0, "resets_at": null},
            "seven_day": {"utilization": 0.0, "resets_at": null},
            "cedar_ember": {
                "eligible": true,
                "next_grant_id": "grant_soon",
                "grants": [
                    { "id": "grant_paused", "resets_left": 1, "ends_at": soon, "paused": true, "usable_now": true, "type": "session" },
                    { "id": "grant_soon", "resets_left": 1, "ends_at": soon, "paused": false, "usable_now": true, "type": "session" },
                    { "id": "grant_later", "resets_left": 2, "ends_at": later, "paused": false, "usable_now": true, "type": "weekly" }
                ]
            }
        });

        let data = parse_usage_at(&body, Some("pro".into()), now);
        let rc = data.reset_credits.as_ref().expect("should parse eligible grants");
        assert_eq!(rc.available_count, Some(3));
        assert_eq!(rc.credits.len(), 2);

        let due = due_credit(&data, now).expect("session grant within 10 min with used 5h quota should be due");
        assert_eq!(due.id.as_deref(), Some("grant_soon"));
        assert_eq!(due.kind.as_deref(), Some("session"));

        // If 5h quota is full (0% used), session credit must NOT be consumed.
        let full_body = json!({
            "five_hour": {"utilization": 0.0, "resets_at": null},
            "seven_day": {"utilization": 50.0, "resets_at": null},
            "cedar_ember": {
                "eligible": true,
                "grants": [
                    { "id": "grant_soon", "resets_left": 1, "ends_at": soon, "paused": false, "usable_now": true, "type": "session" }
                ]
            }
        });
        let full_data = parse_usage_at(&full_body, Some("pro".into()), now);
        assert!(due_credit(&full_data, now).is_none());
    }
}
