//! 订阅额度查询 API：账号级当前状态与单窗口历史。

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use metria_core::model::QUOTA_WINDOW_MINUTES_MAX;
use serde::Deserialize;
use serde_json::json;

use crate::api::{json_err, run_blocking_labeled, AppState};

/// 查询额度账号列表。只返回已识别且有有效窗口的账号。
pub(crate) async fn quota_accounts(State(st): State<AppState>) -> Response {
    run_blocking_labeled("quota_accounts", move || {
        let accounts = match st.db.list_quota_accounts() {
            Ok(accounts) => accounts,
            Err(e) => {
                return json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "db_error",
                    &e.to_string(),
                )
            }
        };
        Json(json!({
            "server_time": Utc::now().to_rfc3339(),
            "accounts": accounts,
        }))
        .into_response()
    })
    .await
}

#[derive(Debug, Deserialize)]
pub(crate) struct QuotaHistoryParams {
    pub limit_id: Option<String>,
    pub window_minutes: Option<i64>,
    pub days: Option<i64>,
}

/// 查询一个账号、一个限额桶、一个窗口的历史点与重置标记。
pub(crate) async fn quota_history(
    State(st): State<AppState>,
    AxumPath(account_id): AxumPath<String>,
    Query(params): Query<QuotaHistoryParams>,
) -> Response {
    if !valid_account_id(&account_id) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid_account_id",
            "账号标识必须是 64 位十六进制哈希",
        );
    }
    let limit_id = match params.limit_id.as_deref().map(str::trim) {
        Some(value) if !value.is_empty() && value.len() <= 64 => value.to_string(),
        _ => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid_limit_id",
                "limit_id 必须是非空字符串",
            )
        }
    };
    let window_minutes = match params.window_minutes {
        Some(value) if (1..=QUOTA_WINDOW_MINUTES_MAX).contains(&value) => value,
        _ => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid_window_minutes",
                "window_minutes 超出允许范围",
            )
        }
    };
    let days = params.days.unwrap_or(30);
    if !(1..=90).contains(&days) {
        return json_err(StatusCode::BAD_REQUEST, "invalid_days", "days 必须为 1–90");
    }

    run_blocking_labeled("quota_history", move || {
        let now = Utc::now();
        match st
            .db
            .quota_history(&account_id, &limit_id, window_minutes, days, now)
        {
            Ok(Some(mut body)) => {
                body["server_time"] = json!(now.to_rfc3339());
                Json(body).into_response()
            }
            Ok(None) => json_err(
                StatusCode::NOT_FOUND,
                "quota_not_found",
                "未找到该账号或额度窗口",
            ),
            Err(e) => json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "db_error",
                &e.to_string(),
            ),
        }
    })
    .await
}

fn valid_account_id(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}
