//! Hub HTTP API：认证、Collector 协议、查询、SSE。

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use metria_protocol::{
    BatchEvent, CollectorStatusResponse, HeartbeatRequest, HeartbeatResponse, RegisterRequest,
    RegisterResponse, UploadBatch, UploadResponse,
};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tower_http::trace::TraceLayer;

use crate::config::HubConfig;
use crate::db::{measure_read_connections, HubDb};
use metria_storage::rusqlite::params_from_iter;
use metria_storage::rusqlite::types::Value as SqlValue;

pub mod handlers_cursor;
pub mod handlers_misc;
pub mod handlers_query;
pub mod handlers_quota;
pub mod handlers_report;
pub mod oidc;
use handlers_misc::*;
use handlers_query::*;
use handlers_report::*;

/// 应用状态。
#[derive(Debug, Clone)]
pub struct AppState {
    pub db: HubDb,
    pub cfg: HubConfig,
    pub sse: SseHub,
    pub sessions: Arc<Mutex<HashMap<String, String>>>,
    pub collector_token: Option<String>,
    pub oidc: Arc<oidc::OidcRuntime>,
}

/// SSE 广播。
#[derive(Debug, Clone)]
pub struct SseHub {
    tx: broadcast::Sender<String>,
}

impl SseHub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(256);
        Self { tx }
    }

    pub fn publish(&self, event: &str, data: &str) {
        let _ = self.tx.send(format!("event: {event}\ndata: {data}\n\n"));
    }
}

impl Default for SseHub {
    fn default() -> Self {
        Self::new()
    }
}

/// 数据库错误快速返回。
#[macro_export]
macro_rules! q {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => {
                return json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "db_error",
                    &e.to_string(),
                )
            }
        }
    };
}

/// 构建应用路由。
pub fn app_router(state: AppState) -> Router {
    // 原始请求体上限：解压前最多 16MiB；解压后由 handler 检查 8MiB 上限
    Router::new()
        .route("/healthz", get(health))
        .route("/api/v1/auth/login", post(login))
        .route("/api/v1/auth/logout", post(logout))
        .route("/api/v1/auth/me", get(me))
        .route("/api/v1/auth/profile", get(profile).put(update_profile))
        .route("/api/v1/auth/change-password", post(change_password))
        .route("/api/v1/auth/oidc/status", get(oidc::oidc_status))
        .route("/api/v1/auth/oidc/login", get(oidc::oidc_login))
        .route("/api/v1/auth/oidc/callback", get(oidc::oidc_callback))
        .route("/api/v1/auth/oidc/exchange", post(oidc::oidc_exchange))
        .route("/api/v1/system/info", get(system_info))
        .route("/api/v1/collectors/register", post(register))
        .route("/api/v1/collectors/heartbeat", post(heartbeat))
        .route(
            "/api/v1/collectors/cursors",
            get(handlers_cursor::cursors_get).post(handlers_cursor::cursors_push),
        )
        .route("/api/v1/collectors/status", get(collector_status))
        .route("/api/v1/collectors/config", get(collector_config))
        .route(
            "/api/v1/collectors/{id}/tokens",
            get(list_collector_tokens_handler).post(rotate_collector_token_handler),
        )
        .route(
            "/api/v1/collectors/{id}/tokens/revoke",
            post(revoke_collector_token_handler),
        )
        .route("/api/v1/events/batch", post(ingest_batch))
        .route("/api/v1/stream", get(sse_stream))
        .route("/api/v1/overview", get(overview))
        .route("/api/v1/usage/timeseries", get(usage_timeseries))
        .route("/api/v1/usage/breakdown", get(usage_breakdown))
        .route("/api/v1/usage/filter-options", get(usage_filter_options))
        .route("/api/v1/usage/heatmap", get(usage_heatmap))
        .route("/api/v1/usage/daily", get(usage_daily))
        .route("/api/v1/usage/latency", get(usage_latency))
        .route("/api/v1/usage/performance", get(usage_performance))
        .route(
            "/api/v1/usage/performance/timeseries",
            get(usage_performance_timeseries),
        )
        .route(
            "/api/v1/usage/latency/timeseries",
            get(usage_latency_timeseries),
        )
        .route("/api/v1/nodes", get(list_nodes))
        .route(
            "/api/v1/nodes/{id}",
            get(node_detail).put(node_update).delete(node_delete),
        )
        .route("/api/v1/nodes/{id}/install", get(node_install))
        .route("/api/v1/agent/download", get(agent_download))
        .route(
            "/api/v1/nodes/{id}/agent/download",
            get(agent_download_for_node),
        )
        .route("/api/v1/nodes", post(node_create))
        .route("/api/v1/nodes/{id}/clients", get(node_clients))
        .route("/api/v1/nodes/{id}/sessions", get(node_sessions))
        .route("/api/v1/nodes/{id}/calls", get(node_calls))
        .route("/api/v1/clients", get(list_clients))
        .route("/api/v1/clients/{id}", get(client_detail))
        .route("/api/v1/clients/{id}/models", get(client_models))
        .route("/api/v1/models", get(list_models))
        .route("/api/v1/models/{id}", get(model_detail))
        .route("/api/v1/calls", get(list_calls))
        .route("/api/v1/calls/{id}", get(call_detail))
        .route("/api/v1/sessions", get(list_sessions))
        .route("/api/v1/sessions/{id}", get(session_detail))
        .route("/api/v1/sessions/{id}/calls", get(session_calls))
        .route("/api/v1/sessions/{id}/tools", get(session_tools))
        .route("/api/v1/sessions/{id}/subagents", get(session_subagents))
        .route("/api/v1/sessions/{id}/timeline", get(session_timeline))
        .route("/api/v1/sessions/{id}/stats", get(session_stats))
        .route("/api/v1/data-quality", get(data_quality))
        .route(
            "/api/v1/quota/accounts",
            get(handlers_quota::quota_accounts),
        )
        .route(
            "/api/v1/quota/accounts/{id}/history",
            get(handlers_quota::quota_history),
        )
        .route("/api/v1/shares", post(share_create).get(share_list))
        .route("/api/v1/shares/audits", get(share_audits))
        .route("/api/v1/shares/{slug}", axum::routing::delete(share_delete))
        .route("/api/v1/share/{slug}", get(share_view))
        .route("/api/v1/export", get(export_data))
        .route("/api/v1/pricing/catalogs", get(pricing_catalogs))
        .route(
            "/api/v1/pricing/catalogs/{id}",
            axum::routing::put(pricing_catalog_update),
        )
        .route(
            "/api/v1/pricing/catalogs/{id}/refresh",
            post(pricing_catalog_refresh),
        )
        .route("/api/v1/pricing/snapshots", get(pricing_snapshots))
        .route("/api/v1/pricing/reprice", post(pricing_reprice))
        .route(
            "/api/v1/pricing/rules",
            get(pricing_rules).post(pricing_rules_create),
        )
        .route("/api/v1/pricing/options", get(pricing_options))
        .route(
            "/api/v1/pricing/rules/{id}",
            axum::routing::put(pricing_rule_update).delete(pricing_rule_delete),
        )
        .route("/api/v1/pricing/test", post(pricing_test))
        .route(
            "/api/v1/settings/report",
            get(report_settings_get).put(report_settings_put),
        )
        .route(
            "/api/v1/settings/archive",
            get(archive_settings_get).put(archive_settings_put),
        )
        .route("/api/v1/settings/report/test", post(report_settings_test))
        .route("/api/v1/settings/report/history", get(report_history))
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(state, auth_mw))
        .layer(TraceLayer::new_for_http())
        .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024))
}

/// 认证中间件：查询端点要求 admin 会话；collector 端点要求 collector token。
async fn auth_mw(
    State(st): State<AppState>,
    mut req: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    // 忽略 next 的显式绑定：Next 通过闭包调用保持生命周期正确
    let _ = &next;
    let path = req.uri().path().to_string();
    let public_agent_download = path == "/api/v1/agent/download"
        || (path.starts_with("/api/v1/nodes/") && path.ends_with("/agent/download"));
    if path == "/healthz"
        || path == "/api/v1/auth/login"
        || path.starts_with("/api/v1/auth/oidc/")
        || path.starts_with("/api/v1/share/")
        || public_agent_download
    {
        return next.run(req).await;
    }
    let headers = req.headers().clone();
    // token 管理端点需要 Admin 会话（rotete/revoke 是运维操作，非 collector 请求）
    if path.contains("/collectors/") && path.contains("/tokens") {
        if auth_user(&st, &headers).is_none() {
            return json_err(StatusCode::UNAUTHORIZED, "unauthorized", "需要 Admin 会话");
        }
        return next.run(req).await;
    }
    if path.starts_with("/api/v1/collectors/") || path == "/api/v1/events/batch" {
        match authorize_collector(&st, bearer(&headers)).await {
            Ok(Some(identity))
                if path == "/api/v1/events/batch" || path == "/api/v1/collectors/cursors" =>
            {
                // 上传与游标同步均按已校验的 Collector 身份核对节点归属。
                req.extensions_mut().insert(identity);
            }
            Ok(_) => {}
            Err(response) => return *response,
        }
        return next.run(req).await;
    }
    if path.starts_with("/api/v1/")
        && auth_user(&st, &headers).is_none()
        && !token_query_ok(&st, req.uri().query())
    {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized", "未登录");
    }
    next.run(req).await
}

/// 校验 query 中携带的会话 token（用于 SSE EventSource）。
fn token_query_ok(st: &AppState, query: Option<&str>) -> bool {
    let Some(query) = query else {
        return false;
    };
    let sp: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    sp.iter()
        .find(|(k, _)| k == "token")
        .map(|(_, v)| st.sessions.lock().unwrap().contains_key(v.as_str()))
        .unwrap_or(false)
}

