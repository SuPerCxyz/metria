//! 扫描器：发现来源 → 增量扫描 → 归一化 → 定价 → 写 Spool。

use metria_adapter_api::{
    DiscoveredSource, DiscoveryContext, ScanBatch, ScanIdentity, SourceAdapter,
};
use metria_core::{
    config::ContentMode,
    model::{EventId, SourceCursor},
};
use metria_pricing::PricingEngine;

use crate::config::AgentConfig;
use crate::error::{AgentError, Result};
pub use crate::spool::PendingEvent;
use crate::spool::{CursorUpdate, Spool};

/// 扫描汇总。
#[derive(Debug, Default)]
pub struct ScanTotals {
    pub sessions: usize,
    pub calls: usize,
    pub usage: usize,
    pub sources: usize,
    pub errors: usize,
    pub skipped_full: usize,
}

/// 扫描器。
pub struct Scanner {
    adapters: Vec<(&'static str, Box<dyn SourceAdapter>)>,
    identity: ScanIdentity,
    pricing: PricingEngine,
    content_mode: ContentMode,
    cfg: AgentConfig,
}

impl std::fmt::Debug for Scanner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scanner")
            .field(
                "adapters",
                &self.adapters.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            )
            .field("node", &self.identity.node_id)
            .field("content_mode", &self.content_mode)
            .finish()
    }
}

impl Scanner {
    pub fn new(cfg: AgentConfig, identity: ScanIdentity) -> Self {
        let adapters: Vec<(&'static str, Box<dyn SourceAdapter>)> = vec![
            (
                "claude-code",
                Box::new(metria_adapter_claude::ClaudeCodeAdapter),
            ),
            ("codex", Box::new(metria_adapter_codex::CodexAdapter)),
            (
                "opencode",
                Box::new(metria_adapter_opencode::OpenCodeAdapter),
            ),
        ];
        // 根目录缺失只会静默跳过；这里显式警告，避免配置丢失导致空转无感知
        let missing: Vec<&str> = adapters
            .iter()
            .filter(|(client, _)| cfg.client_root(client).is_none())
            .map(|(client, _)| *client)
            .collect();
        for client in &missing {
            let var = match *client {
                "claude-code" => "METRIA_CLAUDE_PATH",
                "codex" => "METRIA_CODEX_PATH",
                "opencode" => "METRIA_OPENCODE_PATH",
                _ => "对应 METRIA_*_PATH",
            };
            tracing::warn!("未配置 {client} 采集目录（{var}），将跳过该客户端采集");
        }
        if missing.len() == adapters.len() {
            tracing::error!(
                "未配置任何采集目录（{missing:?}），Agent 不会采集任何数据，请检查 METRIA_*_PATH 环境变量"
            );
        }
        Self {
            adapters,
            identity,
            pricing: PricingEngine::new(),
            content_mode: cfg.content_mode,
            cfg,
        }
    }

