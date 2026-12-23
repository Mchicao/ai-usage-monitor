//! Cuota y créditos de reset del plan Claude (Pro/Max) consumida por Claude Code.
//!
//! Descubre cada cuenta con sesión en este equipo: `~/.claude`, los demás perfiles
//! `~/.claude*` y `CLAUDE_CONFIG_DIR`. Lee el token OAuth de su `.credentials.json`
//! y consulta `GET https://api.anthropic.com/api/oauth/usage?cedar_ember=1`
//! (solo lectura, no consume cuota). Nunca refresca ni reescribe el token:
//! hacerlo rotaría el refresh token y podría cerrar la sesión de Claude Code.
//!
//! Cuando `--auto-redeem-resets` está activo (por defecto), canjea en las cuentas de
//! `AUTO_REDEEM_DIRS` (las demás son de solo lectura) un crédito
//! `cedar_ember` elegible durante los últimos 10 minutos antes de su vencimiento
//! mediante `POST /api/organizations/{organizationUuid}/reset_rate_limits`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, Utc};
use serde_json::{json, Value};

use crate::models::{
    format_countdown, ClaudeAccount, ClaudeData, ClaudeWindow, ResetCredit, ResetCredits, ServiceResult,
};

const API_BASE: &str = "https://api.anthropic.com";
const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage?cedar_ember=1";
const SOURCE: &str = "Claude Code OAuth";
const FALLBACK_CLAUDE_CLI_VERSION: &str = "2.1.340";
const MIN_POLL_INTERVAL: Duration = Duration::from_secs(300); // 5 min TTL like T3 Code
const RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(600); // 10 min backoff on HTTP 429
const LEAD_SECONDS: i64 = 600;
/// Perfiles del usuario autorizados a gastar sus créditos de reset. Una cuenta nueva no entra sola.
const AUTO_REDEEM_DIRS: [&str; 2] = [".claude", ".claude_personal"];

struct CacheState {
    data: ClaudeData,
    fetched_at_label: String,
    fetched_at: Instant,
    backoff_until: Option<Instant>,
}

/// Último resultado válido + ventana de caché/backoff para evitar HTTP 429, por `Profile::key`.
static LAST_GOOD: Mutex<BTreeMap<String, CacheState>> = Mutex::new(BTreeMap::new());
static BACKOFF_UNTIL: Mutex<BTreeMap<String, Instant>> = Mutex::new(BTreeMap::new());
/// Resultado del último canje por `Profile::key`: `true` aplicado, `false` error.
static AUTO_STATUS: Mutex<BTreeMap<String, bool>> = Mutex::new(BTreeMap::new());
static CLAUDE_CLI_VERSION: OnceLock<String> = OnceLock::new();

pub fn auto_reset_status(account: &ClaudeAccount) -> &'static str {
    if !account.auto_redeem {
        return "Canje auto: no activo en esta cuenta";
    }
    if !crate::auto_reset::ENABLED.load(Ordering::Relaxed) {
        return "Canje auto Claude desactivado";
    }
    match AUTO_STATUS.lock().ok().and_then(|status| status.get(&account.key).copied()) {
        Some(true) => "Canje auto Claude: último reset aplicado",
        Some(false) => "Canje auto Claude: error; revisa el registro",
        None => "Canje auto Claude: 10 min antes",
    }
}

struct Credentials {
    access_token: String,
    expires_at_ms: Option<i64>,
    plan: Option<String>,
    account_uuid: Option<String>,
    organization_uuid: Option<String>,
}

impl Credentials {
    fn expired(&self) -> bool {
        self.expires_at_ms.is_some_and(|exp| exp <= Utc::now().timestamp_millis())
    }
}