// ============ 工具 ============

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok", "version": crate::VERSION }))
}

pub(crate) fn json_err(status: StatusCode, error: &str, message: &str) -> Response {
    (
        status,
        Json(serde_json::json!({ "error": error, "message": message })),
    )
        .into_response()
}

/// 把同步数据库/网络工作移出 async 执行器；任务 panic 转成明确 500，不拖垮进程。
pub(crate) async fn run_blocking<F>(f: F) -> Response
where
    F: FnOnce() -> Response + Send + 'static,
{
    run_blocking_labeled("blocking", f).await
}

/// 带任务标签的 blocking 封装；超过 500ms 用 warn 记录，默认 info 级别可见。
///
/// 只记录标签与耗时，不记录 SQL 参数、Token 或其他敏感数据。
pub(crate) async fn run_blocking_labeled<F>(label: &'static str, f: F) -> Response
where
    F: FnOnce() -> Response + Send + 'static,
{
    run_blocking_with_stages(label, move |_| f()).await
}

#[derive(Default)]
pub(crate) struct HandlerStages(Vec<(&'static str, u64)>);

impl HandlerStages {
    pub(crate) fn record(&mut self, name: &'static str, since: Instant) -> Instant {
        let ended = Instant::now();
        self.0.push((name, (ended - since).as_millis() as u64));
        ended
    }
}

/// 读连接等待包含在各阶段内。总耗时止于同步工作完成，客户端断开后仍可记录。
pub(crate) async fn run_blocking_with_stages<F>(label: &'static str, f: F) -> Response
where
    F: FnOnce(&mut HandlerStages) -> Response + Send + 'static,
{
    let started = Instant::now();
    let result = tokio::task::spawn_blocking(move || {
        let entered = Instant::now();
        let mut stages = HandlerStages::default();
        let (response, read) = measure_read_connections(|| f(&mut stages));
        let run = entered.elapsed();
        let queue = entered - started;
        let elapsed = queue + run;
        if elapsed >= Duration::from_millis(500) {
            tracing::warn!(
                label,
                elapsed_ms = elapsed.as_millis() as u64,
                blocking_queue_ms = queue.as_millis() as u64,
                blocking_run_ms = run.as_millis() as u64,
                read_connection_wait_ms = read.wait.as_millis() as u64,
                read_connection_acquisitions = read.acquisitions,
                read_connection_writer_fallbacks = read.writer_fallbacks,
                stages_ms = ?stages.0,
                "slow blocking handler"
            );
        }
        response
    })
    .await;
    match result {
        Ok(response) => response,
        Err(e) => {
            tracing::warn!(label, elapsed_ms = started.elapsed().as_millis() as u64, error = %e, "blocking handler failed");
            json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "blocking_task_failed",
                &e.to_string(),
            )
        }
    }
}

fn bearer(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

/// 仅管理员可用的鉴权：归档会开启不可逆删除，不能与普通登录等权。
///
/// 未登录返回 `None`（401 语义），已登录但角色不是 admin 也返回 `None`，
/// 由调用方按是否已登录区分 401/403。
fn admin_user(st: &AppState, headers: &axum::http::HeaderMap) -> Option<String> {
    let user = auth_user(st, headers)?;
    let c = st.db.conn();
    let role: Option<String> = c
        .query_row("SELECT role FROM users WHERE username = ?1", [&user], |r| {
            r.get(0)
        })
        .ok();
    (role.as_deref() == Some("admin")).then_some(user)
}

fn auth_user(st: &AppState, headers: &axum::http::HeaderMap) -> Option<String> {
    let tok = bearer(headers)?;
    if let Some(u) = verify_session(tok) {
        return Some(u);
    }
    st.sessions.lock().unwrap().get(tok).cloned()
}

/// Collector token 关联的身份（collector + node）。
#[derive(Debug, Clone)]
pub(crate) struct CollectorIdentity {
    pub collector_id: String,
    pub node_id: String,
}

/// 已配置的 bootstrap token 直接校验，注册 token 通过阻塞池读取绑定身份。
async fn authorize_collector(
    st: &AppState,
    token: Option<&str>,
) -> Result<Option<CollectorIdentity>, Box<Response>> {
    let unauthorized = || {
        Box::new(json_err(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "collector token 无效",
        ))
    };
    let Some(token) = token.filter(|token| !token.is_empty()) else {
        return Err(unauthorized());
    };
    if st.collector_token.as_deref() == Some(token) {
        return Ok(None);
    }
    let db = st.db.clone();
    let token = token.to_owned();
    match tokio::task::spawn_blocking(move || db.verify_collector_token(&token)).await {
        Ok(Some((collector_id, node_id))) => Ok(Some(CollectorIdentity {
            collector_id,
            node_id,
        })),
        Ok(None) => Err(unauthorized()),
        Err(error) => {
            tracing::warn!(cancelled = error.is_cancelled(), "Collector 鉴权任务异常");
            Err(Box::new(json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "blocking_task_failed",
                "Collector 鉴权任务失败",
            )))
        }
    }
}

fn publish_ingest(st: &AppState, kind: &str) {
    let event = match kind {
        "usage" => "usage.created",
        "call" => "call.updated",
        "session" => "session.updated",
        "quota" => "quota.updated",
        _ => "rollup.updated",
    };
    st.sse.publish(event, "{}");
}

fn body_encoding(body: &[u8]) -> &'static str {
    if body.len() >= 4 && body[..4] == [0x28, 0xB5, 0x2F, 0xFD] {
        "zstd"
    } else {
        "raw"
    }
}

fn zstd_decode(data: &[u8]) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut dec = zstd::stream::read::Decoder::new(data).map_err(|e| e.to_string())?;
    let cap = metria_protocol::limits::MAX_UNCOMPRESSED_BODY;
    // 限制解码输出大小，防止 zip bomb 爆内存（S2.10）
    let mut out = Vec::with_capacity(cap.min(1 << 20));
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = dec
            .read(&mut buf)
            .map_err(|e| format!("zstd 解码失败: {e}"))?;
        if n == 0 {
            break;
        }
        if out.len() + n > cap {
            return Err("解压后超过大小上限".into());
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

fn blake3_hex(s: &str) -> String {
    metria_core::model::ContentHash::hash_str(s)
        .as_str()
        .to_string()
}

pub(crate) fn hash_password(p: &str) -> String {
    use argon2::password_hash::{rand_core::OsRng, PasswordHasher, SaltString};
    let salt = SaltString::generate(&mut OsRng);
    argon2::Argon2::default()
        .hash_password(p.as_bytes(), &salt)
        .map(|h| h.to_string())
        .unwrap_or_else(|_| format!("prehash:{}", blake3_hex(p)))
}

fn verify_password(plain: &str, hash: &str) -> bool {
    // 兼容旧版占位哈希（M1 之前版本）
    if let Some(old) = hash.strip_prefix("prehash:") {
        return blake3_hex(plain) == old;
    }
    use argon2::password_hash::{PasswordHash, PasswordVerifier};
    match PasswordHash::new(hash) {
        Ok(parsed) => argon2::Argon2::default()
            .verify_password(plain.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

/// 查询参数。
#[derive(Debug, Default, Deserialize)]
pub struct RangeParams {
    pub from: Option<String>,
    pub to: Option<String>,
    pub timezone: Option<String>,
    pub granularity: Option<String>,
    pub node_id: Option<String>,
    pub client_id: Option<String>,
    pub model: Option<String>,
    /// 以逗号分隔的 Agent/模型排除列表，用于分析图表图例隐藏维度后的联动统计。
    pub exclude_client_ids: Option<String>,
    pub exclude_models: Option<String>,
    pub provider: Option<String>,
    pub project_id: Option<String>,
    pub limit: Option<i64>,
    pub cursor: Option<String>,
    /// 调用归属时间口径：call_start（默认，用 started_at）或 call_end（用 completed_at）。
    pub allocation_mode: Option<String>,
    /// 汇总维度：node/client/model/provider/project（breakdown 用）。
    pub dim: Option<String>,
    /// 会话列表是否包含子 Agent 会话（默认 false，只返回主会话）。
    pub include_subagents: Option<bool>,
    /// SSE 通过 EventSource 连接，无法携带 Authorization 头，允许用 query 传会话 token。
    pub token: Option<String>,
}

pub(crate) fn parse_range(p: &RangeParams) -> (DateTime<Utc>, DateTime<Utc>) {
    let from = p
        .from
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_else(|| Utc::now() - chrono::Duration::days(7));
    let to =
        p.to.as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.with_timezone(&Utc))
            .unwrap_or_else(Utc::now);
    (from, to)
}

/// 构建范围过滤 SQL 与参数（?1=?from, ?2=?to 之后追加过滤器参数）。
pub(crate) fn range_filter(p: &RangeParams) -> (String, Vec<SqlValue>) {
    let mut parts = Vec::new();
    let mut args: Vec<SqlValue> = Vec::new();
    if let Some(v) = &p.node_id {
        args.push(v.clone().into());
        parts.push(format!("node_id = ?{}", args.len() + 2));
    }
    if let Some(v) = &p.client_id {
        args.push(v.clone().into());
        parts.push(format!("client_id = ?{}", args.len() + 2));
    }
    if let Some(v) = &p.model {
        args.push(v.clone().into());
        parts.push(format!("model = ?{}", args.len() + 2));
    }
    add_exclusions(
        &mut parts,
        &mut args,
        "client_id",
        p.exclude_client_ids.as_deref(),
    );
    add_exclusions(&mut parts, &mut args, "model", p.exclude_models.as_deref());
    if let Some(v) = &p.provider {
        args.push(v.clone().into());
        parts.push(format!("provider = ?{}", args.len() + 2));
    }
    if let Some(v) = &p.project_id {
        args.push(v.clone().into());
        parts.push(format!("project_id = ?{}", args.len() + 2));
    }
    let cond = if parts.is_empty() {
        String::new()
    } else {
        format!(" AND {}", parts.join(" AND "))
    };
    (cond, args)
}

pub(crate) fn add_exclusions(
    parts: &mut Vec<String>,
    args: &mut Vec<SqlValue>,
    column: &str,
    values: Option<&str>,
) {
    let values: Vec<&str> = values
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect();
    if values.is_empty() {
        return;
    }
    let placeholders = values
        .iter()
        .map(|value| {
            args.push((*value).to_string().into());
            format!("?{}", args.len() + 2)
        })
        .collect::<Vec<_>>()
        .join(", ");
    parts.push(format!("{column} NOT IN ({placeholders})"));
}

pub(crate) fn range_args(
    from: &DateTime<Utc>,
    to: &DateTime<Utc>,
    extra: Vec<SqlValue>,
) -> Vec<SqlValue> {
    let mut v = vec![
        SqlValue::Text(from.to_rfc3339()),
        SqlValue::Text(to.to_rfc3339()),
    ];
    v.extend(extra);
    v
}

/// 解析 allocation_mode：call_start（默认）/ call_end。
pub(crate) fn time_column(mode: Option<&str>) -> &'static str {
    match mode {
        Some("call_end") => "completed_at",
        _ => "started_at",
    }
}

/// 编码分页游标：base64("<ts>|<id>")。
pub(crate) fn encode_cursor(ts: &str, id: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(format!("{ts}|{id}"))
}

/// 解码分页游标，失败返回 None。
pub(crate) fn decode_cursor(c: &str) -> Option<(String, String)> {
    use base64::Engine;
    let raw = base64::engine::general_purpose::STANDARD.decode(c).ok()?;
    let s = String::from_utf8(raw).ok()?;
    let (ts, id) = s.split_once('|')?;
    Some((ts.to_string(), id.to_string()))
}

// ============ 认证 ============

#[derive(Debug, Deserialize)]
struct LoginRequest {
    username: String,
    password: String,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct ChangePasswordRequest {
    old_password: String,
    new_password: String,
}

#[derive(Debug, Deserialize)]
struct ProfileUpdateRequest {
    display_name: Option<String>,
    avatar_text: Option<String>,
    avatar_color: Option<String>,
}

fn session_secret() -> Vec<u8> {
    use sha2::Digest;
    let secret = std::env::var("METRIA_SESSION_SECRET")
        .unwrap_or_else(|_| "metria-dev-session-secret-change-me".into());
    sha2::Sha256::digest(secret.as_bytes()).to_vec()
}

/// 签发签名会话 token：`sess.<username>.<sig>`（sig = HMAC-SHA256(secret, username)）。
pub(crate) fn sign_session(username: &str) -> String {
    use base64::Engine;
    use hmac::{Hmac, Mac};
    type H = Hmac<sha2::Sha256>;
    let mut mac = H::new_from_slice(&session_secret()).expect("hmac key");
    mac.update(username.as_bytes());
    let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    format!(
        "sess.{}.{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(username),
        sig
    )
}

/// 校验签名会话 token，返回用户名（验签失败返回 None）。
fn verify_session(token: &str) -> Option<String> {
    use base64::Engine;
    use hmac::{Hmac, Mac};
    type H = Hmac<sha2::Sha256>;
    let mut parts = token.split('.');
    let prefix = parts.next()?;
    if prefix != "sess" {
        return None;
    }
    let user_b64 = parts.next()?;
    let sig_b64 = parts.next()?;
    let username = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(user_b64)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())?;
    let mut mac = H::new_from_slice(&session_secret()).ok()?;
    mac.update(username.as_bytes());
    let expected =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    if expected == sig_b64 {
        Some(username)
    } else {
        None
    }
}

fn admin_hash() -> (String, String) {
    let user = std::env::var("METRIA_ADMIN_USER").unwrap_or_else(|_| "admin".into());
    let pass = std::env::var("METRIA_ADMIN_PASSWORD").unwrap_or_else(|_| "change-me-please".into());
    (user, hash_password(&pass))
}

async fn login(State(st): State<AppState>, Json(req): Json<LoginRequest>) -> Response {
    if !oidc::password_login_enabled(&st.cfg) {
        return json_err(
            StatusCode::FORBIDDEN,
            "password_login_disabled",
            "密码登录已禁用，请使用 OIDC 登录",
        );
    }
    let stored = match st.db.user_credentials(&req.username) {
        Ok(credentials) => credentials,
        Err(e) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "db_error",
                &e.to_string(),
            )
        }
    };
    let valid = if let Some((hash, must_change)) = stored {
        if verify_password(&req.password, &hash) {
            true
        } else if must_change {
            let (user, env_hash) = admin_hash();
            let valid = req.username == user && verify_password(&req.password, &env_hash);
            if valid {
                if let Err(e) = st.db.update_user_password(&req.username, &env_hash) {
                    return json_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "db_error",
                        &e.to_string(),
                    );
                }
            }
            valid
        } else {
            // 兼容早期版本：旧库可能已将内置初始密码标记为已完成修改，
            // 但部署环境密码随后发生变化。仅当数据库仍保存内置默认密码时，
            // 允许用当前环境密码完成一次凭据同步；自定义密码不会走此分支。
            let (user, env_hash) = admin_hash();
            let legacy_valid = req.username == user
                && req.password != "metria-admin"
                && verify_password("metria-admin", &hash);
            if legacy_valid {
                if let Err(e) = st.db.update_user_password(&req.username, &env_hash) {
                    return json_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "db_error",
                        &e.to_string(),
                    );
                }
            }
            legacy_valid
        }
    } else {
        let (user, hash) = admin_hash();
        let valid = req.username == user && verify_password(&req.password, &hash);
        if valid {
            if let Err(e) = st.db.update_user_password(&req.username, &hash) {
                return json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "db_error",
                    &e.to_string(),
                );
            }
        }
        valid
    };
    if !valid {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
            "用户名或密码错误",
        );
    }
    let token = sign_session(&req.username);
    st.sessions
        .lock()
        .unwrap()
        .insert(token.clone(), req.username.clone());
    Json(serde_json::json!({ "token": token, "username": req.username })).into_response()
}