    /// 全量扫描一次（发现 + 增量扫描所有来源）。
    pub fn scan_all(&self, spool: &mut Spool) -> ScanTotals {
        let mut totals = ScanTotals::default();
        for (client, adapter) in &self.adapters {
            let Some(root) = self.cfg.client_root(client) else {
                continue;
            };
            if !root.is_dir() {
                continue;
            }
            let ctx = DiscoveryContext {
                node_id: self.identity.node_id.clone(),
                collector_id: self.identity.collector_id.clone(),
                root_paths: vec![root],
            };
            let sources = match adapter.discover(&ctx) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("{client} 发现失败: {e}");
                    continue;
                }
            };
            for source in sources {
                let t = self.scan_source(spool, adapter.as_ref(), &source);
                totals.sources += 1;
                match t {
                    Ok(st) => {
                        totals.sessions += st.sessions;
                        totals.calls += st.calls;
                        totals.usage += st.usage;
                        if st.skipped_full {
                            totals.skipped_full += 1;
                        }
                    }
                    Err(e) => {
                        totals.errors += 1;
                        tracing::warn!("扫描 {} 失败: {e}", source.canonical_path.display());
                    }
                }
            }
        }
        totals
    }

    fn scan_source(
        &self,
        spool: &mut Spool,
        adapter: &dyn SourceAdapter,
        source: &DiscoveredSource,
    ) -> Result<SourceScan> {
        let source_id = source.path_hash.as_str().to_string();
        let cursor_json = spool.get_cursor(&source_id);
        let cursor: Option<SourceCursor> = cursor_json
            .as_deref()
            .and_then(|j| serde_json::from_str(j).ok());

        let (events, next_cursor) = self.scan_source_events(adapter, source, cursor.as_ref())?;

        let cursor_update = match &next_cursor {
            Some(c) => vec![CursorUpdate {
                source_id: source_id.clone(),
                cursor_json: serde_json::to_string(c)
                    .map_err(|e| AgentError::Serde(e.to_string()))?,
            }],
            None => vec![],
        };
        let ok = spool.insert_batch(&events, &cursor_update)?;
        spool.update_source_health(&source_id, true, None, &source.adapter_id)?;
        let skipped_full = !ok;

        Ok(SourceScan {
            sessions: events.iter().filter(|e| e.kind == "session").count(),
            calls: events.iter().filter(|e| e.kind == "call").count(),
            usage: events.iter().filter(|e| e.kind == "usage").count(),
            skipped_full,
        })
    }

    /// 无状态采集：按给定游标扫描并归一化（不写本地 spool）。
    ///
    /// 返回 (待上传事件[含 source 注册事件], 下一游标)。
    pub fn scan_source_events(
        &self,
        adapter: &dyn SourceAdapter,
        source: &DiscoveredSource,
        cursor: Option<&SourceCursor>,
    ) -> Result<(Vec<PendingEvent>, Option<SourceCursor>)> {
        let source_id = source.path_hash.as_str().to_string();
        // 来源注册事件（不含完整路径，仅指纹/哈希）
        let src_event = PendingEvent {
            event_id: EventId::from_content(&format!("source:{source_id}"))
                .as_str()
                .to_string(),
            kind: "source".into(),
            payload: serde_json::json!({
                "id": source_id,
                "node_id": self.identity.node_id,
                "collector_id": self.identity.collector_id,
                "client_id": source.adapter_id,
                "adapter_id": source.adapter_id,
                "adapter_version": adapter.version(),
                "source_fingerprint": source.source_fingerprint,
                "source_path_hash": source.path_hash,
                "client_version": source.client_version,
                "capabilities": source.capabilities,
                "status": "active",
            }),
        };

        let batch = adapter.scan(source, cursor, &self.identity)?;
        let events = normalize_batch(&batch, self.content_mode, &self.pricing, source_id.as_str());
        let mut all_events = Vec::with_capacity(events.len() + 1);
        all_events.push(src_event);
        all_events.extend(events);
        Ok((all_events, batch.next_cursor))
    }

    /// 发现某客户端的全部 Source（无状态轮询用）；客户端未配置或发现失败返回 None。
    pub fn discover_sources(
        &self,
        client: &str,
        adapter: &dyn SourceAdapter,
    ) -> Option<Vec<DiscoveredSource>> {
        let root = self.cfg.client_root(client)?;
        if !root.is_dir() {
            return None;
        }
        let ctx = DiscoveryContext {
            node_id: self.identity.node_id.clone(),
            collector_id: self.identity.collector_id.clone(),
            root_paths: vec![root],
        };
        match adapter.discover(&ctx) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!("{client} 发现失败: {e}");
                None
            }
        }
    }

    /// 遍历已装配的适配器（无状态轮询用）。
    pub fn iter_adapters(&self) -> impl Iterator<Item = (&'static str, &dyn SourceAdapter)> {
        self.adapters.iter().map(|(n, a)| (*n, a.as_ref()))
    }
}

/// 单来源扫描结果。
#[derive(Debug, Default)]
pub struct SourceScan {
    pub sessions: usize,
    pub calls: usize,
    pub usage: usize,
    pub skipped_full: bool,
}

