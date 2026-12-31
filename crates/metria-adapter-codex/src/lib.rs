//! metria-adapter-codex: Codex Sessions/Rollout Adapter。
#![warn(missing_debug_implementations, rust_2018_idioms)]

pub mod build;
pub mod entry;

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use metria_adapter_api::types::{
    discover, AdapterCapabilities, DiscoveredSource, DiscoveryContext, ScanBatch, SourceAdapter,
    SourceHealth, TrafficCapabilities,
};
use metria_adapter_api::{pseudo_id, scan_jsonl_file, AdapterError, ScanTolerance};
use metria_core::model::{
    CacheTransportBehavior, ContextTransportMode, ReconstructionQuality, SourceStatus,
};

use build::{entry_time, jsonl_cursor, BuildCtx, SessionBuilder, SessionSnapshot};
use entry::{
    model_name_from, parse_subscription_quota, MessagePayload, RawEvent, ReasoningPayload,
    SessionMeta, TokenCountInfo, ToolCallOutputPayload, ToolCallPayload, TurnContextPayload,
    UserMessagePayload,
};

/// 单行上限。
const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// 从游标前恢复模型上下文时的初始回看窗口。
const CONTEXT_LOOKBACK_BYTES: u64 = 1024 * 1024;

/// 单来源单轮读取字节预算：积压大文件跨轮续扫，避免一次读入过多内存。
const SCAN_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Codex Adapter。
#[derive(Debug, Default, Clone)]
pub struct CodexAdapter;

