//! Read-only subset of the CLIProxyAPI management API, served from the cached snapshot.
//!
//! T3 Code reads extra usage-limit accounts from a "cliproxy" hub (`usageLimitSources` setting):
//! `GET v0/management/auth-files` lists accounts, and `POST v0/management/api-call` proxies the
//! provider's usage requests. Answering from the snapshot lets T3 show Codex accounts it cannot
//! see natively (e.g. the OpenCode login) without exposing tokens or spending reset credits.

use serde_json::{json, Value};

use crate::models::{AllQuotasSnapshot, CodexAccount, CodexWindow};

const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const CREDITS_URL: &str = "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";
/// T3 reads the `~/.codex` login natively; listing it here would duplicate it.
const NATIVE_LABEL: &str = "Codex";

fn hub_accounts(snapshot: &AllQuotasSnapshot) -> impl Iterator<Item = &CodexAccount> {
    snapshot.codex.data.iter()
        .flat_map(|data| data.accounts.iter())
        .filter(|account| account.label != NATIVE_LABEL && account.account_id.is_some())
}

pub fn auth_files(snapshot: &AllQuotasSnapshot) -> Value {
    let files: Vec<Value> = hub_accounts(snapshot).map(|account| {
        let id = account.account_id.as_deref().unwrap_or_default();
        let mut id_token = json!({ "chatgpt_account_id": id });
        if let Some(plan) = &account.plan_type {
            id_token["plan_type"] = json!(plan);
        }
        let mut file = json!({ "id": id, "auth_index": id, "provider": "codex", "id_token": id_token });
        if let Some(email) = &account.email {
            file["email"] = json!(email);
        }
        file
    }).collect();
    json!({ "files": files })
}

fn window_json(window: Option<&CodexWindow>) -> Value {
    match window {
        Some(CodexWindow { used_percent: Some(used), window_hours, resets_at, .. }) => json!({
            "used_percent": used,
            "reset_at": resets_at,
            "limit_window_seconds": (window_hours * 3600.0).round() as i64,
        }),
        _ => Value::Null,
    }
}

fn wrap(status_code: u16, body: Value) -> Value {
    json!({ "status_code": status_code, "body": body.to_string() })
}