async fn logout(State(st): State<AppState>, headers: axum::http::HeaderMap) -> Response {
    if let Some(tok) = bearer(&headers) {
        st.sessions.lock().unwrap().remove(tok);
    }
    Json(serde_json::json!({ "ok": true })).into_response()
}

async fn me(State(st): State<AppState>, headers: axum::http::HeaderMap) -> Response {
    let Some(username) = auth_user(&st, &headers) else {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized", "未登录");
    };
    // 本地密码是否存在：OIDC 用户为非 PHC 占位串，不可用于密码校验
    let has_local_password = match st.db.user_password_hash(&username) {
        Ok(Some(hash)) => hash.starts_with("$argon2"),
        Ok(None) => {
            let (user, _) = admin_hash();
            username == user
        }
        Err(e) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "db_error",
                &e.to_string(),
            )
        }
    };
    let oidc_email = st
        .cfg
        .oidc
        .as_ref()
        .filter(|_| username.contains('@'))
        .map(|_| username.clone());
    match st.db.user_profile(&username) {
        Ok(Some(p)) => Json(serde_json::json!({
            "username": p.username,
            "email": oidc_email,
            "display_name": p.display_name,
            "avatar_text": p.avatar_text,
            "avatar_color": p.avatar_color,
            "avatar_url": p.avatar_url,
            "role": p.role,
            "local_password": has_local_password,
            "ok": true
        }))
        .into_response(),
        Ok(None) => Json(serde_json::json!({
            "username": username,
            "email": oidc_email,
            "display_name": null,
            "avatar_text": null,
            "avatar_color": "indigo",
            "avatar_url": null,
            "role": "admin",
            "local_password": has_local_password,
            "ok": true
        }))
        .into_response(),
        Err(e) => json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "db_error",
            &e.to_string(),
        ),
    }
}

async fn profile(State(st): State<AppState>, headers: axum::http::HeaderMap) -> Response {
    me(State(st), headers).await
}

async fn update_profile(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<ProfileUpdateRequest>,
) -> Response {
    let Some(username) = auth_user(&st, &headers) else {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized", "未登录");
    };
    let display_name = req.display_name.map(|v| v.trim().to_string());
    if display_name
        .as_ref()
        .is_some_and(|v| v.chars().count() > 64)
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid_profile",
            "显示名称不能超过 64 个字符",
        );
    }
    let avatar_text = req.avatar_text.map(|v| v.trim().to_string());
    if avatar_text.as_ref().is_some_and(|v| v.chars().count() > 2) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid_profile",
            "头像文字最多 2 个字符",
        );
    }
    let allowed_colors = ["indigo", "emerald", "amber", "rose", "sky", "violet"];
    let avatar_color = req.avatar_color.unwrap_or_else(|| "indigo".into());
    if !allowed_colors.contains(&avatar_color.as_str()) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid_profile",
            "头像颜色不受支持",
        );
    }
    let display_name = display_name.filter(|v| !v.is_empty());
    let avatar_text = avatar_text.filter(|v| !v.is_empty());
    match st.db.update_user_profile(
        &username,
        display_name.as_deref(),
        avatar_text.as_deref(),
        &avatar_color,
    ) {
        Ok(true) => me(State(st), headers).await,
        Ok(false) => json_err(StatusCode::NOT_FOUND, "user_not_found", "用户不存在"),
        Err(e) => json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "db_error",
            &e.to_string(),
        ),
    }
}