impl SourceAdapter for CodexAdapter {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn display_name(&self) -> &'static str {
        "Codex"
    }

    fn version(&self) -> &'static str {
        env!("CARGO_PKG_VERSION")
    }

    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            session_usage: true,
            call_usage: true,
            turn_usage: true,
            message_usage: true,
            message_content: true,
            tool_calls: true,
            tool_results: true,
            subagents: false,
            project_path: true,
            reported_cost: false,
            model_switching: false,
            reasoning_tokens: true,
            cache_tokens: true,
            request_reconstruction: false,
            response_reconstruction: true,
            context_transport_detection: true,
        }
    }

    fn discover(&self, context: &DiscoveryContext) -> Result<Vec<DiscoveredSource>, AdapterError> {
        let mut out = Vec::new();
        for root in &context.root_paths {
            let sessions = root.join("sessions");
            if sessions.is_dir() {
                collect_rollouts(&sessions, &mut out)?;
            }
            // 兼容扁平夹具布局：根目录下的 *.jsonl（跳过 history.jsonl）
            collect_root_jsonl(root, &mut out)?;
        }
        Ok(out)
    }

    fn scan(
        &self,
        source: &DiscoveredSource,
        cursor: Option<&metria_core::model::SourceCursor>,
        identity: &metria_adapter_api::ScanIdentity,
    ) -> Result<ScanBatch, AdapterError> {
        let path = &source.canonical_path;
        let meta = fs::metadata(path)?;
        let inode = meta_file_inode(&meta);
        let size = meta.len() as i64;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        let cursor_jsonl = match cursor {
            Some(metria_core::model::SourceCursor::Jsonl(c)) => Some(c),
            _ => None,
        };

        // 未变化：不打开文件、不解析，仅回推游标（含新 last_scan_at）维持来源新鲜度。
        if let Some(c) = cursor_jsonl {
            if c.inode == inode && c.size == size && c.byte_offset >= size {
                return Ok(ScanBatch {
                    next_cursor: Some(jsonl_cursor(
                        source.path_hash.clone(),
                        inode,
                        size,
                        mtime,
                        c.byte_offset,
                        c.adapter_state.clone(),
                    )),
                    ..ScanBatch::default()
                });
            }
        }

        // 轮转/截断（inode 变化或文件变短）时从头重扫，否则从游标继续。
        let offset = match cursor_jsonl {
            Some(c) if c.inode == inode && size >= c.byte_offset => c.byte_offset.max(0) as u64,
            _ => 0,
        };

        let ctx = BuildCtx {
            node_id: identity.node_id.clone(),
            collector_id: pseudo_id(&identity.collector_id),
            source_id: pseudo_id(source.path_hash.as_str()),
            client_id: "codex".into(),
        };

        let mut tolerance = ScanTolerance::default();
        let mut state = ScanState::new();
        let mut entry_warnings: Vec<String> = Vec::new();

        // 解析上下文：优先使用游标快照（跨轮/重启零回溯读），缺失或身份不符时回退有界回溯。
        let snapshot = match cursor_jsonl {
            Some(c) if offset > 0 && c.inode == inode && c.byte_offset as u64 == offset => c
                .adapter_state
                .as_ref()
                .and_then(|value| serde_json::from_value::<SessionSnapshot>(value.clone()).ok()),
            _ => None,
        };
        match &snapshot {
            Some(snap) => {
                let builder = state.builder(&ctx, &snap.source_session_id, snap.started_at);
                builder.apply_session_snapshot(snap);
                // 旧版游标没有账号哈希：只在文件已有新字节时做一次有界文件头恢复。
                if !snap.account_checked && offset > 0 {
                    restore_account_from_header(path, &ctx, &mut state, &mut entry_warnings)?;
                }
            }
            None => {
                bootstrap_incremental_context(path, offset, &mut state, &ctx, &mut entry_warnings)?
            }
        }

        let new_offset = scan_jsonl_file(
            path,
            offset,
            MAX_LINE_BYTES,
            SCAN_MAX_BYTES,
            |value| {
                let event: RawEvent = match serde_json::from_value(value.clone()) {
                    Ok(e) => e,
                    Err(e) => {
                        entry_warnings.push(format!("记录解析失败: {e}"));
                        return Ok(());
                    }
                };
                if let Err(e) = process_event(&mut state, &ctx, &event) {
                    entry_warnings.push(e);
                }
                Ok(())
            },
            &mut tolerance,
        )?;
        tolerance.warnings.extend(entry_warnings);

        // 捕获本轮结束时的解析上下文，随游标持久化供下一轮/重启直接恢复。
        let adapter_state = state
            .current
            .as_ref()
            .and_then(|sid| state.builders.get(sid))
            .and_then(|builder| serde_json::to_value(builder.session_snapshot()).ok());

        let mut batches = ScanBatch::default();
        for (_, b) in state.builders {
            let (mut s, turns, messages, mut calls, usage, tools, subagents, _traffic, quota) =
                b.finish();
            s.estimated_request_bytes = None;
            s.estimated_response_bytes = None;
            s.estimated_total_bytes = None;
            s.traffic_confidence = None;
            for call in &mut calls {
                call.traffic_estimate_id = None;
            }
            batches.sessions.push(s);
            batches.turns.extend(turns);
            batches.messages.extend(messages);
            batches.model_calls.extend(calls);
            batches.usage_events.extend(usage);
            batches.quota_snapshots.extend(quota);
            batches.tool_events.extend(tools);
            batches.subagent_relations.extend(subagents);
        }
        batches.warnings = tolerance.warnings;
        batches.next_cursor = Some(jsonl_cursor(
            source.path_hash.clone(),
            inode,
            size,
            mtime,
            new_offset as i64,
            adapter_state,
        ));

        Ok(batches)
    }

    fn health(&self, source: &DiscoveredSource) -> Result<SourceHealth, AdapterError> {
        let path = &source.canonical_path;
        if !path.exists() {
            return Ok(SourceHealth {
                ok: false,
                status: SourceStatus::Missing,
                message: Some("文件不存在".into()),
                last_error: None,
            });
        }
        match fs::metadata(path) {
            Ok(m) if m.is_file() => Ok(SourceHealth {
                ok: true,
                status: SourceStatus::Active,
                message: None,
                last_error: None,
            }),
            Ok(_) => Ok(SourceHealth {
                ok: false,
                status: SourceStatus::Error,
                message: Some("不是普通文件".into()),
                last_error: None,
            }),
            Err(e) => Ok(SourceHealth {
                ok: false,
                status: SourceStatus::Error,
                message: Some(format!("不可读: {e}")),
                last_error: Some(e.to_string()),
            }),
        }
    }

    fn traffic_capabilities(&self, _source: &DiscoveredSource) -> TrafficCapabilities {
        TrafficCapabilities {
            context_transport_mode: ContextTransportMode::FullContext,
            cache_transport_behavior: CacheTransportBehavior::FullContentSent,
            request_reconstruction_quality: ReconstructionQuality::Partial,
            response_reconstruction_quality: ReconstructionQuality::Complete,
        }
    }
}