/// 将 ScanBatch 归一化为待上传事件（含定价）。
///
/// 内容模式：
/// - `none`：只上传 session 概要（聚合计数）、call、usage；
/// - `metadata`：额外上传 message/tool/subagent 的结构与元数据，消息正文不上传；
/// - `full`：额外上传 message/tool/subagent，并保留消息正文。
pub fn normalize_batch(
    batch: &ScanBatch,
    content_mode: ContentMode,
    pricing: &PricingEngine,
    source_id: &str,
) -> Vec<PendingEvent> {
    let mut out = Vec::new();

    for s in &batch.sessions {
        let event_id =
            EventId::from_content(&format!("session:{}:{}", s.source_session_id, s.node_id));
        let mut payload = serde_json::to_value(s).unwrap_or_default();
        // 历史 Session 模型仍保留估算流量列以兼容旧库，但新 Agent 不再
        // 计算、上传或展示这些字段。
        clear_legacy_traffic_fields(&mut payload);
        out.push(PendingEvent {
            event_id: event_id.as_str().to_string(),
            kind: "session".into(),
            payload,
        });
    }

    for c in &batch.model_calls {
        let event_id = EventId::from_content(&format!("call:{}", c.id.as_str()));
        let mut payload = serde_json::to_value(c).unwrap_or_default();
        clear_legacy_traffic_fields(&mut payload);
        out.push(PendingEvent {
            event_id: event_id.as_str().to_string(),
            kind: "call".into(),
            payload,
        });
    }

    for u in &batch.usage_events {
        // 定价：reported 优先，否则按规则计算
        let cost = pricing
            .compute(
                &u.usage,
                u.model_normalized.as_deref(),
                u.provider_normalized.as_deref(),
                u.timestamp,
                u.cost.reported_micro_usd,
            )
            .unwrap_or_default();
        let mut payload = serde_json::to_value(u).unwrap_or_default();
        payload["cost"]["reported_micro_usd"] = cost
            .reported_micro_usd
            .map(|v| serde_json::json!(v))
            .unwrap_or(serde_json::Value::Null);
        payload["cost"]["calculated_micro_usd"] = cost
            .calculated_micro_usd
            .map(|v| serde_json::json!(v))
            .unwrap_or(serde_json::Value::Null);
        payload["cost"]["estimated_micro_usd"] = cost
            .estimated_micro_usd
            .map(|v| serde_json::json!(v))
            .unwrap_or(serde_json::Value::Null);
        payload["cost"]["pricing_rule_id"] = cost
            .rule_id
            .map(|v| serde_json::json!(v))
            .unwrap_or(serde_json::Value::Null);
        out.push(PendingEvent {
            event_id: u.event_id.as_str().to_string(),
            kind: "usage".into(),
            payload,
        });
    }

    // 额度快照是独立观测数据，不随会话正文内容模式裁剪。
    for q in &batch.quota_snapshots {
        // `QuotaSnapshot.event_id` 表示稳定状态，不含观测时间；Spool 的
        // pending_events.event_id 是本地待上传行主键，必须区分同一状态的
        // 后续观测，否则 Pull/离线补传会静默丢掉新鲜度。把节点和观测时间
        // 放进 envelope ID，payload 中仍保留稳定的状态 ID。
        let envelope_id = EventId::from_content(&format!(
            "quota-observation:{}:{}:{}",
            q.event_id.as_str(),
            q.node_id,
            q.observed_at.to_rfc3339()
        ));
        out.push(PendingEvent {
            event_id: envelope_id.as_str().to_string(),
            kind: "quota".into(),
            payload: serde_json::to_value(q).unwrap_or_default(),
        });
    }

    // source_id 附注（用于 hub 关联；payload 内已有）
    let _ = source_id;

    // 会话明细：按内容模式决定是否上传，metadata 模式剥离正文。
    if content_mode != ContentMode::None {
        let include_content = content_mode == ContentMode::Full;
        for m in &batch.messages {
            let mut payload = serde_json::to_value(m).unwrap_or_default();
            if !include_content {
                payload["content"] = serde_json::Value::Null;
            }
            out.push(detail_event("message", m.id.as_str(), payload));
        }
        for t in &batch.tool_events {
            let payload = serde_json::to_value(t).unwrap_or_default();
            out.push(detail_event("tool", t.id.as_str(), payload));
        }
        for s in &batch.subagent_relations {
            let payload = serde_json::to_value(s).unwrap_or_default();
            out.push(detail_event("subagent", s.id.as_str(), payload));
        }
    }

    out
}

/// 明细事件：`event_id` 取自记录自身 id，保证同一记录重传时保持幂等。
fn detail_event(kind: &str, id: &str, payload: serde_json::Value) -> PendingEvent {
    let event_id = if id.is_empty() {
        EventId::from_content(&format!("{kind}:{}", payload))
            .as_str()
            .to_string()
    } else {
        format!("blake3:{kind}:{id}")
    };
    PendingEvent {
        event_id,
        kind: kind.into(),
        payload,
    }
}

fn clear_legacy_traffic_fields(payload: &mut serde_json::Value) {
    for key in [
        "estimated_request_bytes",
        "estimated_response_bytes",
        "estimated_total_bytes",
        "traffic_confidence",
        "traffic_estimate_id",
    ] {
        payload[key] = serde_json::Value::Null;
    }
}

