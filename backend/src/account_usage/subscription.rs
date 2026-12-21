use anyhow::{Context, Result, bail};
use reqwest::{Client, RequestBuilder};
use serde_json::Value;

use super::{
    MAX_ACCOUNT_USAGE_RESPONSE_BYTES, account_usage_http_client, official_account_request,
    string_field, unix_timestamp,
};
use crate::official_accounts::{OfficialAccountRecord, jwt_claims};

const CHATGPT_API: &str = "https://chatgpt.com/backend-api";

pub(crate) async fn query_subscription_expiry(
    record: &OfficialAccountRecord,
    upstream_proxy: Option<&str>,
) -> Result<Option<u64>> {
    let token = record.auth["tokens"]["access_token"]
        .as_str()
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .context("Codex 官方访问令牌缺失")?;
    let account_id = record
        .account_id
        .clone()
        .or_else(|| organization_id(&record.auth, token));
    let client = account_usage_http_client(upstream_proxy)?;
    fetch_expiry(&client, CHATGPT_API, token, account_id.as_deref()).await
}

// 组织 ID 可能指向另一个工作区，仅在登录信息没有 ChatGPT 账号 ID 时使用。
fn organization_id(auth: &Value, access_token: &str) -> Option<String> {
    let namespace = "https://api.openai.com/auth";
    if let Some(claims) = auth["tokens"]["id_token"].as_str().and_then(jwt_claims)
        && let Some(orgs) = claims[namespace]["organizations"].as_array()
        && let Some(org) = orgs
            .iter()
            .find(|org| org["is_default"] == true)
            .or_else(|| orgs.first())
        && let Some(id) = string_field(org, &["id"])
    {
        return Some(id);
    }
    let claims = jwt_claims(access_token)?;
    string_field(&claims[namespace], &["poid"])
}

async fn request_json(request: RequestBuilder, token: &str) -> Result<Value> {
    let response = official_account_request(request, token)
        .header("Origin", "https://chatgpt.com")
        .header("Referer", "https://chatgpt.com/")
        .send()
        .await
        .context("请求官方订阅信息失败")?;
    if !response.status().is_success() {
        bail!("官方订阅接口返回 {}", response.status());
    }
    let body = crate::http_response::read_bounded_body(
        response,
        MAX_ACCOUNT_USAGE_RESPONSE_BYTES,
        "官方订阅响应",
    )
    .await?;
    serde_json::from_slice(&body).context("官方订阅响应格式无效")
}

async fn fetch_expiry(
    client: &Client,
    base: &str,
    token: &str,
    account_id: Option<&str>,
) -> Result<Option<u64>> {
    let check = request_json(
        client.get(format!("{base}/accounts/check/v4-2023-04-27")),
        token,
    )
    .await;
    let mut target_id = account_id;
    if let Ok(payload) = &check
        && let Some((id, entry)) = matching_account(payload, account_id)
    {
        if let Ok(Some(expires_at)) = future_expiry(&entry["entitlement"]["expires_at"]) {
            return Ok(Some(expires_at));
        }
        target_id = Some(id);
    }

    // 部分 Plus 账号只有订阅接口提供本期截止时间。工作区不匹配时也只查原账号。
    let Some(id) = target_id.filter(|id| !id.is_empty() && *id != "default") else {
        return check.map(|_| None);
    };
    let subscription = request_json(
        client
            .get(format!("{base}/subscriptions"))
            .query(&[("account_id", id)]),
        token,
    )
    .await?;
    match &subscription["active_until"] {
        Value::Null => Ok(None),
        Value::String(value) if value.trim().is_empty() => Ok(None),
        value => future_expiry(value),
    }
}

fn future_expiry(value: &Value) -> Result<Option<u64>> {
    let invalid = "官方返回的套餐到期时间格式无效";
    let text = value
        .as_str()
        .map(str::trim)
        .filter(|text| text.is_ascii())
        .context(invalid)?;
    let time = chrono::DateTime::parse_from_rfc3339(text).context(invalid)?;
    Ok(u64::try_from(time.timestamp())
        .ok()
        .filter(|time| *time > unix_timestamp()))
}

fn matching_account<'a>(
    payload: &'a Value,
    account_id: Option<&str>,
) -> Option<(&'a str, &'a Value)> {
    let accounts = payload["accounts"].as_object()?;
    let mut candidates = accounts.iter().filter_map(|(key, entry)| {
        let account = &entry["account"];
        if deactivated(entry) || deactivated(account) {
            return None;
        }
        // 映射键可能是 default，优先使用记录里的实际账号 ID。
        let id = account["account_id"]
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .unwrap_or(key);
        Some((id, entry))
    });
    if let Some(expected) = account_id {
        return candidates.find(|(id, _)| id.eq_ignore_ascii_case(expected));
    }
    // 仅凭访问令牌导入时可能没有 ID。多工作区下不能随意挑一个付费套餐。
    candidates.find(|(_, entry)| accounts.len() == 1 || entry["account"]["is_default"] == true)
}

fn deactivated(value: &Value) -> bool {
    ["deactivated", "is_deactivated", "disabled", "is_disabled"]
        .iter()
        .any(|key| value[*key] == true)
        || ["deactivated_at", "disabled_at", "deleted_at"]
            .iter()
            .any(|key| {
                value[*key]
                    .as_str()
                    .is_some_and(|date| !date.trim().is_empty())
            })
        || ["status", "state"].iter().any(|key| {
            value[*key].as_str().is_some_and(|status| {
                matches!(
                    status.trim().to_ascii_lowercase().as_str(),
                    "deactivated" | "disabled" | "deleted" | "inactive" | "suspended"
                )
            })
        })
}