/// 仅用于升级前游标：从 rollout 首行有界读取 `session_meta`，恢复账号哈希。
fn restore_account_from_header(
    path: &Path,
    ctx: &BuildCtx,
    state: &mut ScanState,
    warnings: &mut Vec<String>,
) -> Result<(), AdapterError> {
    const HEADER_READ_LIMIT: u64 = 1024 * 1024;
    let file = File::open(path).map_err(|e| AdapterError::NotReadable {
        path: path.display().to_string(),
        source: e,
    })?;
    let mut reader = BufReader::new(file.take(HEADER_READ_LIMIT));
    let mut buf = Vec::with_capacity(16 * 1024);
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 || !buf.ends_with(b"\n") {
            break;
        }
        let Some(event) = parse_bootstrap_event(path, &buf, warnings) else {
            continue;
        };
        if event.event_type != "session_meta" {
            continue;
        }
        match serde_json::from_value::<SessionMeta>(
            event.payload.unwrap_or_else(|| serde_json::json!({})),
        ) {
            Ok(meta) => {
                if let Some(sid) = state.current.clone() {
                    state
                        .builder(ctx, &sid, utc_now())
                        .set_account(meta.creator_account_id.as_deref());
                }
            }
            Err(e) => warnings.push(format!("账号恢复时 session_meta 解析失败: {e}")),
        }
        return Ok(());
    }
    warnings.push(format!(
        "{}: 增量游标缺少账号快照且未在文件头找到 session_meta",
        path.display()
    ));
    Ok(())
}

/// 增量游标通常已经越过 `session_meta` 和最近的 `turn_context`。在读取新增尾部前，
/// 仅恢复解析所需的会话与模型状态，不重新生成已经消费过的业务事件。
fn bootstrap_incremental_context(
    path: &Path,
    offset: u64,
    state: &mut ScanState,
    ctx: &BuildCtx,
    warnings: &mut Vec<String>,
) -> Result<(), AdapterError> {
    if offset == 0 {
        return Ok(());
    }

    let file = File::open(path).map_err(|e| AdapterError::NotReadable {
        path: path.display().to_string(),
        source: e,
    })?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::with_capacity(16 * 1024);
    let mut found_session = false;

    // rollout 的 session_meta 位于文件头。只读到第一条有效 session_meta 即停止。
    while reader.stream_position()? < offset {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 || !buf.ends_with(b"\n") {
            break;
        }
        if let Some(event) = parse_bootstrap_event(path, &buf, warnings) {
            if event.event_type == "session_meta" {
                if let Err(e) = process_event(state, ctx, &event) {
                    warnings.push(e);
                }
                found_session = state.current.is_some();
                break;
            }
        }
    }

    if !found_session {
        warnings.push(format!(
            "{}: 增量扫描未找到 session_meta，尾部事件将保持未关联",
            path.display()
        ));
        return Ok(());
    }

    // 从游标前恢复最新 turn_context。窗口从行中间开始时先丢弃残行。
    // 窗口内若无 turn_context，向前扩展窗口继续回溯，直到找到该会话的
    // turn_context（长会话尾部可能超过初始 1MiB 窗口）或到达文件头。
    let mut lookback = CONTEXT_LOOKBACK_BYTES;
    loop {
        let start = offset.saturating_sub(lookback);
        reader.seek(SeekFrom::Start(start))?;
        if start > 0 {
            buf.clear();
            let _ = reader.read_until(b'\n', &mut buf)?;
        }
        let mut found_turn = false;
        while reader.stream_position()? < offset {
            let line_start = reader.stream_position()?;
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf)?;
            if n == 0 || !buf.ends_with(b"\n") || line_start + n as u64 > offset {
                break;
            }
            if let Some(event) = parse_bootstrap_event(path, &buf, warnings) {
                if event.event_type == "turn_context" {
                    found_turn = true;
                    if let Err(e) = process_event(state, ctx, &event) {
                        warnings.push(e);
                    }
                }
            }
        }
        if found_turn || start == 0 {
            break;
        }
        // 窗口内无 turn_context：扩大到整个已读区间继续回溯。
        lookback = offset;
    }

    // 同样恢复尚未结束调用的时间边界，但只更新构建器状态，不重复生成业务事件。
    let mut lookback = CONTEXT_LOOKBACK_BYTES;
    loop {
        let start = offset.saturating_sub(lookback);
        reader.seek(SeekFrom::Start(start))?;
        if start > 0 {
            buf.clear();
            let _ = reader.read_until(b'\n', &mut buf)?;
        }
        let mut events = Vec::new();
        let mut found_boundary = false;
        while reader.stream_position()? < offset {
            let line_start = reader.stream_position()?;
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf)?;
            if n == 0 || !buf.ends_with(b"\n") || line_start + n as u64 > offset {
                break;
            }
            if let Some(event) = parse_bootstrap_event(path, &buf, warnings) {
                found_boundary |= is_timing_boundary(&event);
                events.push(event);
            }
        }
        if found_boundary || start == 0 {
            if let Some(sid) = state.current.clone() {
                for event in events {
                    restore_timing_event(state.builder(ctx, &sid, utc_now()), &event);
                }
            }
            break;
        }
        lookback = offset;
    }
    Ok(())
}

