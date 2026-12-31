//! Codex 会话构建器。

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use metria_core::model::{
    CacheTransportBehavior, CallGranularity, ContextTransportMode, EventId, Id, Message, ModelCall,
    QuotaSnapshot, Session, SessionStatus, SubagentRelation, ToolEvent, TrafficEstimate, Turn,
    UsageEvent, UsageGranularity, UsageSource, QUOTA_SCHEMA_VERSION,
};
use metria_core::normalize::normalize_model;
use metria_core::privacy::hash_codex_account_id;
use metria_traffic::{estimate, EstimateInput};
use serde::{Deserialize, Serialize};

/// 未完成调用的计时边界快照（`restore_timing_event` 影响的全部字段）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TimingSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_call_started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_call_started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_visible_output_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_reasoning_output_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output_at: Option<DateTime<Utc>>,
}

/// 增量解析上下文快照：覆盖有界回溯恢复的全部状态，随 JSONL 游标持久化。
///
/// 恢复结果必须与回溯路径一致；缺失或文件身份变化时回退回溯。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub source_session_id: String,
    pub started_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_key: Option<metria_core::model::ContentHash>,
    #[serde(default)]
    pub account_checked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory_hash: Option<metria_core::model::ContentHash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_normalized: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_model_raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_model_normalized: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_model_raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_model_normalized: Option<String>,
    #[serde(default = "default_context_transport_mode")]
    pub context_transport_mode: ContextTransportMode,
    #[serde(default = "default_cache_transport_behavior")]
    pub cache_transport_behavior: CacheTransportBehavior,
    #[serde(default)]
    pub timing: TimingSnapshot,
}

fn default_context_transport_mode() -> ContextTransportMode {
    ContextTransportMode::FullContext
}

fn default_cache_transport_behavior() -> CacheTransportBehavior {
    CacheTransportBehavior::FullContentSent
}

impl Default for SessionSnapshot {
    fn default() -> Self {
        Self {
            source_session_id: String::new(),
            started_at: Utc::now(),
            account_key: None,
            account_checked: false,
            working_directory_hash: None,
            provider_raw: None,
            provider_normalized: None,
            primary_model_raw: None,
            primary_model_normalized: None,
            current_model_raw: None,
            current_model_normalized: None,
            context_transport_mode: default_context_transport_mode(),
            cache_transport_behavior: default_cache_transport_behavior(),
            timing: TimingSnapshot::default(),
        }
    }
}

/// 用于 token_count 去重的 usage 键。
type UsageKey = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

/// Codex 的 `input_tokens` 已包含 cached 与 cache_write，归一化为非缓存输入。
///
/// Metria 约定 `input` 为非缓存输入（缓存读写单独计列）；不归一化会把缓存
/// 重复计入输入，导致总 Token、缓存命中率与费用虚高。
pub fn fresh_input(
    input: Option<i64>,
    cache_read: Option<i64>,
    cache_write: Option<i64>,
) -> Option<i64> {
    input.map(|value| (value - cache_read.unwrap_or(0) - cache_write.unwrap_or(0)).max(0))
}

/// Codex 的 `output_tokens` 已包含 `reasoning_output_tokens`，归一化为不含推理的
/// 生成 Token。
///
/// Metria 约定 `output` 为不含推理的生成 Token（推理单独计列并单独计价）；
/// 不归一化会把推理重复计入总 Token，并按输出单价重复计费。
pub fn fresh_output(output: Option<i64>, reasoning: Option<i64>) -> Option<i64> {
    output.map(|value| (value - reasoning.unwrap_or(0)).max(0))
}

/// 会话构建上下文。
#[derive(Debug, Clone)]
pub struct BuildCtx {
    pub node_id: String,
    pub collector_id: Id,
    pub source_id: Id,
    pub client_id: String,
}

/// 累积正文上限。
const RUNNING_TEXT_CAP: usize = 512 * 1024;

/// 会话标题最大长度。
const TITLE_MAX_CHARS: usize = 50;

/// 会话标题候选的过滤规则：命中则视为系统注入内容，跳过。
fn looks_like_system_content(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return true;
    }
    // Codex 会话开头常注入 AGENTS.md / 系统指令 / 环境上下文，不作为标题。
    let lower = t.to_lowercase();
    lower.starts_with("# agents.md")
        || lower.starts_with("<instructions>")
        || lower.starts_with("<skills_instructions>")
        || lower.starts_with("<environment_context>")
        || lower.starts_with("you are `")
        || t.starts_with('#')
}

