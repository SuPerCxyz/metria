//! 订阅额度快照：服务端报告的不可变配额状态。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::ModelError;

use super::ids::{ContentHash, EventId};

/// 当前额度快照结构版本。
pub const QUOTA_SCHEMA_VERSION: u32 = 1;
/// 已用百分比最大 basis point 数（100% = 10,000 bp）。
pub const QUOTA_PERCENT_BP_MAX: i32 = 10_000;
/// 单个额度窗口的最大分钟数（365 天）。
pub const QUOTA_WINDOW_MINUTES_MAX: i64 = 525_600;

/// 一次服务端报告的 Codex 订阅额度窗口。
///
/// `account_key` 是原始账号标识的域隔离哈希；原始账号 ID 不进入模型、游标或线协议。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaSnapshot {
    pub schema_version: u32,
    pub event_id: EventId,
    pub client_id: String,
    pub account_key: ContentHash,
    pub node_id: String,
    pub source_id: String,
    pub limit_id: String,
    #[serde(default)]
    pub plan_type: Option<String>,
    pub window_minutes: i64,
    pub used_percent_bp: i32,
    #[serde(default)]
    pub resets_at: Option<DateTime<Utc>>,
    pub observed_at: DateTime<Utc>,
}

impl QuotaSnapshot {
    /// 校验字段并生成稳定的状态事件 ID。
    ///
    /// 事件 ID 不含 `observed_at`：同一账号/窗口/重置周期/已用比例反复被观测到
    /// 时保持同一个状态标识，Hub 可据此去重历史点并单独刷新新鲜度。
    pub fn finalize(mut self) -> Result<Self, ModelError> {
        self.validate()?;
        let reset_key = self
            .resets_at
            .map(|value| value.timestamp().to_string())
            .unwrap_or_else(|| "none".to_string());
        self.event_id = EventId::from_content(&format!(
            "quota:{}:{}:{}:{}:{}:{}:{}",
            self.schema_version,
            self.client_id,
            self.account_key,
            self.limit_id,
            self.window_minutes,
            reset_key,
            self.used_percent_bp
        ));
        Ok(self)
    }

    fn validate(&self) -> Result<(), ModelError> {
        if self.schema_version != QUOTA_SCHEMA_VERSION {
            return Err(ModelError::InvalidNumber {
                field: "schema_version",
                message: format!("不支持的版本 {}", self.schema_version),
            });
        }
        validate_label("client_id", &self.client_id, 64)?;
        validate_label("node_id", &self.node_id, 128)?;
        validate_label("source_id", &self.source_id, 128)?;
        validate_label("limit_id", &self.limit_id, 64)?;
        if let Some(plan) = &self.plan_type {
            validate_label("plan_type", plan, 64)?;
        }
        if self.account_key.as_str().len() != 64
            || !self
                .account_key
                .as_str()
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
        {
            return Err(ModelError::InvalidId(format!(
                "account_key 不是 64 位十六进制哈希: {}",
                self.account_key
            )));
        }
        if !(1..=QUOTA_WINDOW_MINUTES_MAX).contains(&self.window_minutes) {
            return Err(ModelError::InvalidNumber {
                field: "window_minutes",
                message: format!("必须在 1..={QUOTA_WINDOW_MINUTES_MAX} 内"),
            });
        }
        if !(0..=QUOTA_PERCENT_BP_MAX).contains(&self.used_percent_bp) {
            return Err(ModelError::InvalidNumber {
                field: "used_percent_bp",
                message: format!("必须在 0..={QUOTA_PERCENT_BP_MAX} 内"),
            });
        }
        Ok(())
    }
}

fn validate_label(field: &'static str, value: &str, max_len: usize) -> Result<(), ModelError> {
    if value.trim().is_empty() || value.len() > max_len {
        return Err(ModelError::InvalidId(format!(
            "{field} 为空或超过 {max_len} 字节"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privacy::hash_codex_account_id;

    fn ts(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn snapshot() -> QuotaSnapshot {
        QuotaSnapshot {
            schema_version: QUOTA_SCHEMA_VERSION,
            event_id: EventId::from_content("pending"),
            client_id: "codex".into(),
            account_key: hash_codex_account_id("acct-synthetic"),
            node_id: "node-1".into(),
            source_id: "source-1".into(),
            limit_id: "codex".into(),
            plan_type: Some("plus".into()),
            window_minutes: 300,
            used_percent_bp: 1350,
            resets_at: Some(ts("2027-01-01T00:00:00Z")),
            observed_at: ts("2026-12-31T10:00:00Z"),
        }
    }

    #[test]
    fn finalize_is_stable_across_observation_time() {
        let a = snapshot().finalize().unwrap();
        let mut later = snapshot();
        later.observed_at = ts("2026-12-31T11:00:00Z");
        let b = later.finalize().unwrap();
        assert_eq!(a.event_id, b.event_id);
        assert!(a.event_id.as_str().starts_with("blake3:"));
    }

    #[test]
    fn finalize_changes_for_state_change() {
        let a = snapshot().finalize().unwrap();
        let mut changed_percent = snapshot();
        changed_percent.used_percent_bp = 1351;
        assert_ne!(a.event_id, changed_percent.finalize().unwrap().event_id);
        let mut changed_reset = snapshot();
        changed_reset.resets_at = Some(ts("2027-01-01T05:00:00Z"));
        assert_ne!(a.event_id, changed_reset.finalize().unwrap().event_id);
    }

    #[test]
    fn validates_numeric_boundaries() {
        let mut zero = snapshot();
        zero.used_percent_bp = 0;
        assert!(zero.finalize().is_ok());
        let mut full = snapshot();
        full.used_percent_bp = QUOTA_PERCENT_BP_MAX;
        assert!(full.finalize().is_ok());

        let mut too_high = snapshot();
        too_high.used_percent_bp = QUOTA_PERCENT_BP_MAX + 1;
        assert!(too_high.finalize().is_err());
        let mut too_low = snapshot();
        too_low.used_percent_bp = -1;
        assert!(too_low.finalize().is_err());
        let mut window = snapshot();
        window.window_minutes = 0;
        assert!(window.finalize().is_err());
        let mut long_window = snapshot();
        long_window.window_minutes = QUOTA_WINDOW_MINUTES_MAX + 1;
        assert!(long_window.finalize().is_err());
    }

    #[test]
    fn rejects_invalid_account_hash_and_serializes_only_hash() {
        let mut raw = snapshot();
        raw.account_key = serde_json::from_value(serde_json::json!("short")).unwrap();
        assert!(raw.finalize().is_err());

        let value = serde_json::to_value(snapshot().finalize().unwrap()).unwrap();
        assert_eq!(
            value["account_key"],
            serde_json::json!(hash_codex_account_id("acct-synthetic").as_str())
        );
        assert!(!value.to_string().contains("acct-synthetic"));
    }
}