fn is_timing_boundary(event: &RawEvent) -> bool {
    let kind = event
        .payload
        .as_ref()
        .and_then(|payload| payload.get("type"))
        .and_then(|kind| kind.as_str());
    matches!(
        (event.event_type.as_str(), kind),
        (
            "event_msg",
            Some("user_message" | "token_count" | "task_started" | "item_completed")
        ) | (
            "response_item",
            Some("custom_tool_call_output" | "function_call_output")
        )
    )
}

fn restore_timing_event(builder: &mut SessionBuilder, event: &RawEvent) {
    let Some(at) = event.timestamp.as_deref().and_then(entry_time) else {
        return;
    };
    let payload = event.payload.as_ref();
    let kind = payload
        .and_then(|payload| payload.get("type"))
        .and_then(|kind| kind.as_str());
    match (event.event_type.as_str(), kind) {
        ("event_msg", Some("user_message" | "task_started")) => builder.restore_call_start(at),
        ("event_msg", Some("token_count")) => builder.note_call_completed(),
        ("event_msg", Some("item_completed")) => {
            match payload
                .and_then(|payload| payload.get("item"))
                .and_then(|item| item.get("type"))
                .and_then(|kind| kind.as_str())
            {
                Some("AgentMessage") => builder.note_visible_output(at),
                Some("Reasoning") => builder.note_reasoning_output(at),
                Some("UserMessage") => builder.restore_call_start(at),
                _ => builder.note_tool_result_input(at),
            }
        }
        ("event_msg", Some("agent_message"))
            if payload
                .and_then(|payload| payload.get("message"))
                .and_then(|message| message.as_str())
                .is_some_and(|message| !message.is_empty()) =>
        {
            builder.note_visible_output(at)
        }
        ("response_item", Some("reasoning")) => builder.note_reasoning_output(at),
        ("response_item", Some("message")) => {
            if payload.is_some_and(|payload| {
                payload.get("role").and_then(|role| role.as_str()) == Some("assistant")
                    && payload
                        .get("content")
                        .and_then(|content| content.as_array())
                        .is_some_and(|items| {
                            items.iter().any(|item| {
                                item.get("text")
                                    .and_then(|text| text.as_str())
                                    .is_some_and(|text| !text.is_empty())
                            })
                        })
            }) {
                builder.note_visible_output(at);
            }
        }
        ("response_item", Some("custom_tool_call_output" | "function_call_output")) => {
            builder.note_tool_result_input(at)
        }
        _ => {}
    }
}