/// Codex 会话构建状态。
#[derive(Debug)]
pub struct SessionBuilder {
    ctx: BuildCtx,
    pub session: Session,
    pub turns: Vec<Turn>,
    pub messages: Vec<Message>,
    pub calls: Vec<ModelCall>,
    pub usage: Vec<UsageEvent>,
    pub tools: Vec<ToolEvent>,
    pub subagents: Vec<SubagentRelation>,
    pub traffic: Vec<TrafficEstimate>,
    pub quota: Vec<QuotaSnapshot>,
    pub context_transport_mode: ContextTransportMode,
    pub cache_transport_behavior: CacheTransportBehavior,
    current_turn: Option<Id>,
    /// 来源日志的回合标识（新 rollout 的 `turn_id`）；用于区分同一会话的多个回合。
    current_source_turn_id: Option<String>,
    current_call_started_at: Option<DateTime<Utc>>,
    pending_call_started_at: Option<DateTime<Utc>>,
    first_visible_output_at: Option<DateTime<Utc>>,
    first_reasoning_output_at: Option<DateTime<Utc>>,
    /// 当前调用内最后一个输出事件时间（可见或 reasoning）。
    last_output_at: Option<DateTime<Utc>>,
    tool_map: HashMap<String, usize>,
    running_text: String,
    running_bytes: usize,
    last_activity: Option<DateTime<Utc>>,
    message_seq: i64,
    turn_seq: i64,
    last_usage_key: Option<UsageKey>,
    current_model_raw: Option<String>,
    current_model_normalized: Option<String>,
    account_key: Option<metria_core::model::ContentHash>,
    account_checked: bool,
    quota_account_warning_emitted: bool,
    pub warnings: Vec<String>,
}