#[cfg(test)]
mod tests {
    use super::{clear_legacy_traffic_fields, normalize_batch};
    use metria_adapter_api::{DiscoveryContext, ScanIdentity, SourceAdapter};
    use metria_core::config::ContentMode;
    use metria_core::model::{EventId, QuotaSnapshot, QUOTA_SCHEMA_VERSION};
    use metria_core::privacy::hash_codex_account_id;
    use metria_pricing::PricingEngine;
    use serde_json::json;

    fn codex_v3_batch() -> metria_adapter_api::types::ScanBatch {
        let root =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/codex");
        let adapter = metria_adapter_codex::CodexAdapter;
        let ctx = DiscoveryContext {
            node_id: "test-node".into(),
            collector_id: "test-collector".into(),
            root_paths: vec![root],
        };
        let source = adapter
            .discover(&ctx)
            .unwrap()
            .into_iter()
            .find(|s| s.canonical_path.ends_with("golden_v3_rollout.jsonl"))
            .expect("应发现 golden_v3_rollout.jsonl");
        let identity = ScanIdentity {
            node_id: "test-node".into(),
            collector_id: "test-collector".into(),
        };
        adapter.scan(&source, None, &identity).unwrap()
    }

    fn count_kind(events: &[super::PendingEvent], kind: &str) -> usize {
        events.iter().filter(|event| event.kind == kind).count()
    }

    #[test]
    fn content_mode_controls_detail_upload() {
        let batch = codex_v3_batch();
        assert!(!batch.messages.is_empty(), "夹具应含消息");
        assert!(!batch.tool_events.is_empty(), "夹具应含工具事件");
        let pricing = PricingEngine::new();

        let none = normalize_batch(&batch, ContentMode::None, &pricing, "src");
        assert_eq!(count_kind(&none, "message"), 0, "none 不上传消息");
        assert_eq!(count_kind(&none, "tool"), 0, "none 不上传工具");

        let metadata = normalize_batch(&batch, ContentMode::Metadata, &pricing, "src");
        assert_eq!(count_kind(&metadata, "message"), batch.messages.len());
        assert_eq!(count_kind(&metadata, "tool"), batch.tool_events.len());
        for event in metadata.iter().filter(|event| event.kind == "message") {
            assert!(event.payload["content"].is_null(), "metadata 不携带正文");
            assert!(
                event.payload["content_hash"].is_string(),
                "metadata 保留内容哈希"
            );
        }

        let full = normalize_batch(&batch, ContentMode::Full, &pricing, "src");
        let messages: Vec<_> = full
            .iter()
            .filter(|event| event.kind == "message")
            .collect();
        assert_eq!(messages.len(), batch.messages.len());
        assert!(
            messages.iter().any(|event| event.payload["content"]
                .as_str()
                .is_some_and(|c| !c.is_empty())),
            "full 携带正文"
        );
    }

    #[test]
    fn ordinary_agent_never_emits_estimated_traffic_fields() {
        let mut payload = json!({
            "estimated_request_bytes": 1,
            "estimated_response_bytes": 2,
            "estimated_total_bytes": 3,
            "traffic_confidence": 0.9,
            "traffic_estimate_id": "legacy"
        });
        clear_legacy_traffic_fields(&mut payload);
        for key in [
            "estimated_request_bytes",
            "estimated_response_bytes",
            "estimated_total_bytes",
            "traffic_confidence",
            "traffic_estimate_id",
        ] {
            assert!(payload[key].is_null(), "{key} must be null");
        }
    }