async fn change_password(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<ChangePasswordRequest>,
) -> Response {
    let Some(username) = auth_user(&st, &headers) else {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized", "未登录");
    };
    if req.new_password.chars().count() < 8 {
        return json_err(
            StatusCode::BAD_REQUEST,
            "weak_password",
            "新密码至少需要 8 个字符",
        );
    }
    let stored = match st.db.user_password_hash(&username) {
        Ok(hash) => hash,
        Err(e) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "db_error",
                &e.to_string(),
            )
        }
    };
    let old_valid = if let Some(hash) = stored {
        verify_password(&req.old_password, &hash)
    } else {
        let (user, hash) = admin_hash();
        username == user && verify_password(&req.old_password, &hash)
    };
    if !old_valid {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid_old_password",
            "旧密码不正确",
        );
    }
    let hash = hash_password(&req.new_password);
    if let Err(e) = st.db.update_user_password(&username, &hash) {
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "db_error",
            &e.to_string(),
        );
    }
    st.sessions
        .lock()
        .unwrap()
        .retain(|_, session_user| session_user != &username);
    Json(serde_json::json!({ "ok": true })).into_response()
}

async fn system_info(State(st): State<AppState>, headers: axum::http::HeaderMap) -> Response {
    if auth_user(&st, &headers).is_none() {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized", "未登录");
    }
    let (content_mode, content_mode_label) = match st.cfg.content_mode {
        metria_core::ContentMode::None => ("none", "不保存正文"),
        metria_core::ContentMode::Metadata => ("metadata", "仅保存元数据"),
        metria_core::ContentMode::Full => ("full", "保存完整正文"),
    };
    let auth_mode = match &st.cfg.oidc {
        Some(o) if o.disable_password_login => "oidc",
        Some(_) => "oidc+password",
        None => "password",
    };
    // 运维表保留（上传批次/计价匹配清理），与明细归档是两套策略，分开回传。
    let table_policy = st.db.retention_policy().unwrap_or_default();
    let setting_i64 = |key: &str| -> Option<i64> {
        st.db
            .setting_get(key)
            .ok()
            .flatten()
            .and_then(|v| v.trim().parse::<i64>().ok())
    };
    let last_cleanup_at = st
        .db
        .setting_get(crate::db::KEY_LAST_CLEANUP_AT)
        .ok()
        .flatten();
    // 归档策略：默认关闭时仍如实显示「全量保留」，启用后展示真实保留天数与水位。
    let archive_policy = crate::archive::policy(&st.db);
    let archive_status = crate::archive::status(&st.db);
    let archive_label = archive_status
        .get("label")
        .and_then(|v| v.as_str())
        .unwrap_or("全量保留（未启用自动清理）")
        .to_string();
    Json(serde_json::json!({
        "content_mode": content_mode,
        "content_mode_label": content_mode_label,
        "timezone": crate::report::effective_timezone_name(&st.db, &st.cfg),
        "auth_mode": auth_mode,
        "retention": {
            "automatic_cleanup": archive_policy.enabled,
            "retention_days": archive_policy.enabled.then_some(archive_policy.retention_days),
            "label": archive_label
        },
        "table_retention": {
            "upload_batch_retention_hours": table_policy.upload_batch_retention_hours,
            "pricing_match_history_days": table_policy.pricing_match_history_days,
            "pricing_keep_latest_per_usage": true,
            "last_cleanup_at": last_cleanup_at,
            "last_cleanup_deleted": setting_i64(crate::db::KEY_LAST_CLEANUP_DELETED),
            "total_cleanup_deleted": setting_i64(crate::db::KEY_TOTAL_CLEANUP_DELETED),
            "label": format!(
                "上传批次保留 {} 小时；计价匹配每个用量行保留最新一条",
                table_policy.upload_batch_retention_hours
            )
        },
        // 明细归档：开关、保留天数、水位、最早可查明细与上次执行统计
        "archive": archive_status
    }))
    .into_response()
}

// ============ Collector 协议 ============

async fn register(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<RegisterRequest>,
) -> Response {
    let tok = bearer(&headers).unwrap_or("");
    if let Err(response) = authorize_collector(&st, Some(tok)).await {
        return *response;
    }
    // 协议版本协商：不兼容直接拒绝，避免静默 schema 错配
    if req.protocol_version != metria_protocol::limits::PROTOCOL_VERSION {
        return json_err(
            StatusCode::BAD_REQUEST,
            "protocol_version_unsupported",
            &format!(
                "不支持的协议版本 {}（Hub 支持 {}）",
                req.protocol_version,
                metria_protocol::limits::PROTOCOL_VERSION
            ),
        );
    }
    let now = Utc::now();
    match st.db.register_node_collector(
        &req.node_id,
        &req.node_name,
        req.node_platform.as_deref(),
        req.node_architecture.as_deref(),
        &req.agent_version,
        req.protocol_version,
        now,
    ) {
        Ok((collector_id, _)) => {
            // 持久化 token 哈希供后续鉴权
            let _ = st.db.upsert_collector_token(&collector_id, tok);
            Json(RegisterResponse {
                node_id: req.node_id.clone(),
                collector_id,
                ok: true,
                message: None,
            })
            .into_response()
        }
        Err(e) => json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "register_failed",
            &e.to_string(),
        ),
    }
}

async fn heartbeat(State(st): State<AppState>, Json(req): Json<HeartbeatRequest>) -> Response {
    // 时钟偏移检测：agent_clock 与 Hub 本地时钟之差（秒）
    let skew = (Utc::now() - req.agent_clock).num_seconds();
    match st.db.heartbeat(
        &req.node_id,
        &req.collector_id,
        req.spool_pending_events,
        req.spool_size_bytes,
        Utc::now(),
        skew,
    ) {
        Ok(()) => Json(HeartbeatResponse {
            ok: true,
            config: None,
        })
        .into_response(),
        Err(e) => json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "heartbeat_failed",
            &e.to_string(),
        ),
    }
}

async fn collector_status(State(_st): State<AppState>) -> Response {
    Json(CollectorStatusResponse {
        ok: true,
        node_id: String::new(),
        collector_id: String::new(),
        hub_time: Utc::now(),
    })
    .into_response()
}

/// 列出 collector 的 token（需 Admin 会话）。
async fn list_collector_tokens_handler(
    State(st): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    Json(serde_json::json!({ "tokens": st.db.list_collector_tokens(&id) })).into_response()
}

/// 轮换 collector token：吊销旧 token，签发新 token 返回明文。
async fn rotate_collector_token_handler(
    State(st): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let new_token = format!("mct-{}", metria_core::model::Id::new());
    match st.db.rotate_collector_token(&id, &new_token) {
        Ok(()) => Json(serde_json::json!({
            "ok": true, "collector_id": id, "token": new_token
        }))
        .into_response(),
        Err(e) => json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "rotate_failed",
            &e.to_string(),
        ),
    }
}

/// 吊销 collector 全部 active token。
async fn revoke_collector_token_handler(
    State(st): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    match st.db.revoke_collector_token(&id) {
        Ok(n) => Json(serde_json::json!({ "ok": true, "revoked": n })).into_response(),
        Err(e) => json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "revoke_failed",
            &e.to_string(),
        ),
    }
}

async fn collector_config(State(_st): State<AppState>) -> Response {
    Json(metria_protocol::CollectorConfig {
        content_mode: Some("metadata".into()),
        scan_interval_seconds: None,
        pricing_rules_etag: None,
    })
    .into_response()
}

/// Push 和 Pull 共用。只有事务提交后才能确认成功或发送 SSE。
pub(crate) fn process_batch(st: &AppState, batch: &UploadBatch, bytes: i64) -> UploadResponse {
    persist_batch(st, batch, bytes).unwrap_or_else(|error| {
        tracing::warn!(%error, "采集批次事务未提交，等待重试");
        UploadResponse {
            batch_id: batch.batch_id.clone(),
            ok: false,
            accepted: Vec::new(),
            duplicate: Vec::new(),
            failed: batch
                .events
                .iter()
                .map(|ev| metria_protocol::FailedEvent {
                    event_id: ev.event_id.clone(),
                    reason: "批次事务未提交，请重试".into(),
                    retryable: true,
                })
                .collect(),
            message: None,
        }
    })
}

