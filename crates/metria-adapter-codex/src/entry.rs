//! Codex rollout JSONL 容错解析。

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use metria_core::model::{QUOTA_PERCENT_BP_MAX, QUOTA_WINDOW_MINUTES_MAX};
use serde::Deserialize;

/// 顶层事件（所有事件均有 timestamp/type，payload 结构随 type 变化）。
#[derive(Debug, Deserialize)]
pub struct RawEvent {
    pub timestamp: Option<String>,
    #[serde(rename = "type")]
    pub event_type: String,
    pub payload: Option<serde_json::Value>,
}

/// session_meta payload。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct SessionMeta {
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub cli_version: Option<String>,
    pub model_provider: Option<String>,
    pub timestamp: Option<String>,
    #[serde(default)]
    pub creator_account_id: Option<String>,
    #[serde(default)]
    pub account_scoped: Option<bool>,
}

/// token_count payload。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TokenCount {
    pub info: Option<TokenCountInfo>,
    /// 额度对象独立保存为 JSON，损坏时不能阻断 `info` 中的 Token 解析。
    #[serde(default)]
    pub rate_limits: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TokenCountInfo {
    pub last_token_usage: Option<UsageSummary>,
    pub total_token_usage: Option<UsageSummary>,
    pub model_context_window: Option<i64>,
}

/// Usage 摘要（Codex 字段）。
#[derive(Debug, Deserialize, Default, Clone)]
#[serde(rename_all = "snake_case")]
pub struct UsageSummary {
    pub input_tokens: Option<i64>,
    pub cached_input_tokens: Option<i64>,
    pub cache_write_input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub reasoning_output_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
}

/// 从 `token_count.rate_limits` 归一化出的单个额度窗口。
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedQuotaWindow {
    pub limit_id: String,
    pub plan_type: Option<String>,
    pub window_minutes: i64,
    pub used_percent_bp: i32,
    pub resets_at: Option<DateTime<Utc>>,
}

pub fn parse_subscription_quota(
    rate_limits: &serde_json::Value,
) -> (Vec<ParsedQuotaWindow>, Vec<String>) {
    let mut warnings = Vec::new();
    let Some(obj) = rate_limits.as_object() else {
        warnings.push("rate_limits 不是对象".into());
        return (Vec::new(), warnings);
    };

    let limit_id = match obj.get("limit_id") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(value)) => {
            let value = value.trim().to_ascii_lowercase();
            (!value.is_empty()).then_some(value)
        }
        Some(_) => {
            warnings.push("rate_limits.limit_id 必须是字符串".into());
            return (Vec::new(), warnings);
        }
    };

    let plan_type = match obj.get("plan_type") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(value)) => {
            let value = value.trim().to_ascii_lowercase();
            if value.is_empty() || value == "unknown" {
                None
            } else if value.len() > 64 {
                warnings.push("rate_limits.plan_type 超过 64 字节".into());
                None
            } else {
                Some(value)
            }
        }
        Some(_) => {
            warnings.push("rate_limits.plan_type 必须是字符串".into());
            None
        }
    };

    let resolved_limit = match limit_id.as_deref() {
        Some("codex" | "premium") => limit_id.unwrap_or_default(),
        Some(_) => return (Vec::new(), warnings),
        None if plan_type.as_deref().is_some_and(is_known_chatgpt_plan) => "codex".to_string(),
        None => return (Vec::new(), warnings),
    };

    let mut windows = Vec::new();
    let mut seen_windows = HashSet::new();
    for slot in ["primary", "secondary"] {
        let Some(raw) = obj.get(slot) else {
            continue;
        };
        if raw.is_null() {
            continue;
        }
        let Some(window) = raw.as_object() else {
            warnings.push(format!("rate_limits.{slot} 必须是对象"));
            continue;
        };

        let window_minutes = match window.get("window_minutes").and_then(|v| v.as_i64()) {
            Some(value) if (1..=QUOTA_WINDOW_MINUTES_MAX).contains(&value) => value,
            _ => {
                warnings.push(format!(
                    "rate_limits.{slot}.window_minutes 缺失或超出 1..={QUOTA_WINDOW_MINUTES_MAX}"
                ));
                continue;
            }
        };
        let used_percent = match window.get("used_percent").and_then(|v| v.as_f64()) {
            Some(value) if value.is_finite() && (0.0..=100.0).contains(&value) => value,
            _ => {
                warnings.push(format!(
                    "rate_limits.{slot}.used_percent 缺失或超出 0..=100"
                ));
                continue;
            }
        };
        let used_percent_bp = (used_percent * 100.0).round() as i32;
        if !(0..=QUOTA_PERCENT_BP_MAX).contains(&used_percent_bp) {
            warnings.push(format!(
                "rate_limits.{slot}.used_percent 无法转换为 basis point"
            ));
            continue;
        }

        let resets_at = match window.get("resets_at") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => match value
                .as_i64()
                .filter(|seconds| *seconds > 0)
                .and_then(|seconds| DateTime::<Utc>::from_timestamp(seconds, 0))
            {
                Some(value) => Some(value),
                None => {
                    warnings.push(format!("rate_limits.{slot}.resets_at 非法"));
                    None
                }
            },
        };

        if !seen_windows.insert(window_minutes) {
            warnings.push(format!("rate_limits.{slot} 与已有窗口时长重复，已忽略"));
            continue;
        }
        windows.push(ParsedQuotaWindow {
            limit_id: resolved_limit.clone(),
            plan_type: plan_type.clone(),
            window_minutes,
            used_percent_bp,
            resets_at,
        });
    }

    (windows, warnings)
}