/// Sesión de Claude Code descubierta en un directorio de configuración.
struct Profile {
    dir: PathBuf,
    /// Cuenta + organización: el mismo correo puede tener un plan personal y uno Team.
    key: String,
    label: String,
    email: Option<String>,
    auto_redeem: bool,
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// `oauthAccount` del perfil. Claude Code guarda el de `~/.claude` en `~/.claude.json`
/// y el de los demás directorios dentro del propio directorio.
fn read_oauth_account(dir: &Path) -> Option<Value> {
    let inside = dir.join(".claude.json");
    let path = if dir.file_name().is_some_and(|name| name == ".claude") {
        dir.parent().map(|home| home.join(".claude.json")).filter(|p| p.exists()).unwrap_or(inside)
    } else {
        inside
    };
    let json: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    json.get("oauthAccount").cloned()
}

fn read_profile(dir: PathBuf, creds: Option<&Credentials>, auto_redeem: bool) -> Profile {
    let account_uuid = creds.and_then(|c| c.account_uuid.clone());
    // Si .claude.json quedó de otra cuenta, no se usa: mostraría la cuota con el nombre equivocado.
    let account = read_oauth_account(&dir)
        .filter(|a| account_uuid.is_none() || text(a, "accountUuid") == account_uuid)
        .unwrap_or(Value::Null);
    let email = text(&account, "emailAddress");
    let shared_plan = matches!(
        account.get("organizationType").and_then(Value::as_str),
        Some("claude_team" | "claude_enterprise")
    );
    let label = shared_plan
        .then(|| text(&account, "organizationName"))
        .flatten()
        .or_else(|| text(&account, "displayName"))
        .or_else(|| email.as_deref().and_then(|e| e.split('@').next()).map(str::to_owned))
        .or_else(|| dir.file_name().map(|n| n.to_string_lossy().trim_start_matches('.').to_owned()))
        .unwrap_or_else(|| "Claude".into());
    let organization_uuid = creds
        .and_then(|c| c.organization_uuid.clone())
        .or_else(|| text(&account, "organizationUuid"));
    let key = match (account_uuid.or_else(|| text(&account, "accountUuid")), organization_uuid) {
        (Some(account), Some(org)) => format!("{account}/{org}"),
        _ => dir.to_string_lossy().to_lowercase(),
    };
    Profile { dir, key, label, email, auto_redeem }
}

/// Perfiles con sesión, `~/.claude` primero. La misma cuenta en dos directorios se muestra
/// una vez, leída con el token que siga vigente.
fn discover_profiles_in(home: &Path, configured: Option<PathBuf>) -> Vec<Profile> {
    let default_dir = home.join(".claude");
    let mut others: Vec<PathBuf> = std::fs::read_dir(home)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".claude"))
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && *path != default_dir)
        .collect();
    others.sort();

    let mut found: Vec<(Profile, bool)> = Vec::new();
    for dir in std::iter::once(default_dir.clone()).chain(others).chain(configured) {
        let Ok(creds) = read_credentials(&dir) else { continue };
        let auto_redeem = AUTO_REDEEM_DIRS.iter().any(|name| dir == home.join(name));
        let profile = read_profile(dir, Some(&creds), auto_redeem);
        match found.iter_mut().find(|(known, _)| known.key == profile.key) {
            Some((known, expired)) => {
                known.auto_redeem |= profile.auto_redeem;
                if *expired && !creds.expired() {
                    known.dir = profile.dir;
                    *expired = false;
                }
            }
            None => found.push((profile, creds.expired())),
        }
    }
    if found.is_empty() {
        return vec![read_profile(default_dir, None, true)];
    }
    found.into_iter().map(|(profile, _)| profile).collect()
}

fn discover_profiles() -> Vec<Profile> {
    let configured = std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .filter(|dir| !dir.trim().is_empty())
        .map(PathBuf::from);
    let home = std::env::var("USERPROFILE").map(PathBuf::from).unwrap_or_default();
    discover_profiles_in(&home, configured)
}

fn read_credentials(dir: &Path) -> Result<Credentials, String> {
    let raw = std::fs::read_to_string(dir.join(".credentials.json"))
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
        account_uuid: text(oauth, "accountUuid"),
        organization_uuid: text(oauth, "organizationUuid"),
    })
}