fn persist_batch(
    st: &AppState,
    batch: &UploadBatch,
    bytes: i64,
) -> Result<UploadResponse, metria_storage::StorageError> {
    let mut accepted = Vec::new();
    let mut duplicate = Vec::new();
    let mut failed = Vec::new();
    // 批次内按既有幂等键去重；同一批重复事件只进入写事务一次。
    let mut seen_events: HashSet<String> = HashSet::new();
    // 本批次涉及的会话键；批次结束后每个会话只刷新一次聚合。
    let mut sessions_to_refresh: HashSet<String> = HashSet::new();
    // 本批次新事件的 rollup 输入；批次结束后合并为一次批量写入。
    let mut rollup_batch: Vec<(String, serde_json::Value)> = Vec::new();
    // 晚到补采可能落在已构建预聚合的旧小时；批次结束后失效这些小时。
    let perf_invalidate_cutoff =
        crate::perfrollup::floor_hour(Utc::now()) - chrono::Duration::hours(3);
    let mut perf_hours_to_invalidate: HashSet<DateTime<Utc>> = HashSet::new();
    // usage 的 model_call_id 对应的调用可能跨小时；批次结束后单次查询补齐。
    let mut usage_call_ids: HashSet<String> = HashSet::new();
    let mut session_map = st.db.session_key_map(&serde_json::json!({
        "sessions": batch.events.iter().filter(|e| e.kind == "session").map(|e| &e.payload).collect::<Vec<_>>()
    }));
    let mut notifications = Vec::new();
    // 事件里的 source_id 是 pseudo_id(path_hash)，与 sources.id（原始 path_hash）不同；
    // 用同批次的 source 事件建立映射，供回写 sources.last_event_at（数据新鲜度）。
    let source_map: HashMap<String, String> = batch
        .events
        .iter()
        .filter(|e| e.kind == "source")
        .filter_map(|e| {
            let raw = e.payload.get("id").and_then(|x| x.as_str())?;
            let pseudo = metria_core::privacy::hash_path(raw).as_str().to_string();
            Some((pseudo, raw.to_string()))
        })
        .collect();
    let mut source_event_times: HashMap<String, DateTime<Utc>> = HashMap::new();

    // 先取得写资格，busy_timeout 到期后返回可重试回执。明细、费用、会话
    // 和 rollup 共用原子边界，避免明细已提交而重传被去重、无法修复聚合。
    let mut writer = st.db.conn();
    let mut tx = writer
        .transaction_with_behavior(metria_storage::rusqlite::TransactionBehavior::Immediate)?;
    let models = batch
        .events
        .iter()
        .filter(|ev| ev.kind == "usage" && crate::catalog::needs_pricing(&ev.payload))
        .map(|ev| crate::catalog::usage_model(&ev.payload).unwrap_or_default());
    let mut pricing_engine = metria_pricing::PricingEngine::new();
    for rule in HubDb::rules_for_models(&tx, models)? {
        pricing_engine.add_rule(rule);
    }
    for ev in &batch.events {
        if matches!(ev.kind.as_str(), "traffic" | "traffic_sample") {
            // 旧 Agent 的积压流量事件按兼容性重复处理，不写入事件去重表、
            // 旧估算表或新 rollup；返回 duplicate 让重试方停止反复上传。
            duplicate.push(ev.event_id.clone());
            continue;
        }
        if let Some(identity) = event_identity_key(ev) {
            if !seen_events.insert(identity) {
                duplicate.push(ev.event_id.clone());
                continue;
            }
        }
        let mut payload = ev.payload.clone();
        if ev.kind == "usage" {
            if let Err(error) = crate::catalog::price_usage_payload(&pricing_engine, &mut payload) {
                tracing::warn!(%error, event_id = %ev.event_id, "usage 即时计价失败，保留未定价状态");
            }
        }
        let mut resolve = |id: &str| {
            if let Some(key) = session_map.get(id) {
                return Some(key.clone());
            }
            let key = HubDb::resolve_session_key_by_id_with(&tx, id)?;
            session_map.insert(id.to_string(), key.clone());
            Some(key)
        };
        // 子 Agent 会话：把父会话原始 id 尽量解析为主会话规范键（批次映射 → 库内查找）
        if ev.kind == "session" {
            if let Some(parent) = payload
                .get("parent_session_id")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
            {
                let resolved = resolve(&parent).unwrap_or(parent);
                payload["parent_session_id"] = serde_json::json!(resolved);
            }
        }
        let v = &payload;
        let node = v
            .get("node_id")
            .and_then(|x| x.as_str())
            .unwrap_or(&batch.node_id);
        let src_sid = v
            .get("source_session_id")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        let sid_ulid = v.get("session_id").and_then(|x| x.as_str());
        let resolved: Option<String> = if !src_sid.is_empty() {
            Some(HubDb::session_key(node, src_sid))
        } else if let Some(ulid) = sid_ulid {
            resolve(ulid)
        } else {
            None
        };

        // tool/subagent 的 session_id 必须与 Hub 会话键一致，才能被会话详情接口检索到。
        if matches!(ev.kind.as_str(), "tool" | "subagent") {
            if let Some(key) = resolved.as_deref().filter(|key| !key.is_empty()) {
                payload["session_id"] = serde_json::json!(key);
            }
        }
        let v = &payload;

        // 单条坏事件只撤销自己的写入，保留同批其他合法事件。
        let event = tx.savepoint()?;
        let result: Result<bool, metria_storage::StorageError> = match ev.kind.as_str() {
            "session" => HubDb::upsert_session_with(&event, v),
            "source" => HubDb::upsert_source_with(&event, v),
            "source_sync" => {
                let ids: Vec<String> = v
                    .get("source_ids")
                    .and_then(|value| value.as_array())
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let collector = v
                    .get("collector_id")
                    .and_then(|value| value.as_str())
                    .unwrap_or(&batch.collector_id);
                HubDb::sync_collector_sources_with(&event, collector, &ids, Utc::now())
                    .map(|_| true)
            }
            "message" => {
                HubDb::insert_message_with(&event, v, resolved.as_deref().unwrap_or_default())
            }
            "call" => {
                st.db
                    .insert_call_with(&event, v, resolved.as_deref().unwrap_or_default(), false)
            }
            "usage" => {
                st.db
                    .insert_usage_with(&event, v, resolved.as_deref().unwrap_or_default(), false)
            }
            "quota" => HubDb::upsert_quota_snapshot_with(&event, v),
            "tool" => HubDb::insert_tool_with(&event, v),
            "subagent" => HubDb::insert_subagent_with(&event, v),
            other => Err(metria_storage::StorageError::Query(format!(
                "未知事件类型 {other}"
            ))),
        };

        match result {
            Ok(is_new) => {
                event.commit()?;
                // 即使调用/用量是重传的重复事件，也纳入聚合刷新：
                // 上次明细已提交但聚合刷新失败时，本次重试可以修复会话摘要。
                let refresh_key = match ev.kind.as_str() {
                    "call" => resolved.clone().filter(|key| !key.is_empty()),
                    "usage"
                        if v.get("model_call_id")
                            .and_then(|x| x.as_str())
                            .is_some_and(|id| !id.is_empty()) =>
                    {
                        resolved.clone().filter(|key| !key.is_empty())
                    }
                    _ => None,
                };
                if let Some(key) = refresh_key {
                    sessions_to_refresh.insert(key);
                }
                if matches!(ev.kind.as_str(), "call" | "usage") {
                    if let Some(ts) = perf_event_time(&ev.kind, v) {
                        let hour = crate::perfrollup::floor_hour(ts);
                        if hour < perf_invalidate_cutoff {
                            perf_hours_to_invalidate.insert(hour);
                        }
                    }
                }
                if ev.kind == "usage" {
                    if let Some(call_id) = v
                        .get("model_call_id")
                        .and_then(|x| x.as_str())
                        .filter(|id| !id.is_empty())
                    {
                        usage_call_ids.insert(call_id.to_string());
                    }
                }
                if is_new {
                    accepted.push(ev.event_id.clone());
                    // 子 Agent 会话不计入会话汇总（session_count 等），其 call/usage 照常计入
                    let is_subagent_session = ev.kind == "session"
                        && v.get("parent_session_id").is_some_and(|x| !x.is_null());
                    notifications.push(ev.kind.as_str());
                    // 仅在事件首次落库时推进来源新鲜度，避免重传回写
                    if let Some(raw_id) = v
                        .get("source_id")
                        .and_then(|x| x.as_str())
                        .and_then(|pseudo| source_map.get(pseudo))
                    {
                        if let Some(ts) = event_timestamp(&ev.kind, v) {
                            let entry = source_event_times.entry(raw_id.clone()).or_insert(ts);
                            if ts > *entry {
                                *entry = ts;
                            }
                        }
                    }
                    if !is_subagent_session {
                        rollup_batch.push((ev.kind.clone(), payload));
                    }
                } else {
                    duplicate.push(ev.event_id.clone());
                }
            }
            Err(e) => {
                event.finish()?;
                failed.push(metria_protocol::FailedEvent {
                    event_id: ev.event_id.clone(),
                    reason: e.to_string(),
                    retryable: false,
                });
            }
        }
    }

    for key in &sessions_to_refresh {
        st.db.refresh_session_agg(&tx, key)?;
    }
    let refs: Vec<_> = rollup_batch
        .iter()
        .map(|(kind, payload)| (kind.as_str(), payload))
        .collect();
    HubDb::rollup_events_with(&tx, &refs)?;

    if !usage_call_ids.is_empty() {
        let placeholders = vec!["?"; usage_call_ids.len()].join(",");
        let sql = format!("SELECT started_at FROM model_calls WHERE id IN ({placeholders})");
        let mut stmt = tx.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(usage_call_ids), |r| r.get::<_, String>(0))?;
        for started_at in rows {
            if let Ok(ts) = DateTime::parse_from_rfc3339(&started_at?) {
                let hour = crate::perfrollup::floor_hour(ts.with_timezone(&Utc));
                if hour < perf_invalidate_cutoff {
                    perf_hours_to_invalidate.insert(hour);
                }
            }
        }
    }
    // 持写连接时只能尝试获取重建锁，不能反向等待。
    let guard = if perf_hours_to_invalidate.is_empty() {
        None
    } else {
        let guard = st.db.try_rebuild_guard();
        let hours: Vec<_> = perf_hours_to_invalidate.into_iter().collect();
        crate::perfrollup::invalidate_hours_with(&tx, &hours, guard.is_some())?;
        guard
    };
    if !source_event_times.is_empty() {
        let items: Vec<(String, String)> = source_event_times
            .into_iter()
            .map(|(id, ts)| (id, ts.to_rfc3339()))
            .collect();
        HubDb::touch_source_events_with(&tx, &items)?;
    }

    HubDb::record_batch_with(
        &tx,
        &batch.batch_id,
        &batch.node_id,
        &batch.collector_id,
        batch.events.len() as i64,
        bytes,
    )?;
    tx.commit()?;
    drop(guard);
    drop(writer);
    for kind in notifications {
        publish_ingest(st, kind);
    }

    Ok(UploadResponse {
        batch_id: batch.batch_id.clone(),
        ok: failed.is_empty(),
        accepted,
        duplicate,
        failed,
        message: None,
    })
}