    #[test]
    fn quota_events_upload_in_all_content_modes_and_keep_stable_payload_id() {
        let observed_at = chrono::DateTime::parse_from_rfc3339("2026-12-31T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let resets_at = chrono::DateTime::parse_from_rfc3339("2026-12-31T15:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let snapshot = QuotaSnapshot {
            schema_version: QUOTA_SCHEMA_VERSION,
            event_id: EventId::from_content("pending"),
            client_id: "codex".into(),
            account_key: hash_codex_account_id("acct-synthetic-scanner"),
            node_id: "test-node".into(),
            source_id: "src-quota".into(),
            limit_id: "codex".into(),
            plan_type: Some("plus".into()),
            window_minutes: 300,
            used_percent_bp: 1350,
            resets_at: Some(resets_at),
            observed_at,
        }
        .finalize()
        .unwrap();
        let event_id = snapshot.event_id.as_str().to_string();
        let mut batch = metria_adapter_api::types::ScanBatch::default();
        batch.quota_snapshots.push(snapshot);
        let pricing = PricingEngine::new();

        for mode in [ContentMode::None, ContentMode::Metadata, ContentMode::Full] {
            let events = normalize_batch(&batch, mode, &pricing, "src");
            let quota: Vec<_> = events.iter().filter(|e| e.kind == "quota").collect();
            assert_eq!(quota.len(), 1, "quota 不受 {mode:?} 内容模式影响");
            assert_eq!(
                quota[0].payload["event_id"].as_str(),
                Some(event_id.as_str())
            );
            assert_ne!(
                quota[0].event_id, event_id,
                "待上传 envelope ID 必须与稳定状态 ID 区分"
            );
            assert_eq!(quota[0].payload["window_minutes"], 300);
            assert_eq!(quota[0].payload["used_percent_bp"], 1350);
            assert!(!quota[0]
                .payload
                .to_string()
                .contains("acct-synthetic-scanner"));
            let upload = metria_protocol::UploadBatch {
                schema_version: metria_protocol::limits::SCHEMA_VERSION,
                batch_id: "batch-quota-test".into(),
                node_id: "test-node".into(),
                collector_id: "test-collector".into(),
                agent_version: "test".into(),
                events: vec![metria_protocol::BatchEvent {
                    kind: "quota".into(),
                    event_id: quota[0].event_id.clone(),
                    payload: quota[0].payload.clone(),
                }],
            };
            assert!(metria_protocol::validate_batch(&upload).is_ok());
        }

        let first = normalize_batch(&batch, ContentMode::None, &pricing, "src");
        let first_id = first
            .iter()
            .find(|e| e.kind == "quota")
            .unwrap()
            .event_id
            .clone();
        let again = normalize_batch(&batch, ContentMode::None, &pricing, "src");
        assert_eq!(
            again.iter().find(|e| e.kind == "quota").unwrap().event_id,
            first_id,
            "同一观测重扫时 envelope ID 必须幂等"
        );
    }

    #[test]
    fn quota_same_state_later_observation_stays_distinct_in_spool() {
        use crate::spool::Spool;

        let ts = |value: &str| {
            chrono::DateTime::parse_from_rfc3339(value)
                .unwrap()
                .with_timezone(&chrono::Utc)
        };
        let resets_at = ts("2026-12-31T15:00:00Z");
        let snapshot = |observed_at, node_id: &str| {
            QuotaSnapshot {
                schema_version: QUOTA_SCHEMA_VERSION,
                event_id: EventId::from_content("pending"),
                client_id: "codex".into(),
                account_key: hash_codex_account_id("acct-synthetic-spool"),
                node_id: node_id.into(),
                source_id: "src-quota".into(),
                limit_id: "codex".into(),
                plan_type: Some("plus".into()),
                window_minutes: 300,
                used_percent_bp: 1350,
                resets_at: Some(resets_at),
                observed_at,
            }
            .finalize()
            .unwrap()
        };
        let batch = metria_adapter_api::types::ScanBatch {
            quota_snapshots: vec![
                snapshot(ts("2026-12-31T10:00:00Z"), "node-a"),
                snapshot(ts("2026-12-31T10:05:00Z"), "node-a"),
            ],
            ..Default::default()
        };
        let pricing = PricingEngine::new();
        let events = normalize_batch(&batch, ContentMode::Metadata, &pricing, "src");
        let quota: Vec<_> = events.iter().filter(|e| e.kind == "quota").collect();
        assert_eq!(quota.len(), 2);
        assert_eq!(quota[0].payload["event_id"], quota[1].payload["event_id"]);
        assert_ne!(quota[0].event_id, quota[1].event_id);

        let dir = tempfile::tempdir().unwrap();
        let mut spool = Spool::open(&dir.path().join("spool.db"), 100, 1_000_000).unwrap();
        assert!(spool.insert_batch(&events, &[]).unwrap());
        assert_eq!(
            spool.pending_count(),
            2,
            "同一状态但更晚观测的 quota 事件不能被 Spool 主键吞掉"
        );
        let (_, pulled) = spool.collect_batch(10, 1_000_000).unwrap().unwrap();
        assert_eq!(pulled.len(), 2, "Pull 批次必须同时带出两次观测");

        let replay = normalize_batch(&batch, ContentMode::Metadata, &pricing, "src");
        assert!(spool.insert_batch(&replay, &[]).unwrap());
        assert_eq!(spool.pending_count(), 2, "完全相同的观测重放应幂等");
    }
}