fn parse_bootstrap_event(
    path: &Path,
    line_with_newline: &[u8],
    warnings: &mut Vec<String>,
) -> Option<RawEvent> {
    let mut line = &line_with_newline[..line_with_newline.len().saturating_sub(1)];
    if line.ends_with(b"\r") {
        line = &line[..line.len() - 1];
    }
    if line.is_empty() || line.len() > MAX_LINE_BYTES {
        return None;
    }
    match serde_json::from_slice(line) {
        Ok(event) => Some(event),
        Err(e) => {
            warnings.push(format!(
                "{}: 上下文恢复时 JSON 解析失败: {e}",
                path.display()
            ));
            None
        }
    }
}

/// 扫描状态：一个 rollout 文件对应一个会话，session_meta 后事件路由到当前会话。
#[derive(Debug, Default)]
struct ScanState {
    builders: HashMap<String, SessionBuilder>,
    current: Option<String>,
}

impl ScanState {
    fn new() -> Self {
        Self::default()
    }

    fn builder<'a>(
        &'a mut self,
        ctx: &BuildCtx,
        sid: &str,
        at: chrono::DateTime<chrono::Utc>,
    ) -> &'a mut SessionBuilder {
        self.current = Some(sid.to_string());
        self.builders
            .entry(sid.to_string())
            .or_insert_with(|| SessionBuilder::new(ctx.clone(), sid.to_string(), at))
    }
}

fn process_event(state: &mut ScanState, ctx: &BuildCtx, event: &RawEvent) -> Result<(), String> {
    if event.event_type == "session_meta" {
        let meta: SessionMeta =
            serde_json::from_value(event.payload.clone().unwrap_or(serde_json::json!({})))
                .map_err(|e| format!("session_meta 解析失败: {e}"))?;
        let Some(sid) = meta.session_id.clone() else {
            return Ok(());
        };
        let at = meta
            .timestamp
            .as_deref()
            .and_then(entry_time)
            .or_else(|| event.timestamp.as_deref().and_then(entry_time))
            .unwrap_or_else(utc_now);
        let builder = state.builder(ctx, &sid, at);
        builder.set_meta(
            meta.cwd.as_deref(),
            meta.cli_version.as_deref(),
            meta.model_provider.as_deref(),
        );
        builder.set_account(meta.creator_account_id.as_deref());
        return Ok(());
    }

    let Some(sid) = state.current.clone() else {
        return Ok(()); // 尚无会话上下文（如未解析到 session_meta）
    };
    let at = event
        .timestamp
        .as_deref()
        .and_then(entry_time)
        .unwrap_or_else(utc_now);
    let builder = state.builder(ctx, &sid, at);

    // 检测 previous_response_id / response_id → stateful reference
    if event_payload_has_ref(event) {
        builder.mark_stateful_reference();
    }

    match event.event_type.as_str() {
        "event_msg" => process_event_msg(builder, event, at),
        "response_item" => process_response_item(builder, event, at),
        "turn_context" => process_turn_context(builder, event),
        _ => Ok(()),
    }
}

/// turn_context：记录当前回合使用的模型（Codex 模型名来自该事件）。
fn process_turn_context(builder: &mut SessionBuilder, event: &RawEvent) -> Result<(), String> {
    let payload = event.payload.clone().unwrap_or(serde_json::json!({}));
    let p: TurnContextPayload =
        serde_json::from_value(payload).map_err(|e| format!("turn_context 解析失败: {e}"))?;
    builder.set_model(model_name_from(&p.model).as_deref());
    Ok(())
}