/// 批次内去重键：与各表既有幂等键一致，只按身份去重，不按内容去重。
fn event_identity_key(ev: &BatchEvent) -> Option<String> {
    let payload = &ev.payload;
    let id = |key: &str| {
        payload
            .get(key)
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty())
    };
    match ev.kind.as_str() {
        "session" => {
            let node = payload
                .get("node_id")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            Some(format!("session:{node}:{}", id("source_session_id")?))
        }
        "call" | "message" | "tool" | "subagent" | "source" => {
            Some(format!("{}:{}", ev.kind, id("id")?))
        }
        "usage" => id("event_id").map(|event_id| format!("usage:{event_id}")),
        // quota 用状态表主键和 observed_at 处理新鲜度：同批不同窗口/时间不能合并成一个键。
        "quota" => None,
        _ => None,
    }
}

/// 性能预聚合使用的事件时间：call 用 started_at，usage 用 timestamp。
fn perf_event_time(kind: &str, v: &serde_json::Value) -> Option<DateTime<Utc>> {
    let key = match kind {
        "call" => "started_at",
        "usage" => "timestamp",
        _ => return None,
    };
    v.get(key)
        .and_then(|value| value.as_str())
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc))
}

/// 事件自身的时间戳（用于 sources.last_event_at 新鲜度回写）。
///
/// 各类型取语义上的代表时间；缺失或不可解析返回 None（不硬造）。
fn event_timestamp(kind: &str, v: &serde_json::Value) -> Option<DateTime<Utc>> {
    let s = match kind {
        "session" => v
            .get("last_activity_at")
            .or_else(|| v.get("started_at"))
            .and_then(|x| x.as_str()),
        "call" => v
            .get("completed_at")
            .or_else(|| v.get("started_at"))
            .and_then(|x| x.as_str()),
        "usage" => v.get("timestamp").and_then(|x| x.as_str()),
        "quota" => v.get("observed_at").and_then(|x| x.as_str()),
        "message" | "tool" | "subagent" => v.get("created_at").and_then(|x| x.as_str()),
        _ => None,
    }?;
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

async fn ingest_batch(State(st): State<AppState>, req: axum::extract::Request) -> Response {
    let identity = req.extensions().get::<CollectorIdentity>().cloned();
    let body = match axum::body::to_bytes(req.into_body(), 16 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return json_err(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                "请求体过大",
            )
        }
    };
    let decompressed: Vec<u8> = if body_encoding(body.as_ref()) == "zstd" {
        match zstd_decode(body.as_ref()) {
            Ok(d) => d,
            Err(e) => return json_err(StatusCode::BAD_REQUEST, "decode_failed", &e),
        }
    } else {
        body.to_vec()
    };
    if decompressed.len() > metria_protocol::limits::MAX_UNCOMPRESSED_BODY {
        return json_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "body_too_large",
            "解压后超过大小上限",
        );
    }
    let batch: UploadBatch = match serde_json::from_slice(&decompressed) {
        Ok(b) => b,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, "invalid_batch", &e.to_string()),
    };
    if let Err(e) = metria_protocol::validate_batch(&batch) {
        return json_err(StatusCode::BAD_REQUEST, "invalid_batch", &e);
    }

    // node/collector 关系校验：token 身份与 batch 声明一致（env bootstrap token 跳过）
    if let Some(identity) = &identity {
        if identity.node_id != batch.node_id || identity.collector_id != batch.collector_id {
            return json_err(
                StatusCode::FORBIDDEN,
                "identity_mismatch",
                "batch node/collector 与 token 身份不匹配",
            );
        }
    }

    let bytes = decompressed.len() as i64;
    drop(decompressed);
    run_blocking_labeled("ingest_batch", move || {
        Json(process_batch(&st, &batch, bytes)).into_response()
    })
    .await
}

// ============ SSE ============

async fn sse_stream(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(p): Query<RangeParams>,
) -> Response {
    let authed = auth_user(&st, &headers).is_some()
        || p.token
            .as_deref()
            .map(|t| st.sessions.lock().unwrap().contains_key(t))
            .unwrap_or(false);
    if !authed {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized", "未登录");
    }
    use axum::response::sse::Event;
    let mut rx = st.sse.tx.subscribe();
    let stream = async_stream::stream! {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
        loop {
            tokio::select! {
                Ok(msg) = rx.recv() => {
                    yield Ok::<_, std::convert::Infallible>(Event::default().data(msg));
                }
                _ = tick.tick() => {
                    yield Ok::<_, std::convert::Infallible>(Event::default().event("ping").data("{}"));
                }
            }
        }
    };
    let mut response = Sse::new(stream).into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

#[cfg(test)]
mod blocking_log_tests {
    use super::*;
    use std::sync::mpsc;
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Metadata, Subscriber};

    #[derive(Default)]
    struct TimingLog {
        fixture: bool,
        elapsed: u64,
        queued: u64,
        running: u64,
    }

    impl Visit for TimingLog {
        fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}

        fn record_str(&mut self, field: &Field, value: &str) {
            if field.name() == "label" {
                self.fixture = value == "cancelled_handler_fixture";
            }
        }

        fn record_u64(&mut self, field: &Field, value: u64) {
            match field.name() {
                "elapsed_ms" => self.elapsed = value,
                "blocking_queue_ms" => self.queued = value,
                "blocking_run_ms" => self.running = value,
                _ => {}
            }
        }
    }

    struct SlowLogs(mpsc::Sender<TimingLog>);

    impl Subscriber for SlowLogs {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.is_event() && metadata.fields().field("blocking_run_ms").is_some()
        }

        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }
        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}

        fn event(&self, event: &Event<'_>) {
            let mut timing = TimingLog::default();
            event.record(&mut timing);
            if timing.fixture {
                let _ = self.0.send(timing);
            }
        }
    }

    #[tokio::test]
    async fn slow_blocking_task_logs_after_request_is_cancelled() {
        let (logs, observed) = mpsc::channel();
        tracing::subscriber::set_global_default(SlowLogs(logs)).unwrap();
        let (started, entered) = tokio::sync::oneshot::channel();
        let (finish, release) = mpsc::channel();
        let request = tokio::spawn(run_blocking_with_stages(
            "cancelled_handler_fixture",
            move |_| {
                started.send(()).unwrap();
                release.recv_timeout(Duration::from_secs(3)).unwrap();
                StatusCode::OK.into_response()
            },
        ));
        tokio::time::timeout(Duration::from_secs(2), entered)
            .await
            .unwrap()
            .unwrap();
        request.abort();
        assert!(request.await.is_err_and(|error| error.is_cancelled()));
        tokio::time::sleep(Duration::from_millis(550)).await;
        finish.send(()).unwrap();
        let log = observed.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(log.running >= 500);
        assert!((log.queued + log.running..=log.queued + log.running + 1).contains(&log.elapsed));
    }
}

#[cfg(test)]
mod auth_tests {
    use super::*;

    #[test]
    fn argon2_hash_and_verify_roundtrip() {
        let h = hash_password("s3cret");
        assert!(h.starts_with("$argon2"), "应生成 PHC argon2 哈希: {h}");
        assert!(verify_password("s3cret", &h));
        assert!(!verify_password("wrong", &h));
    }

    #[test]
    fn legacy_prehash_still_verifies() {
        let old = format!("prehash:{}", blake3_hex("oldpass"));
        assert!(verify_password("oldpass", &old));
        assert!(!verify_password("nope", &old));
    }

    #[test]
    fn signed_session_roundtrip() {
        let tok = sign_session("admin");
        assert!(tok.starts_with("sess."));
        assert_eq!(verify_session(&tok).as_deref(), Some("admin"));
        // 篡改 token 应校验失败
        assert_eq!(verify_session(&format!("{tok}x")), None);
        assert_eq!(verify_session("sess.garbage"), None);
    }

    #[test]
    fn excluded_dimensions_use_parameterized_not_in_filters() {
        let params = RangeParams {
            exclude_client_ids: Some("codex, opencode".into()),
            exclude_models: Some("model-a,model-b".into()),
            ..RangeParams::default()
        };
        let (filter, args) = range_filter(&params);
        assert!(filter.contains("client_id NOT IN (?3, ?4)"));
        assert!(filter.contains("model NOT IN (?5, ?6)"));
        assert_eq!(args.len(), 4);
        assert_eq!(args[0], "codex".to_string().into());
        assert_eq!(args[3], "model-b".to_string().into());
    }
}

#[cfg(test)]
mod ingest_batch_tests {
    use super::*;
    use serde_json::json;

