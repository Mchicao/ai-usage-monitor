use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use std::{env, fs};

use chrono::Utc;
use serde::Deserialize;

use crate::models::{format_countdown, AntigravityData, QuotaGroup, ServiceResult};

const AGY_USAGE_TIMEOUT: Duration = Duration::from_secs(30);

const STRIPPED_ENV_VARS: &[&str] = &[
    "AGY_ACP_FORCE_FILE_STORAGE",
    "AGY_CLI_DISABLE_AUTO_UPDATE",
    "AGY_PRINT_TIMEOUT",
    "ANTIGRAVITY_AGENT",
    "ANTIGRAVITY_AGENTAPI_EXE",
    "ANTIGRAVITY_APP_DATA_DIR",
    "ANTIGRAVITY_CONVERSATION_ID",
    "ANTIGRAVITY_CSRF_TOKEN",
    "ANTIGRAVITY_LS_ADDRESS",
    "ANTIGRAVITY_LS_VERSION",
    "ANTIGRAVITY_SOURCE_METADATA",
    "ANTIGRAVITY_TRAJECTORY_ID",
    "GEMINI_HOME",
    "SSH_CLIENT",
    "SSH_CONNECTION",
    "SSH_TTY",
];

#[derive(Debug, Deserialize)]
struct AgyUsageEnvelope {
    status: String,
    command: Option<AgyUsageCommand>,
}

#[derive(Debug, Deserialize)]
struct AgyUsageCommand {
    name: String,
    data: Option<AgyUsageData>,
}

#[derive(Debug, Deserialize)]
struct AgyUsageData {
    #[serde(default)]
    groups: Vec<AgyUsageGroup>,
}

#[derive(Debug, Deserialize)]
struct AgyUsageGroup {
    name: Option<String>,
    #[serde(default)]
    buckets: Vec<AgyUsageBucket>,
}

#[derive(Debug, Deserialize)]
struct AgyUsageBucket {
    window: Option<String>,
    remaining_fraction: Option<f64>,
    reset_time: Option<String>,
}

fn antigravity_family(label: &str) -> Option<&'static str> {
    let name = label.to_lowercase();
    if name.contains("argon") {
        Some("Gemini 4 Argon")
    } else if name.contains("gemini") {
        Some("Gemini")
    } else if name.contains("claude") || name.contains("gpt") {
        Some("Claude y GPT")
    } else {
        None
    }
}

fn isolated_usage_home() -> PathBuf {
    let base = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir);
    base.join("ai-usage-monitor").join("agy-usage-home")
}

/// Removes log files created inside the isolated `agy-usage-home` so polling never accumulates logs.
fn cleanup_isolated_logs(home: &Path) {
    let log_dir = home.join(".gemini").join("antigravity-cli").join("log");
    let Ok(entries) = fs::read_dir(&log_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let _ = fs::remove_file(entry.path());
    }
}

/// Finds the most recently updated T3 Code Antigravity OAuth token file, if present.
fn find_t3_oauth_token() -> Option<PathBuf> {
    let home = env::var_os("USERPROFILE").map(PathBuf::from)?;
    let root = home.join(".t3").join("userdata").join("providers").join("antigravity");
    let entries = fs::read_dir(root).ok()?;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;

    for entry in entries.flatten() {
        let candidate = entry
            .path()
            .join("antigravity-acp")
            .join("antigravity-oauth-token");
        if let Ok(meta) = fs::metadata(&candidate) {
            if meta.is_file() {
                let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                if best.as_ref().is_none_or(|(prev, _)| mtime > *prev) {
                    best = Some((mtime, candidate));
                }
            }
        }
    }

    best.map(|(_, path)| path)
}

fn parse_agy_usage_json(raw: &str) -> Result<AntigravityData, String> {
    let envelope: AgyUsageEnvelope =
        serde_json::from_str(raw.trim()).map_err(|e| format!("JSON inválido de agy usage: {e}"))?;

    if envelope.status != "SUCCESS" {
        return Err(format!("agy usage devolvió estado {}", envelope.status));
    }

    let Some(command) = envelope.command else {
        return Err("agy usage no incluyó bloque command".to_string());
    };
    if command.name != "usage" {
        return Err(format!("Comando inesperado de agy: {}", command.name));
    }
    let Some(data) = command.data else {
        return Err("agy usage no incluyó datos de cuota".to_string());
    };

    let mut map: BTreeMap<&'static str, QuotaGroup> = BTreeMap::new();

    for raw_group in data.groups {
        let Some(name) = raw_group.name.as_deref() else {
            continue;
        };
        let Some(family) = antigravity_family(name) else {
            continue;
        };

        for bucket in raw_group.buckets {
            let Some(frac) = bucket.remaining_fraction else {
                continue;
            };
            if !frac.is_finite() {
                continue;
            }
            let pct = (frac.clamp(0.0, 1.0) * 1000.0).round() / 10.0;
            let reset_at = bucket
                .reset_time
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

            let group = map.entry(family).or_insert_with(|| QuotaGroup {
                label: family.to_string(),
                remaining_5h_percent: None,
                reset_5h_at: None,
                reset_5h_in: None,
                weekly_remaining_percent: None,
                reset_weekly_at: None,
                reset_weekly_in: None,
                model_count: 0,
            });

            match bucket.window.as_deref() {
                Some("5h") => {
                    group.remaining_5h_percent = Some(pct);
                    group.reset_5h_at = reset_at.clone();
                    group.reset_5h_in = Some(format_countdown(reset_at.as_deref()));
                }
                Some("weekly") => {
                    group.weekly_remaining_percent = Some(pct);
                    group.reset_weekly_at = reset_at.clone();
                    group.reset_weekly_in = Some(format_countdown(reset_at.as_deref()));
                }
                _ => {}
            }
        }
    }

    if map.is_empty() {
        return Err("agy usage no devolvió grupos de cuota utilizables".to_string());
    }

    let mut groups = Vec::new();
    for key in ["Claude y GPT", "Gemini", "Gemini 4 Argon"] {
        if let Some(g) = map.remove(key) {
            groups.push(g);
        }
    }

    Ok(AntigravityData {
        timestamp: Utc::now().to_rfc3339(),
        method: "agy".to_string(),
        groups,
        stale: false,
    })
}