/// Answers an `api-call` request body. Anything not a known read gets an inner error status.
pub fn api_call(snapshot: &AllQuotasSnapshot, request: &Value) -> Value {
    let auth_index = request.get("auth_index").and_then(Value::as_str);
    let method = request.get("method").and_then(Value::as_str);
    let url = request.get("url").and_then(Value::as_str);
    let Some(account) = hub_accounts(snapshot).find(|a| a.account_id.as_deref() == auth_index) else {
        return wrap(404, json!({ "error": "unknown account" }));
    };
    if method != Some("GET") {
        // Includes reset-credit redemption: this hub never spends credits.
        return wrap(403, json!({ "error": "read-only hub" }));
    }
    if account.status.as_deref() != Some("ok") {
        return wrap(502, json!({ "error": account.error.as_deref().unwrap_or("usage unavailable") }));
    }
    match url {
        Some(USAGE_URL) => {
            let mut body = json!({
                "rate_limit": {
                    "primary_window": window_json(account.primary.as_ref()),
                    "secondary_window": window_json(account.secondary.as_ref()),
                }
            });
            if let Some(plan) = &account.plan_type {
                body["plan_type"] = json!(plan);
            }
            wrap(200, body)
        }
        Some(CREDITS_URL) => {
            let credits: Vec<Value> = account.reset_credits.iter()
                .flat_map(|rc| rc.credits.iter())
                .filter_map(|c| Some(json!({
                    "id": c.id.as_deref()?,
                    "status": "available",
                    "reset_type": "codex_rate_limits",
                    "expires_at": c.expires_at.as_deref()?,
                })))
                .collect();
            wrap(200, json!({ "credits": credits }))
        }
        _ => wrap(404, json!({ "error": "unsupported url" })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{CodexData, ResetCredit, ResetCredits, ServiceResult};

    fn window(used: Option<f64>) -> CodexWindow {
        CodexWindow { used_percent: used, remaining_percent: None, window_hours: 5.0,
            resets_at: Some(1_700_000_000), resets_at_iso: None, resets_in: None }
    }

    fn account(label: &str, id: &str, status: &str) -> CodexAccount {
        CodexAccount {
            label: label.into(), account_id: Some(id.into()), email: Some(format!("{id}@x")),
            plan_type: Some("plus".into()), primary: Some(window(Some(41.0))), secondary: Some(window(None)),
            reset_credits: Some(ResetCredits { available_count: Some(1), credits: vec![
                ResetCredit { id: Some("c1".into()), expires_at: Some("2099-01-01T00:00:00Z".into()), kind: None },
            ]}),
            status: Some(status.into()), error: None,
        }
    }

    fn snapshot() -> AllQuotasSnapshot {
        AllQuotasSnapshot {
            antigravity: ServiceResult::default(),
            codex: ServiceResult { data: Some(CodexData { summary: None, accounts: vec![
                account("Codex", "native", "ok"), account("OpenCode", "oc", "ok"), account("Hermes", "bad", "error"),
            ]}), ..ServiceResult::default() },
            zai: ServiceResult::default(),
            claude: ServiceResult::default(),
            claude_accounts: Vec::new(),
            timestamp: "t".into(),
        }
    }

    fn inner(response: &Value) -> (u64, Value) {
        let body = serde_json::from_str(response["body"].as_str().expect("body must be a JSON string")).unwrap();
        (response["status_code"].as_u64().unwrap(), body)
    }

    #[test]
    fn lists_non_native_codex_accounts() {
        let files = auth_files(&snapshot());
        let ids: Vec<&str> = files["files"].as_array().unwrap().iter().map(|f| f["auth_index"].as_str().unwrap()).collect();
        assert_eq!(ids, ["oc", "bad"]);
        assert_eq!(files["files"][0]["provider"], "codex");
        assert_eq!(files["files"][0]["id_token"]["chatgpt_account_id"], "oc");
    }

    #[test]
    fn usage_matches_codex_wham_shape() {
        let (status, body) = inner(&api_call(&snapshot(), &json!({"auth_index": "oc", "method": "GET", "url": USAGE_URL})));
        assert_eq!(status, 200);
        assert_eq!(body["rate_limit"]["primary_window"]["used_percent"], 41.0);
        assert_eq!(body["rate_limit"]["primary_window"]["reset_at"], 1_700_000_000);
        assert_eq!(body["rate_limit"]["primary_window"]["limit_window_seconds"], 18_000);
        assert!(body["rate_limit"]["secondary_window"].is_null(), "unknown usage must not become 0%");
    }

    #[test]
    fn credits_are_listed_but_never_consumed() {
        let snap = snapshot();
        let (status, body) = inner(&api_call(&snap, &json!({"auth_index": "oc", "method": "GET", "url": CREDITS_URL})));
        assert_eq!(status, 200);
        assert_eq!(body["credits"][0]["reset_type"], "codex_rate_limits");
        let consume = json!({"auth_index": "oc", "method": "POST", "url": format!("{CREDITS_URL}/consume"), "data": "{}"});
        assert_eq!(inner(&api_call(&snap, &consume)).0, 403);
    }

    #[test]
    fn failed_or_unknown_accounts_report_errors() {
        let snap = snapshot();
        assert_eq!(inner(&api_call(&snap, &json!({"auth_index": "bad", "method": "GET", "url": USAGE_URL}))).0, 502);
        assert_eq!(inner(&api_call(&snap, &json!({"auth_index": "native", "method": "GET", "url": USAGE_URL}))).0, 404);
    }
}