impl SessionBuilder {
    pub fn new(ctx: BuildCtx, source_session_id: String, started_at: DateTime<Utc>) -> Self {
        // 用 source_session_id 作为会话 id，保证 call/usage/traffic 的 session_id
        // 与 hub sessions 表 source_session_id 一致，可被 hub 正确关联（跨批次）。
        let session = Session {
            id: Id::parse(&source_session_id).unwrap_or_else(|_| Id::new()),
            source_session_id,
            node_id: ctx.node_id.clone(),
            collector_id: ctx.collector_id.clone(),
            source_id: ctx.source_id.clone(),
            client_id: ctx.client_id.clone(),
            project_id: None,
            parent_session_id: None,
            title: None,
            working_directory_hash: None,
            started_at,
            ended_at: None,
            last_activity_at: Some(started_at),
            provider_raw: None,
            provider_normalized: None,
            primary_model_raw: None,
            primary_model_normalized: None,
            status: SessionStatus::Active,
            message_count: 0,
            tool_call_count: 0,
            subagent_count: 0,
            model_call_count: 0,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            reported_cost_micro_usd: None,
            calculated_cost_micro_usd: None,
            estimated_cost_micro_usd: None,
            estimated_request_bytes: None,
            estimated_response_bytes: None,
            estimated_total_bytes: None,
            traffic_confidence: None,
            content_available: false,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        Self {
            ctx,
            session,
            turns: Vec::new(),
            messages: Vec::new(),
            calls: Vec::new(),
            usage: Vec::new(),
            tools: Vec::new(),
            subagents: Vec::new(),
            traffic: Vec::new(),
            quota: Vec::new(),
            context_transport_mode: ContextTransportMode::FullContext,
            cache_transport_behavior: CacheTransportBehavior::FullContentSent,
            current_turn: None,
            current_source_turn_id: None,
            current_call_started_at: None,
            pending_call_started_at: None,
            first_visible_output_at: None,
            first_reasoning_output_at: None,
            last_output_at: None,
            tool_map: HashMap::new(),
            running_text: String::new(),
            running_bytes: 0,
            last_activity: Some(started_at),
            message_seq: 0,
            turn_seq: 0,
            last_usage_key: None,
            current_model_raw: None,
            current_model_normalized: None,
            account_key: None,
            account_checked: false,
            quota_account_warning_emitted: false,
            warnings: Vec::new(),
        }
    }

    pub fn set_meta(
        &mut self,
        cwd: Option<&str>,
        cli_version: Option<&str>,
        provider: Option<&str>,
    ) {
        if let Some(cwd) = cwd {
            if self.session.working_directory_hash.is_none() {
                self.session.working_directory_hash = Some(metria_core::privacy::hash_path(cwd));
            }
        }
        if self.session.provider_raw.is_none() {
            self.session.provider_raw = provider.map(|s| s.to_string());
            self.session.provider_normalized =
                provider.map(metria_core::normalize::normalize_provider);
        }
        let _ = cli_version;
    }

    /// 记录会话账号作用域。原始值只在本地参与哈希，不保存在 builder 或游标。
    pub fn set_account(&mut self, creator_account_id: Option<&str>) {
        self.account_checked = true;
        if let Some(raw) = creator_account_id
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        {
            self.account_key = Some(hash_codex_account_id(raw));
        }
    }

    pub fn account_key(&self) -> Option<&metria_core::model::ContentHash> {
        self.account_key.as_ref()
    }

    /// 缺少账号作用域时每条会话只提示一次，避免每个 token_count 重复刷告警。
    pub fn note_missing_quota_account(&mut self) -> bool {
        if self.quota_account_warning_emitted {
            false
        } else {
            self.quota_account_warning_emitted = true;
            true
        }
    }

    /// 标记使用服务端状态引用（previous_response_id）。
    pub fn mark_stateful_reference(&mut self) {
        self.context_transport_mode = ContextTransportMode::StatefulReference;
        self.cache_transport_behavior = CacheTransportBehavior::ReferenceOnly;
    }

    /// 记录当前模型（turn_context.model），供调用与会话主模型使用。
    pub fn set_model(&mut self, model: Option<&str>) {
        let Some(m) = model else {
            return;
        };
        let normalized = normalize_model(m);
        if self.session.primary_model_raw.is_none() {
            self.session.primary_model_raw = Some(m.to_string());
            self.session.primary_model_normalized = Some(normalized.clone());
        }
        self.current_model_raw = Some(m.to_string());
        self.current_model_normalized = Some(normalized);
    }

    /// 导出增量解析上下文快照（随游标持久化，供下一轮/重启直接恢复）。
    pub fn session_snapshot(&self) -> SessionSnapshot {
        SessionSnapshot {
            source_session_id: self.session.source_session_id.clone(),
            started_at: self.session.started_at,
            account_key: self.account_key.clone(),
            account_checked: self.account_checked,
            working_directory_hash: self.session.working_directory_hash.clone(),
            provider_raw: self.session.provider_raw.clone(),
            provider_normalized: self.session.provider_normalized.clone(),
            primary_model_raw: self.session.primary_model_raw.clone(),
            primary_model_normalized: self.session.primary_model_normalized.clone(),
            current_model_raw: self.current_model_raw.clone(),
            current_model_normalized: self.current_model_normalized.clone(),
            context_transport_mode: self.context_transport_mode,
            cache_transport_behavior: self.cache_transport_behavior,
            timing: TimingSnapshot {
                pending_call_started_at: self.pending_call_started_at,
                current_call_started_at: self.current_call_started_at,
                first_visible_output_at: self.first_visible_output_at,
                first_reasoning_output_at: self.first_reasoning_output_at,
                last_output_at: self.last_output_at,
            },
        }
    }

    /// 从快照恢复增量解析上下文；结果必须与有界回溯重放一致。
    pub fn apply_session_snapshot(&mut self, snapshot: &SessionSnapshot) {
        self.session.started_at = snapshot.started_at;
        self.account_key = snapshot.account_key.clone();
        self.account_checked = snapshot.account_checked;
        self.session.working_directory_hash = snapshot.working_directory_hash.clone();
        self.session.provider_raw = snapshot.provider_raw.clone();
        self.session.provider_normalized = snapshot.provider_normalized.clone();
        self.session.primary_model_raw = snapshot.primary_model_raw.clone();
        self.session.primary_model_normalized = snapshot.primary_model_normalized.clone();
        self.current_model_raw = snapshot.current_model_raw.clone();
        self.current_model_normalized = snapshot.current_model_normalized.clone();
        self.context_transport_mode = snapshot.context_transport_mode;
        self.cache_transport_behavior = snapshot.cache_transport_behavior;
        self.pending_call_started_at = snapshot.timing.pending_call_started_at;
        self.current_call_started_at = snapshot.timing.current_call_started_at;
        self.first_visible_output_at = snapshot.timing.first_visible_output_at;
        self.first_reasoning_output_at = snapshot.timing.first_reasoning_output_at;
        self.last_output_at = snapshot.timing.last_output_at;
    }

    /// 新用户消息 → 开新回合。
    pub fn new_turn(&mut self, at: DateTime<Utc>) -> Id {
        self.turn_seq += 1;
        let turn = Turn {
            id: Id::new(),
            session_id: self.session.id.clone(),
            source_turn_id: None,
            sequence: self.turn_seq,
            role: "user".into(),
            started_at: at,
            ended_at: None,
            provider_raw: None,
            provider_normalized: None,
            model_raw: None,
            model_normalized: None,
            finish_reason: None,
            usage_source: UsageSource::Missing,
            usage_granularity: UsageGranularity::Turn,
            usage_confidence: None,
            created_at: Utc::now(),
        };
        let id = turn.id.clone();
        self.turns.push(turn);
        self.current_turn = Some(id.clone());
        self.last_usage_key = None;
        self.begin_call(at);
        id
    }

    fn begin_call(&mut self, at: DateTime<Utc>) {
        self.current_call_started_at = Some(at);
        self.pending_call_started_at = None;
        self.first_visible_output_at = None;
        self.first_reasoning_output_at = None;
        self.last_output_at = None;
    }

    /// 按来源回合标识开新回合：`turn_id` 与当前不同（或尚未记录）时开新回合。
    ///
    /// 新 rollout 用 `task_started` 带 `turn_id` 标记回合；同回合内后续事件不应重复开回合。
    pub fn note_source_turn(&mut self, turn_id: Option<&str>, at: DateTime<Utc>) {
        match turn_id {
            Some(id) => {
                if self.current_source_turn_id.as_deref() == Some(id) {
                    return;
                }
                self.current_source_turn_id = Some(id.to_string());
                self.new_turn(at);
            }
            None => {
                self.new_turn(at);
            }
        }
    }

    /// 当前来源回合标识（旧格式没有 `turn_id` 时为 None）。
    pub fn source_turn_id(&self) -> Option<&str> {
        self.current_source_turn_id.as_deref()
    }

    /// 用户消息类事件把调用起点精化到更精确的时刻；已有输出或没有进行中的调用时不动。
    pub fn refine_call_start(&mut self, at: DateTime<Utc>) {
        if self.current_call_started_at.is_some()
            && self.first_visible_output_at.is_none()
            && self.first_reasoning_output_at.is_none()
        {
            self.current_call_started_at = Some(at);
            self.pending_call_started_at = None;
        }
    }

    /// 增量扫描恢复游标前尚未完成调用的开始边界。
    pub fn restore_call_start(&mut self, at: DateTime<Utc>) {
        self.begin_call(at);
    }

    /// 工具结果可能先于上一调用的 token_count 落盘；此时保留为下一调用起点。
    pub fn note_tool_result_input(&mut self, at: DateTime<Utc>) {
        if self.first_visible_output_at.is_some() || self.first_reasoning_output_at.is_some() {
            self.pending_call_started_at = Some(at);
        } else {
            self.begin_call(at);
        }
    }

    /// 记录当前调用第一个可见 assistant 输出，并推进末输出时间。
    pub fn note_visible_output(&mut self, at: DateTime<Utc>) {
        if self.current_call_started_at.is_some() {
            if self.first_visible_output_at.is_none() {
                self.first_visible_output_at = Some(at);
            }
            self.last_output_at = Some(at);
        }
    }

    /// 记录 reasoning 事件，仅在没有可见 assistant 输出时作为首输出回退；同时推进末输出时间。
    pub fn note_reasoning_output(&mut self, at: DateTime<Utc>) {
        if self.current_call_started_at.is_some() {
            if self.first_reasoning_output_at.is_none() {
                self.first_reasoning_output_at = Some(at);
            }
            self.last_output_at = Some(at);
        }
    }

    /// token_count 已关闭上一调用；后续必须等待新用户输入或工具结果。
    pub fn note_call_completed(&mut self) {
        self.current_call_started_at = self.pending_call_started_at.take();
        self.first_visible_output_at = None;
        self.first_reasoning_output_at = None;
        self.last_output_at = None;
    }

    pub fn ensure_turn(&mut self, at: DateTime<Utc>) -> Id {
        if let Some(t) = self.current_turn.clone() {
            return t;
        }
        self.turn_seq += 1;
        let turn = Turn {
            id: Id::new(),
            session_id: self.session.id.clone(),
            source_turn_id: None,
            sequence: self.turn_seq,
            role: "assistant".into(),
            started_at: at,
            ended_at: None,
            provider_raw: None,
            provider_normalized: None,
            model_raw: None,
            model_normalized: None,
            finish_reason: None,
            usage_source: UsageSource::Missing,
            usage_granularity: UsageGranularity::Turn,
            usage_confidence: None,
            created_at: Utc::now(),
        };
        let id = turn.id.clone();
        self.turns.push(turn);
        self.current_turn = Some(id.clone());
        id
    }

    pub fn add_message(
        &mut self,
        turn_id: Id,
        role: &str,
        content_type: &str,
        content: Option<String>,
        at: DateTime<Utc>,
    ) {
        // Codex 不提供标题，从首条真实用户消息截取作为标题。
        if self.session.title.is_none()
            && role == "user"
            && matches!(content_type, "input_text" | "text")
        {
            if let Some(text) = &content {
                let clean = text.trim();
                if !looks_like_system_content(clean) {
                    let cut = clean
                        .char_indices()
                        .nth(TITLE_MAX_CHARS)
                        .map(|(i, _)| i)
                        .unwrap_or(clean.len());
                    self.session.title = Some(clean[..cut].to_string());
                }
            }
        }
        self.message_seq += 1;
        let (content_length, utf8_bytes, content_hash) = match &content {
            Some(c) => {
                let bytes = c.len() as i64;
                (
                    c.chars().count() as i64,
                    bytes,
                    Some(metria_core::privacy::hash_path(c)),
                )
            }
            None => (0, 0, None),
        };
        if let Some(c) = &content {
            if self.running_bytes < RUNNING_TEXT_CAP {
                let room = RUNNING_TEXT_CAP - self.running_bytes;
                let add = c.len().min(room);
                // 在 UTF-8 字符边界截断，避免越过 char 边界 panic
                let cut = c
                    .char_indices()
                    .filter_map(|(i, ch)| (i + ch.len_utf8() <= add).then_some(i + ch.len_utf8()))
                    .next_back()
                    .unwrap_or(0);
                self.running_text.push_str(&c[..cut]);
                self.running_bytes += cut;
            }
        }
        self.session.message_count += 1;
        self.messages.push(Message {
            id: Id::new(),
            turn_id: Some(turn_id),
            session_id: self.session.id.clone(),
            source_message_id: None,
            sequence: self.message_seq,
            role: role.to_string(),
            content_type: content_type.to_string(),
            content,
            content_hash,
            content_length,
            utf8_bytes,
            created_at: at,
            redacted: false,
        });
        self.last_activity = Some(at);
    }

    /// 依据 token_count 记录一次模型调用（重复 usage 去重）。
    #[allow(clippy::too_many_arguments)]
    pub fn add_call(
        &mut self,
        turn_id: Id,
        at: DateTime<Utc>,
        input: Option<i64>,
        output: Option<i64>,
        cache_read: Option<i64>,
        cache_write: Option<i64>,
        reasoning: Option<i64>,
        model: Option<&str>,
        response_text: Option<String>,
    ) {
        // Codex 的 input_tokens 已包含 cached/cache_write，归一化为非缓存输入；
        // 否则总 Token、缓存命中率与费用都会把缓存重复计入输入。
        let input = fresh_input(input, cache_read, cache_write);
        // Codex 的 output_tokens 已包含 reasoning_output_tokens，归一化为不含推理的
        // 生成 Token；否则总 Token 与费用会把推理重复计入（推理亦单独计价）。
        let output = fresh_output(output, reasoning);
        let key = (input, output, cache_read, cache_write, reasoning);
        if self.last_usage_key == Some(key) {
            return; // 同一请求的重复 token_count
        }
        self.last_usage_key = Some(key);

        let observed_start = self.current_call_started_at;
        let (first_response_at, timing_source) =
            if observed_start.is_some() {
                if let Some(first) = self.first_visible_output_at.filter(|first| {
                    observed_start.is_some_and(|start| start <= *first) && *first <= at
                }) {
                    (Some(first), "codex_event_timestamps")
                } else if let Some(first) = self.first_reasoning_output_at.filter(|first| {
                    observed_start.is_some_and(|start| start <= *first) && *first <= at
                }) {
                    (Some(first), "codex_reasoning_event_timestamps")
                } else {
                    (None, "codex_event_timestamps")
                }
            } else {
                (None, "codex_event_timestamps")
            };
        let started_at = observed_start.unwrap_or(at);
        let duration_ms = observed_start
            .filter(|start| *start <= at)
            .map(|start| (at - start).num_milliseconds());
        // 末输出只取调用区间内最后一个可见/reasoning 输出事件，不含其后的工具执行时间。
        let last_output_at = self
            .last_output_at
            .filter(|last| observed_start.is_some_and(|start| start <= *last) && *last <= at);

        // 优先显式模型，否则回退到 turn_context 记录的本会话模型
        let model_raw = model
            .map(|s| s.to_string())
            .or_else(|| self.current_model_raw.clone());
        let model_norm = self.current_model_normalized.clone();
        let call = ModelCall {
            id: Id::new(),
            source_call_id: Some(format!(
                "codex:{}:{}",
                self.session.source_session_id,
                at.timestamp_millis()
            )),
            node_id: self.ctx.node_id.clone(),
            collector_id: self.ctx.collector_id.clone(),
            client_id: self.ctx.client_id.clone(),
            source_id: self.ctx.source_id.clone(),
            project_id: None,
            session_id: self.session.id.clone(),
            turn_id: Some(turn_id.clone()),
            provider_raw: None,
            provider_normalized: None,
            model_raw: model_raw.clone(),
            model_normalized: model_norm,
            started_at,
            first_byte_at: None,
            first_token_at: None,
            first_response_at,
            last_output_at,
            completed_at: Some(at),
            duration_ms,
            first_byte_latency_ms: None,
            ttft_ms: None,
            generation_duration_ms: None,
            output_tokens_per_second_milli: None,
            inter_token_latency_avg_ms: None,
            inter_token_latency_p95_ms: None,
            stall_count: None,
            stall_duration_ms: None,
            timing_source: Some(timing_source.into()),
            timing_quality: Some("observed".into()),
            observability_source: None,
            observability_quality: None,
            status: "success".into(),
            status_code: Some(200),
            streaming: true,
            stream_completed: Some(true),
            client_aborted: false,
            retry_count: 0,
            call_granularity: CallGranularity::Call,
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: cache_read,
            cache_write_tokens: cache_write,
            reasoning_tokens: reasoning,
            reported_cost_micro_usd: None,
            calculated_cost_micro_usd: None,
            estimated_cost_micro_usd: None,
            endpoint: None,
            finish_reason: None,
            error_kind: None,
            rate_limited: None,
            observed_request_payload_bytes: None,
            observed_response_payload_bytes: None,
            observed_request_wire_bytes: None,
            observed_response_wire_bytes: None,
            usage_event_id: None,
            traffic_estimate_id: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };

        if self.session.primary_model_raw.is_none() {
            self.session.primary_model_raw = model_raw.clone();
            self.session.primary_model_normalized = call.model_normalized.clone();
        }

        let usage_event = UsageEvent {
            schema_version: 1,
            event_id: metria_core::model::EventId::from_content("placeholder"),
            node_id: self.ctx.node_id.clone(),
            collector_id: self.ctx.collector_id.as_str().to_string(),
            source_id: self.ctx.source_id.as_str().to_string(),
            client_id: self.ctx.client_id.clone(),
            adapter_id: "codex".into(),
            adapter_version: metria_adapter_api::VERSION.into(),
            session_id: Some(self.session.source_session_id.clone()),
            turn_id: Some(turn_id.as_str().to_string()),
            model_call_id: Some(call.id.as_str().to_string()),
            timestamp: at,
            provider_raw: self.session.provider_raw.clone(),
            provider_normalized: self.session.provider_normalized.clone(),
            model_raw: call.model_raw.clone(),
            model_normalized: call.model_normalized.clone(),
            usage: metria_core::model::Usage {
                input,
                output,
                cache_read,
                cache_write,
                reasoning,
            },
            cost: Default::default(),
            quality: metria_core::model::Quality {
                usage_source: "reported".into(),
                granularity: UsageGranularity::Call,
                confidence: Some(1.0),
            },
        };
        let usage_event = match usage_event.finalize() {
            Ok(e) => e,
            Err(e) => {
                self.warnings.push(format!("usage 事件校验失败: {e}"));
                return;
            }
        };

        let request_text = self.running_text.clone();
        let est_input = EstimateInput {
            client: &self.ctx.client_id,
            provider: self.session.provider_raw.as_deref(),
            model: call.model_raw.as_deref(),
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: cache_read,
            cache_write_tokens: cache_write,
            reasoning_tokens: reasoning,
            streaming: true,
            request_text: if request_text.is_empty() {
                None
            } else {
                Some(&request_text)
            },
            response_text: response_text.as_deref(),
            request_reconstruction_quality: metria_core::model::ReconstructionQuality::Partial,
            response_reconstruction_quality: metria_core::model::ReconstructionQuality::Partial,
            context_transport_mode: self.context_transport_mode,
            cache_transport_behavior: self.cache_transport_behavior,
        };

        let out = estimate(&est_input).unwrap_or_else(|e| {
            self.warnings.push(format!("流量估算失败: {e}"));
            metria_traffic::EstimateOutput {
                request_payload_bytes: None,
                response_payload_bytes: None,
                estimated_request_wire_bytes: None,
                estimated_response_wire_bytes: None,
                estimated_total_wire_bytes: None,
                lower_bound_bytes: None,
                upper_bound_bytes: None,
                estimation_source: metria_core::model::EstimationSource::Unavailable,
                confidence: None,
                notes: vec![],
            }
        });

        let traffic = TrafficEstimate {
            id: Id::new(),
            model_call_id: call.id.clone(),
            node_id: self.ctx.node_id.clone(),
            client_id: self.ctx.client_id.clone(),
            session_id: Some(self.session.id.clone()),
            turn_id: Some(turn_id),
            provider: self.session.provider_raw.clone(),
            model: call.model_raw.clone(),
            request_payload_bytes: out.request_payload_bytes,
            response_payload_bytes: out.response_payload_bytes,
            estimated_request_http_bytes: out.estimated_request_wire_bytes,
            estimated_response_http_bytes: out.estimated_response_wire_bytes,
            estimated_request_wire_bytes: out.estimated_request_wire_bytes,
            estimated_response_wire_bytes: out.estimated_response_wire_bytes,
            estimated_total_wire_bytes: out.estimated_total_wire_bytes,
            lower_bound_bytes: out.lower_bound_bytes,
            upper_bound_bytes: out.upper_bound_bytes,
            estimation_source: out.estimation_source,
            context_transport_mode: self.context_transport_mode,
            cache_transport_behavior: self.cache_transport_behavior,
            request_reconstruction_quality: metria_core::model::ReconstructionQuality::Partial,
            response_reconstruction_quality: metria_core::model::ReconstructionQuality::Partial,
            profile_id: None,
            profile_version: None,
            confidence: out.confidence,
            calculated_at: Utc::now(),
            created_at: Utc::now(),
        };

        let traffic_id = traffic.id.clone();
        let usage_event_id = usage_event.event_id.as_str().to_string();
        let mut c = call;
        c.usage_event_id = Some(usage_event_id);
        c.traffic_estimate_id = Some(traffic_id);

        self.session.model_call_count += 1;
        self.session.input_tokens = sum_opt(self.session.input_tokens, input);
        self.session.output_tokens = sum_opt(self.session.output_tokens, output);
        self.session.cache_read_tokens = sum_opt(self.session.cache_read_tokens, cache_read);
        self.session.cache_write_tokens = sum_opt(self.session.cache_write_tokens, cache_write);
        self.session.reasoning_tokens = sum_opt(self.session.reasoning_tokens, reasoning);
        self.session.estimated_request_bytes = sum_opt(
            self.session.estimated_request_bytes,
            out.estimated_request_wire_bytes,
        );
        self.session.estimated_response_bytes = sum_opt(
            self.session.estimated_response_bytes,
            out.estimated_response_wire_bytes,
        );
        self.session.estimated_total_bytes = sum_opt(
            self.session.estimated_total_bytes,
            out.estimated_total_wire_bytes,
        );
        self.session.traffic_confidence = Some(
            self.session
                .traffic_confidence
                .unwrap_or(0.0)
                .max(out.confidence.unwrap_or(0.0)),
        );
        self.session.content_available = true;

        self.usage.push(usage_event);
        self.calls.push(c);
        self.traffic.push(traffic);
        self.last_activity = Some(at);
        self.note_call_completed();
    }

    /// 将解析后的额度窗口转成不可变快照，并生成稳定状态事件 ID。
    pub fn add_quota_snapshot(
        &mut self,
        window: &crate::entry::ParsedQuotaWindow,
        observed_at: DateTime<Utc>,
    ) -> Result<(), String> {
        let account_key = self
            .account_key
            .clone()
            .ok_or_else(|| "缺少账号作用域，无法生成额度快照".to_string())?;
        let snapshot = QuotaSnapshot {
            schema_version: QUOTA_SCHEMA_VERSION,
            event_id: EventId::from_content("pending"),
            client_id: self.ctx.client_id.clone(),
            account_key,
            node_id: self.ctx.node_id.clone(),
            source_id: self.ctx.source_id.as_str().to_string(),
            limit_id: window.limit_id.clone(),
            plan_type: window.plan_type.clone(),
            window_minutes: window.window_minutes,
            used_percent_bp: window.used_percent_bp,
            resets_at: window.resets_at,
            observed_at,
        }
        .finalize()
        .map_err(|e| format!("quota 事件校验失败: {e}"))?;
        self.quota.push(snapshot);
        Ok(())
    }

    pub fn add_tool_use(
        &mut self,
        call_id: String,
        name: String,
        input_len: i64,
        at: DateTime<Utc>,
    ) {
        let tool = ToolEvent {
            id: Id::new(),
            session_id: self.session.id.clone(),
            model_call_id: None,
            turn_id: None,
            source_tool_id: Some(call_id.clone()),
            name: name.clone(),
            tool_type: name,
            status: "running".into(),
            input_content_hash: None,
            output_content_hash: None,
            input_length: input_len,
            output_length: 0,
            started_at: at,
            completed_at: None,
            duration_ms: None,
            error: None,
            created_at: Utc::now(),
        };
        let idx = self.tools.len();
        self.tools.push(tool);
        self.session.tool_call_count += 1;
        self.tool_map.insert(call_id, idx);
    }

    pub fn complete_tool_result(
        &mut self,
        call_id: &str,
        is_error: bool,
        output_len: i64,
        at: DateTime<Utc>,
    ) {
        if let Some(idx) = self.tool_map.get(call_id).copied() {
            if let Some(tool) = self.tools.get_mut(idx) {
                tool.completed_at = Some(at);
                tool.status = if is_error { "error" } else { "success" }.into();
                tool.error = if is_error {
                    Some("tool 返回错误".into())
                } else {
                    None
                };
                tool.output_length = output_len;
            }
        }
    }

    /// 结束构建。
    #[allow(clippy::type_complexity)]
    pub fn finish(
        mut self,
    ) -> (
        Session,
        Vec<Turn>,
        Vec<Message>,
        Vec<ModelCall>,
        Vec<UsageEvent>,
        Vec<ToolEvent>,
        Vec<SubagentRelation>,
        Vec<TrafficEstimate>,
        Vec<QuotaSnapshot>,
    ) {
        self.session.ended_at = self.last_activity;
        if self.session.model_call_count > 0 {
            self.session.status = SessionStatus::Ended;
        }
        for t in &mut self.turns {
            if t.ended_at.is_none() {
                t.ended_at = self.last_activity;
            }
        }
        (
            self.session,
            self.turns,
            self.messages,
            self.calls,
            self.usage,
            self.tools,
            self.subagents,
            self.traffic,
            self.quota,
        )
    }
}

fn sum_opt(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x + y),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

/// 解析事件时间。
pub fn entry_time(ts: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// 构建 JSONL 游标。
/// 构建 JSONL 游标（`adapter_state` 为适配器私有的解析上下文快照）。
pub fn jsonl_cursor(
    path_hash: metria_core::model::ContentHash,
    inode: i64,
    size: i64,
    mtime: i64,
    offset: i64,
    adapter_state: Option<serde_json::Value>,
) -> metria_core::model::SourceCursor {
    use metria_core::model::JsonlCursor;
    metria_core::model::SourceCursor::Jsonl(JsonlCursor {
        canonical_path_hash: path_hash,
        file_identity: format!("inode:{inode}"),
        inode,
        size,
        mtime,
        byte_offset: offset,
        last_event_hash: None,
        last_scan_at: Some(Utc::now()),
        adapter_state,
    })
}

#[cfg(test)]
mod fresh_input_tests {
    use super::fresh_input;

    #[test]
    fn subtracts_cached_and_cache_write_from_input() {
        assert_eq!(
            fresh_input(Some(34200), Some(21000), Some(1500)),
            Some(11700)
        );
        assert_eq!(fresh_input(Some(5000), Some(100), Some(0)), Some(4900));
    }

    #[test]
    fn clamps_to_zero_and_keeps_missing_input_null() {
        assert_eq!(fresh_input(Some(100), Some(500), Some(0)), Some(0));
        assert_eq!(fresh_input(None, Some(100), Some(0)), None);
    }
}

#[cfg(test)]
mod fresh_output_tests {
    use super::fresh_output;

    #[test]
    fn subtracts_reasoning_from_output() {
        assert_eq!(fresh_output(Some(370), Some(107)), Some(263));
        assert_eq!(fresh_output(Some(820), Some(260)), Some(560));
    }

    #[test]
    fn clamps_to_zero_and_keeps_missing_output_null() {
        assert_eq!(fresh_output(Some(100), Some(500)), Some(0));
        assert_eq!(fresh_output(Some(100), None), Some(100));
        assert_eq!(fresh_output(Some(100), Some(0)), Some(100));
        assert_eq!(fresh_output(None, Some(100)), None);
    }
}