async fn run_agy_usage(home: &Path, use_file_storage: bool) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new("agy");
    cmd.args(["usage", "--json"])
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    for var in STRIPPED_ENV_VARS {
        cmd.env_remove(var);
    }

    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");

    if use_file_storage {
        cmd.env("AGY_ACP_FORCE_FILE_STORAGE", "1")
            .env("SSH_CONNECTION", "127.0.0.1 0 127.0.0.1 0");
    }

    #[cfg(windows)]
    {
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }

    let output = tokio::time::timeout(AGY_USAGE_TIMEOUT, cmd.output())
        .await
        .map_err(|_| "Tiempo de espera agotado ejecutando agy usage --json".to_string())?
        .map_err(|e| format!("No se pudo ejecutar agy usage --json: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("agy usage salió con código {:?}", output.status.code())
        } else {
            stderr
        });
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub async fn fetch_antigravity_quota(_client: &reqwest::Client) -> ServiceResult<AntigravityData> {
    let home = isolated_usage_home();
    if let Err(e) = fs::create_dir_all(&home) {
        return ServiceResult {
            status: "error".to_string(),
            data: None,
            source: Some("agy usage --json".to_string()),
            error: Some(format!("No se pudo crear directorio aislado para agy: {e}")),
        };
    }

    // 1. Primary path: official `agy usage --json` in an isolated HOME (no MCP servers, no auto-update)
    //    authenticating via the user's native OS keyring.
    let primary_err = match run_agy_usage(&home, false).await {
        Ok(stdout) => match parse_agy_usage_json(&stdout) {
            Ok(data) => {
                cleanup_isolated_logs(&home);
                return ServiceResult {
                    status: "ok".to_string(),
                    data: Some(data),
                    source: Some("agy usage --json".to_string()),
                    error: None,
                };
            }
            Err(e) => e,
        },
        Err(e) => e,
    };

    // 2. Fallback: mirror T3 Code's file-based OAuth token copy when keyring has no CLI login.
    if let Some(src_token) = find_t3_oauth_token() {
        let dst_token = home
            .join(".gemini")
            .join("antigravity-cli")
            .join("antigravity-oauth-token");
        if let Some(parent) = dst_token.parent() {
            if fs::create_dir_all(parent).is_ok() && fs::copy(&src_token, &dst_token).is_ok() {
                if let Ok(stdout) = run_agy_usage(&home, true).await {
                    if let Ok(data) = parse_agy_usage_json(&stdout) {
                        cleanup_isolated_logs(&home);
                        return ServiceResult {
                            status: "ok".to_string(),
                            data: Some(data),
                            source: Some("agy usage --json".to_string()),
                            error: None,
                        };
                    }
                }
            }
        }
    }

    cleanup_isolated_logs(&home);

    ServiceResult {
        status: "error".to_string(),
        data: None,
        source: Some("agy usage --json".to_string()),
        error: Some(primary_err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_official_agy_usage_json() {
        let sample = r#"{
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {
                                    "id": "gemini-weekly",
                                    "window": "weekly",
                                    "remaining_fraction": 0.37823066,
                                    "reset_time": "2099-12-12T21:51:53Z"
                                },
                                {
                                    "id": "gemini-5h",
                                    "window": "5h",
                                    "remaining_fraction": 0.87460684,
                                    "reset_time": "2099-12-09T05:50:22Z"
                                }
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "buckets": [
                                { "id": "3p-weekly", "window": "weekly", "remaining_fraction": 1.0 },
                                { "id": "3p-5h", "window": "5h", "remaining_fraction": 1.0 }
                            ]
                        }
                    ]
                }
            }
        }"#;

        let parsed = parse_agy_usage_json(sample).expect("valid official JSON should parse");
        assert_eq!(parsed.method, "agy");
        assert!(!parsed.stale);
        assert_eq!(parsed.groups.len(), 2);

        assert_eq!(parsed.groups[0].label, "Claude y GPT");
        assert_eq!(parsed.groups[0].remaining_5h_percent, Some(100.0));
        assert_eq!(parsed.groups[0].weekly_remaining_percent, Some(100.0));
        assert_eq!(parsed.groups[0].reset_5h_at, None);

        assert_eq!(parsed.groups[1].label, "Gemini");
        assert_eq!(parsed.groups[1].remaining_5h_percent, Some(87.5));
        assert_eq!(parsed.groups[1].weekly_remaining_percent, Some(37.8));
        assert_eq!(
            parsed.groups[1].reset_5h_at.as_deref(),
            Some("2099-12-09T05:50:22Z")
        );
    }

    #[test]
    fn rejects_non_success_or_empty_usage_json() {
        assert!(parse_agy_usage_json(r#"{"status":"ERROR"}"#).is_err());
        assert!(parse_agy_usage_json(
            r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[]}}}"#
        )
        .is_err());
        assert!(parse_agy_usage_json("not json").is_err());
    }
}