fn read_organization_uuid(dir: &Path) -> Result<String, String> {
    read_oauth_account(dir)
        .and_then(|account| text(&account, "organizationUuid"))
        .ok_or_else(|| "No se encontró organizationUuid en .claude.json".to_string())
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

async fn fetch_live(client: &reqwest::Client, dir: &Path) -> Result<ClaudeData, FetchError> {
    let creds = read_credentials(dir).map_err(FetchError::Other)?;
    if creds.expired() {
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

/// Pone al día un resultado guardado. Una ventana cuyo reinicio ya pasó queda como la
/// informa la API en ese caso: cuota completa y sin fecha, hasta el próximo mensaje.
fn refresh_cached(mut data: ClaudeData, now_ts: i64) -> ClaudeData {
    for window in &mut data.windows {
        let reset_passed = window
            .resets_at
            .as_deref()
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            .is_some_and(|at| at.timestamp() <= now_ts);
        if reset_passed {
            window.used_percent = Some(0.0);
            window.remaining_percent = Some(100.0);
            window.resets_at = None;
        }
        window.resets_in = Some(format_countdown(window.resets_at.as_deref()));
    }
    data
}

/// Cuota de todas las cuentas; sin ninguna sesión devuelve `~/.claude` con su error.
pub async fn fetch_claude_accounts(client: &reqwest::Client) -> Vec<ClaudeAccount> {
    let mut accounts = Vec::new();
    for profile in discover_profiles() {
        let usage = fetch_profile_quota(client, &profile).await;
        accounts.push(ClaudeAccount {
            label: profile.label,
            email: profile.email,
            auto_redeem: profile.auto_redeem,
            key: profile.key,
            usage,
        });
    }
    accounts
}

async fn fetch_profile_quota(client: &reqwest::Client, profile: &Profile) -> ServiceResult<ClaudeData> {
    let now = Instant::now();

    // Serve fresh cache within the 5-minute TTL (matches T3 Code) or active 429 backoff.
    if let Ok(guard) = LAST_GOOD.lock() {
        if let Some(state) = guard.get(&profile.key) {
            let within_ttl = now.duration_since(state.fetched_at) < MIN_POLL_INTERVAL;
            let in_backoff = state.backoff_until.is_some_and(|until| now < until);
            if within_ttl || in_backoff {
                return ServiceResult {
                    status: "ok".into(),
                    data: Some(refresh_cached(state.data.clone(), Utc::now().timestamp())),
                    source: Some(SOURCE.into()),
                    error: None,
                };
            }
        }
    }
    if let Ok(guard) = BACKOFF_UNTIL.lock() {
        if guard.get(&profile.key).is_some_and(|until| now < *until) {
            return ServiceResult {
                status: "error".into(),
                data: None,
                source: Some(SOURCE.into()),
                error: Some("Esperando límite temporal de Claude (HTTP 429)".into()),
            };
        }
    }

    match fetch_live(client, &profile.dir).await {
        Ok(data) => {
            if let Ok(mut b) = BACKOFF_UNTIL.lock() {
                b.remove(&profile.key);
            }
            if let Ok(mut last) = LAST_GOOD.lock() {
                last.insert(profile.key.clone(), CacheState {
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
            if let Some(until) = until {
                if let Ok(mut b) = BACKOFF_UNTIL.lock() {
                    b.insert(profile.key.clone(), until);
                }
            }
            let cached = LAST_GOOD.lock().ok().and_then(|mut guard| {
                if let Some(state) = guard.get_mut(&profile.key) {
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
                    data: Some(refresh_cached(data, Utc::now().timestamp())),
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

async fn redeem_checked(client: &reqwest::Client, profile: &Profile, previous: &ClaudeData) -> Result<bool, String> {
    if due_credit(previous, Utc::now().timestamp()).is_none() {
        return Ok(false);
    }

    // Re-read fresh quota & grants before consuming any credit.
    let fresh = fetch_live(client, &profile.dir).await.map_err(|e| match e {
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
    let creds = read_credentials(&profile.dir)?;
    let org_uuid = match creds.organization_uuid.clone() {
        Some(uuid) => uuid,
        None => read_organization_uuid(&profile.dir)?,
    };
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
                last.remove(&profile.key);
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

/// Canjea los créditos por vencer de cada cuenta autorizada, con su propia sesión.
/// Devuelve si alguno se aplicó y los errores; el fallo de una cuenta no detiene a las demás.
pub async fn redeem_due(client: &reqwest::Client, accounts: &[ClaudeAccount]) -> (bool, Vec<String>) {
    let mut changed = false;
    let mut errors = Vec::new();
    if !crate::auto_reset::ENABLED.load(Ordering::Relaxed) {
        return (changed, errors);
    }
    let now = Utc::now().timestamp();
    let due: Vec<(&ClaudeAccount, &ClaudeData)> = accounts
        .iter()
        .filter(|a| a.auto_redeem && a.usage.status == "ok")
        .filter_map(|a| Some((a, a.usage.data.as_ref()?)))
        .filter(|(_, data)| due_credit(data, now).is_some())
        .collect();
    if due.is_empty() {
        return (changed, errors);
    }
    let profiles = discover_profiles();
    for (account, data) in due {
        // La clave asegura que el crédito se gaste en la misma cuenta que lo mostró.
        let Some(profile) = profiles.iter().find(|p| p.auto_redeem && p.key == account.key) else {
            continue;
        };
        let applied = match redeem_checked(client, profile, data).await {
            Ok(false) => continue,
            Ok(true) => true,
            Err(error) => {
                errors.push(format!("{}: {}", account.label, error));
                false
            }
        };
        changed |= applied;
        if let Ok(mut status) = AUTO_STATUS.lock() {
            status.insert(account.key.clone(), applied);
        }
    }
    (changed, errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write_profile(home: &Path, dir: &str, account: Value, credentials: Value) {
        let path = home.join(dir);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join(".credentials.json"), json!({ "claudeAiOauth": credentials }).to_string()).unwrap();
        let config = if dir == ".claude" { home.join(".claude.json") } else { path.join(".claude.json") };
        std::fs::write(config, json!({ "oauthAccount": account }).to_string()).unwrap();
    }

    #[test]
    fn discovers_each_account_once_with_its_own_identity() {
        let home = std::env::temp_dir().join(format!("aum_claude_profiles_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let far = Utc::now().timestamp_millis() + 3_600_000;
        let creds = |account: &str, org: &str, exp: i64| {
            json!({"accessToken": "t", "expiresAt": exp, "accountUuid": account, "organizationUuid": org})
        };
        let ana = json!({"accountUuid": "a", "emailAddress": "ana@x.cl", "displayName": "Ana",
            "organizationName": "Org de Ana", "organizationType": "claude_pro"});
        let lab = json!({"accountUuid": "b", "emailAddress": "bea@lab.cl", "displayName": "Bea",
            "organizationName": "Lab", "organizationType": "claude_team"});
        write_profile(&home, ".claude", ana.clone(), creds("a", "o1", 1)); // token vencido
        write_profile(&home, ".claude_copia", ana.clone(), creds("a", "o1", far)); // misma cuenta, vigente
        write_profile(&home, ".claude_personal", lab, creds("b", "o2", far));
        write_profile(&home, ".claude_viejo", ana, creds("c", "o3", far)); // .claude.json de otra cuenta
        std::fs::create_dir_all(home.join(".claude_sin_sesion")).unwrap();

        // CLAUDE_CONFIG_DIR suma un perfil; no reemplaza a ~/.claude ni duplica uno ya listado.
        let found = discover_profiles_in(&home, Some(home.join(".claude_personal")));
        let _ = std::fs::remove_dir_all(&home);

        let seen: Vec<_> = found.iter().map(|p| (p.label.as_str(), p.email.as_deref(), p.auto_redeem)).collect();
        assert_eq!(seen, vec![
            ("Ana", Some("ana@x.cl"), true),
            ("Lab", Some("bea@lab.cl"), true),
            ("claude_viejo", None, false),
        ]);
        assert!(found[0].dir.ends_with(".claude_copia")); // se lee con el token que sigue vigente
    }

    #[test]
    fn without_sessions_keeps_the_default_profile() {
        let home = std::env::temp_dir().join(format!("aum_claude_vacio_{}", std::process::id()));
        let found = discover_profiles_in(&home, None);
        assert_eq!(found.len(), 1);
        assert!(found[0].dir.ends_with(".claude"));
        assert!(read_credentials(&found[0].dir).is_err());
    }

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
    fn cached_window_is_full_once_its_reset_time_passes() {
        let body = json!({
            "five_hour": {"utilization": 100.0, "resets_at": "2099-11-03T05:00:00+00:00"},
            "seven_day": {"utilization": 88.0, "resets_at": "2099-11-09T04:00:00+00:00"}
        });
        let reset = DateTime::parse_from_rfc3339("2099-11-03T05:00:00+00:00").unwrap().timestamp();

        let before = refresh_cached(parse_usage(&body, None), reset - 1);
        assert_eq!(before.windows[0].remaining_percent, Some(0.0));
        assert!(before.windows[0].resets_at.is_some());

        let after = refresh_cached(parse_usage(&body, None), reset);
        assert_eq!(after.windows[0].used_percent, Some(0.0));
        assert_eq!(after.windows[0].remaining_percent, Some(100.0));
        assert_eq!(after.windows[0].resets_at, None);
        assert_eq!(after.windows[0].resets_in.as_deref(), Some("N/A"));
        assert_eq!(after.windows[1].remaining_percent, Some(12.0)); // la semanal sigue en curso
        assert!(after.windows[1].resets_at.is_some());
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