    fn test_state(tag: &str) -> AppState {
        let dir = std::env::temp_dir().join(format!(
            "metria-ingest-batch-{}-{}",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = HubConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            data_dir: dir.clone(),
            database_url: format!("sqlite://{}/hub.db", dir.display()),
            content_mode: metria_core::ContentMode::Metadata,
            timezone: chrono_tz::Tz::UTC,
            log_filter: "error".into(),
            demo: false,
            oidc: None,
        };
        let db = HubDb::open(&cfg).unwrap();
        db.apply_migrations().unwrap();
        AppState {
            db,
            cfg,
            sse: SseHub::new(),
            sessions: Default::default(),
            collector_token: None,
            oidc: Default::default(),
        }
    }

    fn session_event(sid: &str) -> BatchEvent {
        BatchEvent {
            kind: "session".into(),
            event_id: format!("event-session-{sid}"),
            payload: json!({
                "id": format!("ulid-{sid}"),
                "source_session_id": sid,
                "node_id": "n1",
                "collector_id": "c1",
                "source_id": "src1",
                "client_id": "codex",
                "started_at": "2026-08-10T08:00:00Z",
                "last_activity_at": "2026-08-10T08:10:00Z",
                "status": "active",
                "created_at": "2026-08-10T08:00:00Z"
            }),
        }
    }

    fn call_event(sid: &str, call_id: &str, event_id: &str) -> BatchEvent {
        BatchEvent {
            kind: "call".into(),
            event_id: event_id.into(),
            payload: json!({
                "id": call_id,
                "source_call_id": format!("src-{call_id}"),
                "node_id": "n1",
                "collector_id": "c1",
                "source_id": "src1",
                "client_id": "codex",
                "session_id": format!("ulid-{sid}"),
                "model_raw": "gpt-5.6-sol",
                "model_normalized": "gpt-5.6-sol",
                "started_at": "2026-08-10T08:10:00Z",
                "completed_at": "2026-08-10T08:11:00Z",
                "status": "success",
                "call_granularity": "call",
                "input_tokens": 100,
                "output_tokens": 10
            }),
        }
    }

    fn usage_event(sid: &str, call_id: &str, usage_id: &str, event_id: &str) -> BatchEvent {
        BatchEvent {
            kind: "usage".into(),
            event_id: event_id.into(),
            payload: json!({
                "event_id": usage_id,
                "schema_version": 1,
                "node_id": "n1",
                "collector_id": "c1",
                "source_id": "src1",
                "client_id": "codex",
                "adapter_id": "codex",
                "adapter_version": "0.1.0",
                "model_call_id": call_id,
                "session_id": format!("ulid-{sid}"),
                "timestamp": "2026-08-10T08:10:30Z",
                "provider_normalized": "openai",
                "model_normalized": "gpt-5.6-sol",
                "usage": {
                    "input": 1000,
                    "output": 500,
                    "cache_read": null,
                    "cache_write": null,
                    "reasoning": null
                },
                "cost": {
                    "reported_micro_usd": null,
                    "calculated_micro_usd": null,
                    "estimated_micro_usd": null
                },
                "quality": {
                    "usage_source": "reported",
                    "granularity": "call",
                    "confidence": 1.0
                }
            }),
        }
    }

    fn batch(events: Vec<BatchEvent>) -> UploadBatch {
        UploadBatch {
            schema_version: 1,
            batch_id: format!("batch-{}", events.len()),
            node_id: "n1".into(),
            collector_id: "c1".into(),
            agent_version: "0.1.0".into(),
            events,
        }
    }

    fn count(st: &AppState, table: &str) -> i64 {
        st.db
            .conn()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    fn rollup_totals(st: &AppState) -> (i64, i64, i64, i64) {
        st.db
            .conn()
            .query_row(
                "SELECT COALESCE(SUM(session_count),0),
                        COALESCE(SUM(model_call_count),0),
                        COALESCE(SUM(input_tokens),0),
                        COALESCE(SUM(output_tokens),0)
                 FROM hourly_rollups",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
    }

    #[test]
    fn writer_timeout_retries_once_without_double_counting() {
        let st = test_state("writer-timeout");
        st.db
            .conn()
            .busy_timeout(std::time::Duration::from_millis(15))
            .unwrap();
        let other = HubDb::open(&st.cfg).unwrap();
        let lock = other.conn();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let input = batch(vec![
            session_event("lock"),
            call_event("lock", "call", "evt"),
            usage_event("lock", "call", "usage", "usage-evt"),
        ]);
        let mut events = st.sse.tx.subscribe();
        let blocked = process_batch(&st, &input, 0);
        assert!(!blocked.ok && blocked.accepted.is_empty() && blocked.duplicate.is_empty());
        assert_eq!(blocked.failed.len(), 3);
        assert!(blocked.failed.iter().all(|failure| failure.retryable));
        assert!(events.try_recv().is_err());
        assert_eq!(count(&st, "model_calls"), 0);
        lock.execute_batch("ROLLBACK").unwrap();
        assert_eq!(process_batch(&st, &input, 0).accepted.len(), 3);
        assert!(events.try_recv().is_ok());
        assert_eq!(process_batch(&st, &input, 0).duplicate.len(), 3);
        assert_eq!(rollup_totals(&st), (1, 1, 1000, 500));
        assert_eq!(count(&st, "usage_events"), 1);
        assert_eq!(count(&st, "upload_batches"), 1);
    }

    #[test]
    fn failed_summary_rolls_back_details_and_publication() {
        let st = test_state("rollback-summary");
        st.db
            .conn()
            .execute_batch(
                "CREATE TRIGGER stop_summary BEFORE UPDATE OF model_call_count ON sessions
             BEGIN SELECT RAISE(ABORT, 'summary unavailable'); END;",
            )
            .unwrap();
        let mut events = st.sse.tx.subscribe();
        let input = batch(vec![session_event("s"), call_event("s", "c", "e")]);
        let reply = process_batch(&st, &input, 0);
        assert_eq!(reply.failed.len(), 2);
        assert!(reply.failed.iter().all(|f| f.retryable));
        assert!(events.try_recv().is_err());
        for table in [
            "sessions",
            "model_calls",
            "hourly_rollups",
            "upload_batches",
        ] {
            assert_eq!(count(&st, table), 0);
        }
        st.db
            .conn()
            .execute_batch("DROP TRIGGER stop_summary")
            .unwrap();
        assert_eq!(process_batch(&st, &input, 0).accepted.len(), 2);
        assert_eq!(rollup_totals(&st).1, 1);
    }

    #[test]
    fn malformed_event_rolls_back_its_own_changes_only() {
        let st = test_state("partial-rollback");
        st.db
            .conn()
            .execute_batch(
                "CREATE TRIGGER reject_bad AFTER INSERT ON model_calls WHEN NEW.id = 'bad'
             BEGIN SELECT RAISE(FAIL, 'invalid record'); END;",
            )
            .unwrap();
        let input = batch(vec![
            session_event("s"),
            call_event("s", "bad", "invalid"),
            call_event("s", "good", "valid"),
        ]);
        let reply = process_batch(&st, &input, 0);
        assert_eq!(reply.failed.len(), 1);
        assert_eq!(reply.failed[0].event_id, "invalid");
        assert!(!reply.failed[0].retryable);
        assert_eq!(reply.accepted.len(), 2);
        assert_eq!(count(&st, "model_calls"), 1);
        assert_eq!(rollup_totals(&st).1, 1);
    }

    #[test]
    fn pricing_resolves_only_related_rules_in_one_snapshot() {
        let st = test_state("scoped-pricing");
        for rule in [
            json!({"model_pattern":"alias", "price_equivalent_to":"vendor/TARGET"}),
            json!({"model_pattern":"target", "input_price":7}),
            json!({"model_pattern":"target", "input_price":9}),
            json!({"model_pattern":"al?as", "input_price":10}),
            json!({"model_pattern":"unrelated", "input_price":11}),
            json!({"model_pattern":"alias", "input_price":13}),
        ] {
            st.db.insert_pricing_rule(&rule).unwrap();
        }
        st.db
            .conn()
            .execute(
                "UPDATE pricing_rules SET input_price='bad' WHERE input_price=13",
                [],
            )
            .unwrap();
        assert_eq!(st.db.load_all_rules().len(), 5);
        st.db.init_read_pool().unwrap();
        let c = st.db.read_conn();
        assert!(HubDb::rules_for_models(&c, []).unwrap().is_empty());
        let snapshot = c.unchecked_transaction().unwrap();
        let models = ["company/ALIAS"];
        let rules = HubDb::rules_for_models(&snapshot, models).unwrap();
        assert_eq!(
            rules.iter().map(|r| r.input_price).collect::<Vec<_>>(),
            [None, Some(7), Some(9), Some(10)]
        );
        st.db
            .conn()
            .execute(
                "UPDATE pricing_rules SET input_price=21 WHERE input_price=7",
                [],
            )
            .unwrap();
        assert_eq!(
            HubDb::rules_for_models(&snapshot, models).unwrap()[1].input_price,
            Some(7)
        );
        snapshot.commit().unwrap();
        assert_eq!(
            HubDb::rules_for_models(&c, models).unwrap()[1].input_price,
            Some(21)
        );
        assert!(c.is_autocommit());
    }

    #[test]
    fn batch_dedupes_same_identity_and_refreshes_session_once() {
        let st = test_state("dedupe");
        let events = vec![
            session_event("s1"),
            call_event("s1", "call-1", "event-call-1"),
            call_event("s1", "call-1", "event-call-1-retry"),
            usage_event("s1", "call-1", "usage-1", "event-usage-1"),
            usage_event("s1", "call-1", "usage-1", "event-usage-1-retry"),
        ];
        let resp = process_batch(&st, &batch(events), 0);

        assert_eq!(resp.accepted.len(), 3, "session + 首个 call + 首个 usage");
        assert_eq!(resp.duplicate.len(), 2, "同批重复的 call/usage 应被去重");
        assert_eq!(count(&st, "model_calls"), 1);
        assert_eq!(count(&st, "usage_events"), 1);
        assert_eq!(rollup_totals(&st), (1, 1, 1000, 500));
        assert_eq!(st.db.refresh_agg_calls(), 1, "同一会话每批只刷新一次");
    }

    #[test]
    fn different_call_ids_are_not_deduped() {
        let st = test_state("distinct");
        let events = vec![
            session_event("s2"),
            call_event("s2", "call-a", "event-a"),
            call_event("s2", "call-b", "event-b"),
        ];
        let resp = process_batch(&st, &batch(events), 0);

        assert_eq!(resp.accepted.len(), 3);
        assert!(resp.duplicate.is_empty());
        assert_eq!(count(&st, "model_calls"), 2);
        assert_eq!(rollup_totals(&st).1, 2);
        assert_eq!(st.db.refresh_agg_calls(), 1);
    }

    #[test]
    fn duplicate_session_event_only_counts_once() {
        let st = test_state("session-dup");
        let first = session_event("s4");
        let mut retry = session_event("s4");
        retry.event_id = "event-session-s4-retry".into();
        let resp = process_batch(&st, &batch(vec![first, retry]), 0);

        assert_eq!(resp.accepted.len(), 1);
        assert_eq!(resp.duplicate.len(), 1);
        assert_eq!(count(&st, "sessions"), 1);
        assert_eq!(rollup_totals(&st).0, 1);
    }

    #[test]
    fn repeated_batch_does_not_double_count() {
        let st = test_state("repeat");
        let events = vec![
            session_event("s3"),
            call_event("s3", "call-3", "event-call-3"),
            usage_event("s3", "call-3", "usage-3", "event-usage-3"),
        ];
        let first = process_batch(&st, &batch(events.clone()), 0);
        assert_eq!(first.accepted.len(), 3);
        let before = rollup_totals(&st);

        let second = process_batch(&st, &batch(events), 0);
        assert!(second.accepted.is_empty());
        assert_eq!(second.duplicate.len(), 3);
        assert_eq!(count(&st, "model_calls"), 1);
        assert_eq!(count(&st, "usage_events"), 1);
        assert_eq!(rollup_totals(&st), before);
    }

    #[test]
    fn late_call_invalidates_perf_rollup_hour() {
        let st = test_state("perf-invalidate");
        let hour = crate::perfrollup::floor_hour(Utc::now()) - chrono::Duration::hours(4);
        let started = (hour + chrono::Duration::minutes(10)).to_rfc3339();
        let sid = "perf-late";
        let session_key = format!("n1:{sid}");
        let session_payload = json!({
            "id": format!("ulid-{sid}"),
            "source_session_id": sid,
            "node_id": "n1",
            "collector_id": "c1",
            "source_id": "src1",
            "client_id": "codex",
            "started_at": started,
            "last_activity_at": started,
            "status": "active",
            "created_at": started
        });
        assert!(st.db.upsert_session(&session_payload).unwrap());

        let call_payload = |id: &str| {
            json!({
                "id": id,
                "source_call_id": id,
                "node_id": "n1",
                "collector_id": "c1",
                "source_id": "src1",
                "client_id": "codex",
                "session_id": format!("ulid-{sid}"),
                "model_normalized": "gpt-5.6-sol",
                "started_at": started,
                "completed_at": (hour + chrono::Duration::minutes(11)).to_rfc3339(),
                "status": "success",
                "call_granularity": "call",
                "duration_ms": 1000
            })
        };
        assert!(st
            .db
            .insert_call(&call_payload("perf-call-1"), &session_key)
            .unwrap());
        crate::perfrollup::rebuild_history(&st.db).unwrap();

        let bucket = crate::perfrollup::hour_bucket(hour);
        let perf_rows = |st: &AppState| -> i64 {
            st.db
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM hourly_performance_rollups WHERE bucket = ?1",
                    [&bucket],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(perf_rows(&st), 1, "4 小时前应已构建预聚合");

        let resp = process_batch(
            &st,
            &batch(vec![
                BatchEvent {
                    kind: "session".into(),
                    event_id: "event-session-perf-late".into(),
                    payload: session_payload,
                },
                BatchEvent {
                    kind: "call".into(),
                    event_id: "event-call-perf-2".into(),
                    payload: call_payload("perf-call-2"),
                },
            ]),
            0,
        );
        assert!(resp.ok);
        assert_eq!(perf_rows(&st), 0, "晚到补采应失效旧小时预聚合");

        let fast =
            crate::perfrollup::fast_aggregate(&st.db, hour, hour + chrono::Duration::hours(1), "")
                .unwrap()
                .unwrap();
        let raw =
            crate::perfrollup::scan_calls(&st.db, hour, hour + chrono::Duration::hours(1), "", &[])
                .unwrap();
        assert_eq!(fast.call_count, raw.call_count, "失效后应按明细补齐");
        assert_eq!(fast.call_count, 2, "两条调用各计一次");
    }

    #[test]
    fn usage_call_cross_hour_invalidates_both_hours() {
        let st = test_state("perf-cross-hour");
        let call_hour = crate::perfrollup::floor_hour(Utc::now()) - chrono::Duration::hours(4);
        let usage_hour = call_hour - chrono::Duration::hours(1);
        let call_started = (call_hour + chrono::Duration::minutes(10)).to_rfc3339();
        let usage_timestamp = (usage_hour + chrono::Duration::minutes(20)).to_rfc3339();
        let sid = "perf-cross";
        let session_key = format!("n1:{sid}");
        let session_payload = json!({
            "id": format!("ulid-{sid}"),
            "source_session_id": sid,
            "node_id": "n1",
            "collector_id": "c1",
            "source_id": "src1",
            "client_id": "codex",
            "started_at": call_started,
            "last_activity_at": call_started,
            "status": "active",
            "created_at": call_started
        });
        assert!(st.db.upsert_session(&session_payload).unwrap());
        let call_payload = json!({
            "id": "perf-cross-call",
            "source_call_id": "perf-cross-call",
            "node_id": "n1",
            "collector_id": "c1",
            "source_id": "src1",
            "client_id": "codex",
            "session_id": format!("ulid-{sid}"),
            "model_normalized": "gpt-5.6-sol",
            "started_at": call_started,
            "completed_at": (call_hour + chrono::Duration::minutes(11)).to_rfc3339(),
            "status": "success",
            "call_granularity": "call",
            "duration_ms": 1000
        });
        assert!(st.db.insert_call(&call_payload, &session_key).unwrap());

        let usage_payload = json!({
            "event_id": "perf-cross-usage",
            "schema_version": 1,
            "node_id": "n1",
            "collector_id": "c1",
            "source_id": "src1",
            "client_id": "codex",
            "adapter_id": "codex",
            "adapter_version": "0.1.0",
            "model_call_id": "perf-cross-call",
            "session_id": format!("ulid-{sid}"),
            "timestamp": usage_timestamp,
            "provider_normalized": "openai",
            "model_normalized": "gpt-5.6-sol",
            "usage": {"input": 10, "output": 5},
            "cost": {},
            "quality": {"usage_source": "reported", "granularity": "call", "confidence": 1.0}
        });
        let resp = process_batch(
            &st,
            &batch(vec![
                BatchEvent {
                    kind: "session".into(),
                    event_id: "event-session-perf-cross".into(),
                    payload: session_payload,
                },
                BatchEvent {
                    kind: "usage".into(),
                    event_id: "perf-cross-usage".into(),
                    payload: usage_payload,
                },
            ]),
            0,
        );
        assert!(resp.ok);

        let dirty: Vec<String> = {
            let c = st.db.read_conn();
            let mut stmt = c
                .prepare("SELECT hour FROM perf_rollup_dirty_hours ORDER BY hour")
                .unwrap();
            let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
            rows.filter_map(Result::ok).collect()
        };
        assert_eq!(dirty.len(), 2, "call/usage 跨小时应失效两个小时");
        assert!(dirty.contains(&crate::perfrollup::hour_bucket(call_hour)));
        assert!(dirty.contains(&crate::perfrollup::hour_bucket(usage_hour)));
    }

    #[test]
    fn quota_bad_event_is_rolled_back_without_losing_valid_snapshot() {
        let st = test_state("quota-isolation");
        let account = metria_core::privacy::hash_codex_account_id("acct-synthetic-unit")
            .as_str()
            .to_string();
        let observed_at = Utc::now().to_rfc3339();
        let quota = |used_percent_bp: i64| {
            json!({
                "schema_version": 1,
                "client_id": "codex",
                "account_key": account,
                "node_id": "node-unit",
                "source_id": "source-unit",
                "limit_id": "codex",
                "plan_type": "plus",
                "window_minutes": 300,
                "used_percent_bp": used_percent_bp,
                "resets_at": null,
                "observed_at": observed_at,
            })
        };
        let response = process_batch(
            &st,
            &batch(vec![
                BatchEvent {
                    kind: "quota".into(),
                    event_id: "blake3:quota-unit-valid".into(),
                    payload: quota(1_000),
                },
                BatchEvent {
                    kind: "quota".into(),
                    event_id: "blake3:quota-unit-invalid".into(),
                    payload: quota(10_001),
                },
            ]),
            0,
        );
        assert_eq!(response.accepted.len(), 1);
        assert_eq!(response.failed.len(), 1);
        assert_eq!(response.failed[0].event_id, "blake3:quota-unit-invalid");
        let count: i64 = {
            let c = st.db.read_conn();
            c.query_row("SELECT COUNT(*) FROM quota_window_states", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count, 1, "坏额度事件只回滚自己，有效额度仍保留");
    }
}