fn process_event_msg(
    builder: &mut SessionBuilder,
    event: &RawEvent,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<(), String> {
    let payload = event.payload.clone().unwrap_or(serde_json::json!({}));
    let ptype = payload.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match ptype {
        "task_started" => {
            // 新 rollout 以 task_started 开启回合；turn_id 变化才开新回合。
            let turn_id = payload.get("turn_id").and_then(|v| v.as_str());
            builder.note_source_turn(turn_id, at);
        }
        "user_message" => {
            let p: UserMessagePayload = serde_json::from_value(payload)
                .map_err(|e| format!("user_message 解析失败: {e}"))?;
            if builder.source_turn_id().is_none() {
                // 旧格式没有 task_started：用户消息即回合起点。
                let turn = builder.new_turn(at);
                if let Some(text) = p.message {
                    builder.add_message(turn, "user", "text", Some(text), at);
                }
            } else {
                // 新格式回合已由 task_started 开启：用户消息只精化调用起点。
                builder.refine_call_start(at);
            }
        }
        "item_completed" => {
            // 新 rollout 的条目完成事件；UserMessage 精化起点、输出条目记首/末输出、
            // 其余（命令执行、文件变更、MCP 调用等）作为下一次调用的工具输入边界。
            let item_type = payload
                .get("item")
                .and_then(|item| item.get("type"))
                .and_then(|kind| kind.as_str())
                .unwrap_or("");
            match item_type {
                "UserMessage" => builder.refine_call_start(at),
                "AgentMessage" => builder.note_visible_output(at),
                "Reasoning" => builder.note_reasoning_output(at),
                _ => builder.note_tool_result_input(at),
            }
        }
        "agent_message" => {
            // 注释性消息，记录为 assistant 消息
            let text = payload
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("")
                .to_string();
            if !text.is_empty() {
                let turn = builder.ensure_turn(at);
                builder.note_visible_output(at);
                builder.add_message(turn, "assistant", "text", Some(text), at);
            }
        }
        "token_count" => {
            let mut token_warnings = Vec::new();
            if let Some(raw_rate_limits) = payload.get("rate_limits").filter(|v| !v.is_null()) {
                let (windows, mut quota_warnings) = parse_subscription_quota(raw_rate_limits);
                token_warnings.append(&mut quota_warnings);
                if !windows.is_empty() {
                    if builder.account_key().is_some() {
                        if let Some(observed_at) = event.timestamp.as_deref().and_then(entry_time) {
                            for window in &windows {
                                if let Err(e) = builder.add_quota_snapshot(window, observed_at) {
                                    token_warnings.push(e);
                                }
                            }
                        } else {
                            token_warnings.push("token_count 缺少有效时间戳，跳过额度快照".into());
                        }
                    } else if builder.note_missing_quota_account() {
                        token_warnings
                            .push("token_count 含订阅额度但缺少账号作用域，已跳过".into());
                    }
                }
            }

            // 与额度解析分开，任一侧字段损坏都不阻断另一侧。
            if let Some(info_value) = payload.get("info").filter(|v| !v.is_null()) {
                match serde_json::from_value::<TokenCountInfo>(info_value.clone()) {
                    Ok(info) => {
                        if let Some(u) = info.last_token_usage {
                            // 全零 usage 视为无实际调用（客户端在会话开始/结束上报的空统计），不产生假调用
                            let zero = u.input_tokens.unwrap_or(0) == 0
                                && u.output_tokens.unwrap_or(0) == 0
                                && u.reasoning_output_tokens.unwrap_or(0) == 0;
                            if !zero {
                                let turn = builder.ensure_turn(at);
                                let response_text = take_turn_response(builder);
                                builder.add_call(
                                    turn,
                                    at,
                                    u.input_tokens,
                                    u.output_tokens,
                                    u.cached_input_tokens,
                                    u.cache_write_input_tokens,
                                    u.reasoning_output_tokens,
                                    None,
                                    response_text,
                                );
                            }
                        }
                    }
                    Err(e) => token_warnings.push(format!("token_count.info 解析失败: {e}")),
                }
            }
            if !token_warnings.is_empty() {
                return Err(token_warnings.join("；"));
            }
        }
        _ => {}
    }
    Ok(())
}

fn process_response_item(
    builder: &mut SessionBuilder,
    event: &RawEvent,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<(), String> {
    let payload = event.payload.clone().unwrap_or(serde_json::json!({}));
    let ptype = payload.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match ptype {
        "message" => {
            let p: MessagePayload =
                serde_json::from_value(payload).map_err(|e| format!("message 解析失败: {e}"))?;
            let role = p.role.unwrap_or_default();
            let turn = builder.ensure_turn(at);
            if role == "assistant"
                && p.content.as_ref().is_some_and(|items| {
                    items
                        .iter()
                        .any(|item| item.text.as_deref().is_some_and(|text| !text.is_empty()))
                })
            {
                builder.note_visible_output(at);
            }
            if let Some(items) = p.content {
                for item in items {
                    if let Some(text) = item.text {
                        builder.add_message(turn.clone(), &role, &item.item_type, Some(text), at);
                    }
                }
            }
        }
        "reasoning" => {
            // 先记时序，再解析正文：即使未来 payload 形态再变，首/末输出也不丢失。
            builder.note_reasoning_output(at);
            let p: ReasoningPayload =
                serde_json::from_value(payload).map_err(|e| format!("reasoning 解析失败: {e}"))?;
            // 摘要可选记录（正文可能加密，不保存）
            if let Some(s) = p.summary.and_then(|summary| summary.text()) {
                let turn = builder.ensure_turn(at);
                builder.add_message(turn, "assistant", "reasoning", Some(s), at);
            }
        }
        "custom_tool_call" | "function_call" => {
            let p: ToolCallPayload =
                serde_json::from_value(payload).map_err(|e| format!("tool_call 解析失败: {e}"))?;
            let call_id = p
                .call_id
                .clone()
                .or_else(|| p.id.clone())
                .unwrap_or_default();
            if !call_id.is_empty() {
                let name = p.name.unwrap_or_else(|| "unknown".into());
                let input_len = p
                    .arguments
                    .as_deref()
                    .map(|a| a.len() as i64)
                    .or_else(|| p.input.as_ref().map(|v| v.to_string().len() as i64))
                    .unwrap_or(0);
                builder.add_tool_use(call_id, name, input_len, at);
            }
        }
        "custom_tool_call_output" | "function_call_output" => {
            let p: ToolCallOutputPayload = serde_json::from_value(payload)
                .map_err(|e| format!("tool_call_output 解析失败: {e}"))?;
            if let Some(call_id) = p.call_id {
                let out_len = p
                    .output
                    .as_ref()
                    .map(|v| v.to_string().len() as i64)
                    .unwrap_or(0);
                builder.complete_tool_result(&call_id, p.is_error.unwrap_or(false), out_len, at);
            }
            // 工具结果是下一次模型调用可证明的输入边界。
            builder.note_tool_result_input(at);
        }
        _ => {}
    }
    Ok(())
}

/// 取出当前回合的 assistant 可见文本（作为本次调用的响应重建输入）。
fn take_turn_response(builder: &mut SessionBuilder) -> Option<String> {
    let text: String = builder
        .messages
        .iter()
        .rev()
        .take_while(|m| m.role == "assistant")
        .filter(|m| m.content_type == "output_text" || m.content_type == "text")
        .filter_map(|m| m.content.clone())
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn event_payload_has_ref(event: &RawEvent) -> bool {
    let Some(payload) = &event.payload else {
        return false;
    };
    let s = payload.to_string();
    s.contains("previous_response_id") || s.contains("\"response_id\"")
}

fn utc_now() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now()
}

/// 收集根目录下兼容夹具布局的 *.jsonl（真实目录仅历史文件被跳过）。
fn collect_root_jsonl(dir: &Path, out: &mut Vec<DiscoveredSource>) -> Result<(), AdapterError> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name == "history.jsonl" {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            let caps = vec!["sessions".into(), "usage".into()];
            out.push(discover::source("codex", path, None, caps));
        }
    }
    Ok(())
}

/// 收集 sessions 树下的 rollout-*.jsonl 文件。
fn collect_rollouts(dir: &Path, out: &mut Vec<DiscoveredSource>) -> Result<(), AdapterError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_rollouts(&path, out)?;
        } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.starts_with("rollout-") && name.ends_with(".jsonl") {
                let caps = vec![
                    "sessions".into(),
                    "messages".into(),
                    "tool_calls".into(),
                    "usage".into(),
                    "reasoning_tokens".into(),
                    "cache_tokens".into(),
                ];
                out.push(discover::source("codex", path, None, caps));
            }
        }
    }
    Ok(())
}

/// 从文件元数据取 inode（Linux）。
#[cfg(unix)]
fn meta_file_inode(meta: &fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino() as i64
}

#[cfg(not(unix))]
fn meta_file_inode(_meta: &fs::Metadata) -> i64 {
    0
}