fn is_known_chatgpt_plan(value: &str) -> bool {
    matches!(
        value,
        "free"
            | "go"
            | "plus"
            | "pro"
            | "prolite"
            | "promax"
            | "team"
            | "self_serve_business_prolite"
            | "self_serve_business_usage_based"
            | "business"
            | "ent26"
            | "hc_consumption"
            | "law"
            | "finserv"
            | "enterprise_cbp_automation"
            | "enterprise_cbp_usage_based"
            | "enterprise"
            | "edu"
            | "edu_plus"
            | "edu_pro"
            | "sci"
            | "sci_plus"
    )
}

impl UsageSummary {
    pub fn is_empty(&self) -> bool {
        self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.cached_input_tokens.is_none()
            && self.cache_write_input_tokens.is_none()
            && self.reasoning_output_tokens.is_none()
    }
}

/// response_item message payload。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct MessagePayload {
    pub id: Option<String>,
    pub role: Option<String>,
    pub content: Option<Vec<ContentItem>>,
}

#[derive(Debug, Deserialize)]
pub struct ContentItem {
    #[serde(rename = "type")]
    pub item_type: String,
    pub text: Option<String>,
}

/// custom_tool_call / function_call payload。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ToolCallPayload {
    pub id: Option<String>,
    pub name: Option<String>,
    pub arguments: Option<String>,
    pub input: Option<serde_json::Value>,
    pub call_id: Option<String>,
}

/// custom_tool_call_output / function_call_output payload。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ToolCallOutputPayload {
    pub call_id: Option<String>,
    pub output: Option<serde_json::Value>,
    pub is_error: Option<bool>,
}

/// event_msg 中的 user_message payload。
#[derive(Debug, Deserialize)]
pub struct UserMessagePayload {
    pub message: Option<String>,
}

/// reasoning payload。
///
/// 新 rollout 的 `summary` 是 `[{type,text}]` 数组（常见为空数组），旧格式是字符串；
/// 用 untagged 兼容两种形态，避免解析失败导致 reasoning 时序与摘要丢失。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ReasoningPayload {
    pub id: Option<String>,
    pub summary: Option<ReasoningSummary>,
    pub content: Option<serde_json::Value>,
    pub encrypted_content: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum ReasoningSummary {
    Text(String),
    Blocks(Vec<ReasoningSummaryBlock>),
}

#[derive(Debug, Deserialize)]
pub struct ReasoningSummaryBlock {
    pub text: Option<String>,
}

impl ReasoningSummary {
    /// 归一化为纯文本；空数组或无文本时返回 None。
    pub fn text(&self) -> Option<String> {
        match self {
            ReasoningSummary::Text(text) => (!text.is_empty()).then(|| text.clone()),
            ReasoningSummary::Blocks(blocks) => {
                let joined = blocks
                    .iter()
                    .filter_map(|block| block.text.as_deref())
                    .filter(|text| !text.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                (!joined.is_empty()).then_some(joined)
            }
        }
    }
}

/// turn_context payload（含当前模型名）。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TurnContextPayload {
    pub model: Option<serde_json::Value>,
}

/// 从 turn_context.model 提取模型名（支持对象 {name} 或字符串）。
pub fn model_name_from(v: &Option<serde_json::Value>) -> Option<String> {
    let v = v.as_ref()?;
    if let Some(s) = v.as_str() {
        if s.is_empty() {
            None
        } else {
            Some(s.to_string())
        }
    } else {
        v.get("name")
            .and_then(|n| n.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    }
}

/// 解析 RFC3339 时间戳。
pub fn parse_timestamp(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_session_meta() {
        let line = r#"{"timestamp":"2026-07-04T04:07:07.607Z","type":"session_meta","payload":{"session_id":"abc","cwd":"/home/x","cli_version":"0.142.5","model_provider":"custom","creator_account_id":"acct-synthetic","account_scoped":true}}"#;
        let e: RawEvent = serde_json::from_str(line).unwrap();
        assert_eq!(e.event_type, "session_meta");
        let meta: SessionMeta = serde_json::from_value(e.payload.unwrap()).unwrap();
        assert_eq!(meta.session_id.as_deref(), Some("abc"));
        assert_eq!(meta.cli_version.as_deref(), Some("0.142.5"));
        assert_eq!(meta.creator_account_id.as_deref(), Some("acct-synthetic"));
        assert_eq!(meta.account_scoped, Some(true));
    }

    #[test]
    fn parse_token_count() {
        let line = r#"{"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":21154,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":370,"reasoning_output_tokens":107,"total_tokens":21524}},"rate_limits":{"limit_id":"codex","primary":{"used_percent":12.5,"window_minutes":300}}}}"#;
        let e: RawEvent = serde_json::from_str(line).unwrap();
        let tc: TokenCount = serde_json::from_value(e.payload.unwrap()).unwrap();
        assert!(tc.rate_limits.is_some());
        let u = tc.info.unwrap().last_token_usage.unwrap();
        assert_eq!(u.input_tokens, Some(21154));
        assert_eq!(u.reasoning_output_tokens, Some(107));
    }

    #[test]
    fn parse_quota_windows_supports_dynamic_durations() {
        let raw = serde_json::json!({
            "limit_id": "codex",
            "plan_type": "plus",
            "primary": {"used_percent": 13.5, "window_minutes": 300, "resets_at": 1798765200_i64},
            "secondary": {"used_percent": 69, "window_minutes": 10080, "resets_at": 1799370000_i64}
        });
        let (windows, warnings) = parse_subscription_quota(&raw);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].limit_id, "codex");
        assert_eq!(windows[0].plan_type.as_deref(), Some("plus"));
        assert_eq!(windows[0].window_minutes, 300);
        assert_eq!(windows[0].used_percent_bp, 1350);
        assert!(windows[0].resets_at.is_some());
        assert_eq!(windows[1].window_minutes, 10080);
        assert_eq!(windows[1].used_percent_bp, 6900);
    }

    #[test]
    fn parse_quota_skips_bad_window_but_keeps_valid_sibling() {
        let raw = serde_json::json!({
            "limit_id": "codex",
            "primary": {"used_percent": 120, "window_minutes": 300, "resets_at": 1798765200_i64},
            "secondary": {"used_percent": 42, "window_minutes": 10080}
        });
        let (windows, warnings) = parse_subscription_quota(&raw);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].window_minutes, 10080);
        assert_eq!(windows[0].used_percent_bp, 4200);
        assert_eq!(windows[0].resets_at, None);
        assert!(warnings.iter().any(|w| w.contains("primary")));
    }

    #[test]
    fn parse_quota_filters_unknown_bucket_and_falls_back_for_known_plan() {
        let unknown = serde_json::json!({
            "limit_id": "third-party",
            "primary": {"used_percent": 10, "window_minutes": 300}
        });
        assert!(parse_subscription_quota(&unknown).0.is_empty());

        let fallback = serde_json::json!({
            "plan_type": "plus",
            "primary": {"used_percent": 10, "window_minutes": 300}
        });
        let (windows, _) = parse_subscription_quota(&fallback);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].limit_id, "codex");

        let no_identity = serde_json::json!({
            "primary": {"used_percent": 10, "window_minutes": 300}
        });
        assert!(parse_subscription_quota(&no_identity).0.is_empty());
    }

    #[test]
    fn parse_message_and_tool_call() {
        let m: RawEvent = serde_json::from_str(
            r#"{"type":"response_item","payload":{"type":"message","id":"msg1","role":"assistant","content":[{"type":"output_text","text":"hi"}]}}"#,
        )
        .unwrap();
        let mp: MessagePayload = serde_json::from_value(m.payload.unwrap()).unwrap();
        assert_eq!(mp.role.as_deref(), Some("assistant"));
        assert_eq!(mp.content.unwrap()[0].item_type, "output_text");

        let t: RawEvent = serde_json::from_str(
            r#"{"type":"response_item","payload":{"type":"custom_tool_call","id":"c1","name":"Read","input":{"path":"a"},"call_id":"call1"}}"#,
        )
        .unwrap();
        let tp: ToolCallPayload = serde_json::from_value(t.payload.unwrap()).unwrap();
        assert_eq!(tp.name.as_deref(), Some("Read"));
        assert_eq!(tp.call_id.as_deref(), Some("call1"));
    }

    #[test]
    fn reasoning_summary_accepts_string_and_blocks() {
        let legacy: ReasoningPayload = serde_json::from_value(
            serde_json::json!({"type":"reasoning","id":"r1","summary":"旧格式摘要"}),
        )
        .unwrap();
        assert_eq!(
            legacy.summary.unwrap().text().as_deref(),
            Some("旧格式摘要")
        );

        let v3: ReasoningPayload = serde_json::from_value(serde_json::json!({
            "type":"reasoning","id":"r2","summary":[{"type":"summary_text","text":"新格式摘要"}]
        }))
        .unwrap();
        assert_eq!(v3.summary.unwrap().text().as_deref(), Some("新格式摘要"));

        let empty: ReasoningPayload =
            serde_json::from_value(serde_json::json!({"type":"reasoning","id":"r3","summary":[]}))
                .unwrap();
        assert_eq!(empty.summary.unwrap().text(), None);
    }

    #[test]
    fn unknown_events_tolerated() {
        let e: RawEvent = serde_json::from_str(
            r#"{"timestamp":"2026-01-01T00:00:00Z","type":"future_event","payload":{"whatever":1}}"#,
        )
        .unwrap();
        assert_eq!(e.event_type, "future_event");
    }
}
