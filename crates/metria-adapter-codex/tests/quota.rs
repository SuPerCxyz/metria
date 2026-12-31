//! Codex 订阅额度采集测试：只用合成 rollout，不读取真实账号或配置。

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;

use metria_adapter_api::testutil::scan_fixture;
use metria_adapter_api::{DiscoveredSource, DiscoveryContext, ScanIdentity, SourceAdapter};
use metria_adapter_codex::CodexAdapter;
use metria_core::model::SourceCursor;
use metria_core::privacy::hash_codex_account_id;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/codex")
}

fn ts(value: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(value)
        .unwrap()
        .with_timezone(&chrono::Utc)
}

fn temp_rollout(tag: &str, content: &str) -> (PathBuf, DiscoveredSource, CodexAdapter) {
    let dir = std::env::temp_dir().join(format!(
        "codex-quota-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("rollout.jsonl");
    std::fs::write(&path, content).unwrap();
    let adapter = CodexAdapter;
    let ctx = DiscoveryContext {
        node_id: "test-node".into(),
        collector_id: "test-collector".into(),
        root_paths: vec![dir.clone()],
    };
    let source = adapter
        .discover(&ctx)
        .unwrap()
        .into_iter()
        .find(|source| source.canonical_path == path)
        .unwrap();
    (dir, source, adapter)
}

fn jsonl_cursor_of(cursor: &SourceCursor) -> &metria_core::model::JsonlCursor {
    match cursor {
        SourceCursor::Jsonl(cursor) => cursor,
        _ => panic!("expected jsonl cursor"),
    }
}

#[test]
fn quota_golden_parses_windows_zero_token_and_only_hashed_account() {
    let adapter = CodexAdapter;
    let summary = scan_fixture(&adapter, &fixture_dir(), "quota_golden.jsonl");
    assert!(
        summary.batch.warnings.is_empty(),
        "{:#?}",
        summary.batch.warnings
    );
    assert_eq!(
        summary.batch.model_calls.len(),
        1,
        "零 Token 事件不产假调用"
    );
    assert_eq!(summary.batch.usage_events.len(), 1);
    assert_eq!(summary.batch.quota_snapshots.len(), 4);

    let expected_account = hash_codex_account_id("acct-synthetic-golden");
    for quota in &summary.batch.quota_snapshots {
        assert_eq!(quota.client_id, "codex");
        assert_eq!(quota.node_id, "test-node");
        assert_eq!(quota.account_key, expected_account);
        assert_eq!(quota.limit_id, "codex");
        assert_eq!(quota.plan_type.as_deref(), Some("plus"));
        let encoded = serde_json::to_string(quota).unwrap();
        assert!(!encoded.contains("acct-synthetic-golden"));
    }

    let zero_primary = summary
        .batch
        .quota_snapshots
        .iter()
        .find(|q| q.observed_at == ts("2026-12-31T01:00:02Z") && q.window_minutes == 300)
        .expect("零 Token token_count 也应保留 5 小时额度");
    assert_eq!(zero_primary.used_percent_bp, 1350);
    assert_eq!(zero_primary.resets_at, Some(ts("2027-01-01T01:00:00Z")));

    let weekly: Vec<_> = summary
        .batch
        .quota_snapshots
        .iter()
        .filter(|q| q.window_minutes == 10_080)
        .collect();
    assert_eq!(weekly.len(), 2);
    assert!(weekly.iter().all(|q| q.used_percent_bp == 6900));
    assert_eq!(
        weekly[0].event_id, weekly[1].event_id,
        "同状态重复观测保持稳定 ID"
    );
    assert_ne!(weekly[0].observed_at, weekly[1].observed_at);
}

#[test]
fn quota_same_account_crosses_nodes_and_different_account_stays_separate() {
    let adapter = CodexAdapter;
    let summary = scan_fixture(&adapter, &fixture_dir(), "quota_golden.jsonl");
    let source = adapter
        .discover(&DiscoveryContext {
            node_id: "test-node".into(),
            collector_id: "test-collector".into(),
            root_paths: vec![fixture_dir()],
        })
        .unwrap()
        .into_iter()
        .find(|source| source.canonical_path.ends_with("quota_golden.jsonl"))
        .unwrap();
    let node_a = adapter
        .scan(
            &source,
            None,
            &ScanIdentity {
                node_id: "node-a".into(),
                collector_id: "collector-a".into(),
            },
        )
        .unwrap();
    let node_b = adapter
        .scan(
            &source,
            None,
            &ScanIdentity {
                node_id: "node-b".into(),
                collector_id: "collector-b".into(),
            },
        )
        .unwrap();
    assert_eq!(node_a.quota_snapshots.len(), 4);
    assert_eq!(
        node_a.quota_snapshots[0].account_key, node_b.quota_snapshots[0].account_key,
        "同一账号在不同节点必须得到相同哈希"
    );
    assert_ne!(
        node_a.quota_snapshots[0].node_id,
        node_b.quota_snapshots[0].node_id
    );
    assert_eq!(
        summary.batch.quota_snapshots[0].account_key,
        node_a.quota_snapshots[0].account_key
    );

    let content = concat!(
        r#"{"timestamp":"2026-12-31T03:00:00Z","type":"session_meta","payload":{"session_id":"other-account","model_provider":"custom","creator_account_id":"acct-synthetic-other"}}"#,
        "\n",
        r#"{"timestamp":"2026-12-31T03:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":0,"output_tokens":0}},"rate_limits":{"limit_id":"codex","plan_type":"pro","primary":{"used_percent":5,"window_minutes":300}}}}"#,
        "\n"
    );
    let (dir, source, adapter) = temp_rollout("other-account", content);
    let other = adapter.scan(&source, None, &ScanIdentity::test()).unwrap();
    assert_eq!(other.quota_snapshots.len(), 1);
    assert_ne!(
        other.quota_snapshots[0].account_key, node_a.quota_snapshots[0].account_key,
        "不同账号必须保持不同哈希"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn quota_skips_missing_account_and_unknown_bucket_but_accepts_known_plan_fallback() {
    let no_account = concat!(
        r#"{"timestamp":"2026-12-31T04:00:00Z","type":"session_meta","payload":{"session_id":"third-party","model_provider":"deepseek"}}"#,
        "\n",
        r#"{"timestamp":"2026-12-31T04:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":10,"output_tokens":2}},"rate_limits":{"limit_id":"codex","plan_type":"plus","primary":{"used_percent":10,"window_minutes":300}}}}"#,
        "\n"
    );
    let (dir, source, adapter) = temp_rollout("no-account", no_account);
    let batch = adapter.scan(&source, None, &ScanIdentity::test()).unwrap();
    assert!(
        batch.quota_snapshots.is_empty(),
        "缺账号作用域不生成账号额度"
    );
    assert_eq!(batch.usage_events.len(), 1, "普通 Token 仍应采集");
    assert!(batch.warnings.iter().any(|w| w.contains("缺少账号")));
    let _ = std::fs::remove_dir_all(dir);

    let unknown_bucket = concat!(
        r#"{"timestamp":"2026-12-31T04:10:00Z","type":"session_meta","payload":{"session_id":"unknown-bucket","creator_account_id":"acct-synthetic-unknown"}}"#,
        "\n",
        r#"{"timestamp":"2026-12-31T04:10:01Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":0,"output_tokens":0}},"rate_limits":{"limit_id":"third-party","plan_type":"plus","primary":{"used_percent":10,"window_minutes":300}}}}"#,
        "\n"
    );
    let (dir, source, adapter) = temp_rollout("unknown-bucket", unknown_bucket);
    let batch = adapter.scan(&source, None, &ScanIdentity::test()).unwrap();
    assert!(batch.quota_snapshots.is_empty());
    assert!(batch.model_calls.is_empty());
    let _ = std::fs::remove_dir_all(dir);

    let fallback = concat!(
        r#"{"timestamp":"2026-12-31T04:20:00Z","type":"session_meta","payload":{"session_id":"fallback-bucket","creator_account_id":"acct-synthetic-fallback"}}"#,
        "\n",
        r#"{"timestamp":"2026-12-31T04:20:01Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":0,"output_tokens":0}},"rate_limits":{"plan_type":"plus","secondary":{"used_percent":40,"window_minutes":10080}}}}"#,
        "\n"
    );
    let (dir, source, adapter) = temp_rollout("fallback-bucket", fallback);
    let batch = adapter.scan(&source, None, &ScanIdentity::test()).unwrap();
    assert_eq!(
        batch.quota_snapshots.len(),
        1,
        "仅每周窗口不应补造 5 小时窗口"
    );
    assert_eq!(batch.quota_snapshots[0].limit_id, "codex");
    assert_eq!(batch.quota_snapshots[0].window_minutes, 10_080);
    assert_eq!(batch.quota_snapshots[0].used_percent_bp, 4000);
    assert_eq!(batch.quota_snapshots[0].resets_at, None);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn quota_malformed_keeps_valid_window_and_token_usage() {
    let adapter = CodexAdapter;
    let summary = scan_fixture(&adapter, &fixture_dir(), "quota_malformed.jsonl");
    assert!(!summary.batch.warnings.is_empty());
    assert_eq!(summary.batch.usage_events.len(), 2);
    assert_eq!(summary.batch.model_calls.len(), 2);
    assert_eq!(summary.batch.quota_snapshots.len(), 2);

    let weekly = summary
        .batch
        .quota_snapshots
        .iter()
        .find(|q| q.window_minutes == 10_080)
        .expect("坏的 primary 不应阻断有效 secondary");
    assert_eq!(weekly.used_percent_bp, 4200);
    assert_eq!(weekly.resets_at, None);

    let primary = summary
        .batch
        .quota_snapshots
        .iter()
        .find(|q| q.window_minutes == 300)
        .expect("坏的 info 不应阻断有效额度");
    assert_eq!(primary.used_percent_bp, 2500);
}

#[test]
fn quota_incremental_uses_hashed_account_from_cursor_without_raw_id() {
    let content = r#"{"timestamp":"2026-12-31T05:00:00Z","type":"session_meta","payload":{"session_id":"quota-incremental","model_provider":"custom","creator_account_id":"acct-synthetic-incremental"}}"#;
    let (dir, source, adapter) = temp_rollout("incremental", &format!("{content}\n"));
    let identity = ScanIdentity::test();
    let first = adapter.scan(&source, None, &identity).unwrap();
    assert!(first.quota_snapshots.is_empty());

    let mut file = OpenOptions::new()
        .append(true)
        .open(dir.join("rollout.jsonl"))
        .unwrap();
    writeln!(
        file,
        r#"{{"timestamp":"2026-12-31T05:01:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"last_token_usage":{{"input_tokens":0,"output_tokens":0}}}},"rate_limits":{{"limit_id":"codex","plan_type":"plus","primary":{{"used_percent":18.25,"window_minutes":300}}}}}}}}"#
    )
    .unwrap();
    drop(file);

    let second = adapter
        .scan(&source, first.next_cursor.as_ref(), &identity)
        .unwrap();
    assert_eq!(second.quota_snapshots.len(), 1);
    assert_eq!(
        second.quota_snapshots[0].account_key,
        hash_codex_account_id("acct-synthetic-incremental")
    );
    assert_eq!(second.quota_snapshots[0].used_percent_bp, 1825);
    let cursor_json = serde_json::to_string(second.next_cursor.as_ref().unwrap()).unwrap();
    assert!(cursor_json.contains("account_key"));
    assert!(!cursor_json.contains("acct-synthetic-incremental"));

    let third = adapter
        .scan(&source, second.next_cursor.as_ref(), &identity)
        .unwrap();
    assert!(third.quota_snapshots.is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn legacy_cursor_recovers_account_hash_from_header_once() {
    let content = r#"{"timestamp":"2026-12-31T06:00:00Z","type":"session_meta","payload":{"session_id":"quota-legacy-cursor","model_provider":"custom","creator_account_id":"acct-synthetic-legacy"}}"#;
    let (dir, source, adapter) = temp_rollout("legacy-cursor", &format!("{content}\n"));
    let identity = ScanIdentity::test();
    let first = adapter.scan(&source, None, &identity).unwrap();
    let mut legacy_cursor = first.next_cursor.clone().unwrap();
    {
        let jsonl = match &mut legacy_cursor {
            SourceCursor::Jsonl(cursor) => cursor,
            _ => unreachable!(),
        };
        let state = jsonl
            .adapter_state
            .as_mut()
            .and_then(|value| value.as_object_mut())
            .unwrap();
        state.remove("account_key");
        state.remove("account_checked");
    }

    let mut file = OpenOptions::new()
        .append(true)
        .open(dir.join("rollout.jsonl"))
        .unwrap();
    writeln!(
        file,
        r#"{{"timestamp":"2026-12-31T06:01:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"last_token_usage":{{"input_tokens":0,"output_tokens":0}}}},"rate_limits":{{"limit_id":"codex","plan_type":"pro","secondary":{{"used_percent":55,"window_minutes":10080}}}}}}}}"#
    )
    .unwrap();
    drop(file);

    let second = adapter
        .scan(&source, Some(&legacy_cursor), &identity)
        .unwrap();
    assert_eq!(second.quota_snapshots.len(), 1);
    assert_eq!(
        second.quota_snapshots[0].account_key,
        hash_codex_account_id("acct-synthetic-legacy")
    );
    assert!(!serde_json::to_string(&second.quota_snapshots[0])
        .unwrap()
        .contains("acct-synthetic-legacy"));
    let state = jsonl_cursor_of(second.next_cursor.as_ref().unwrap())
        .adapter_state
        .as_ref()
        .unwrap();
    assert!(state["account_key"].is_string());
    assert_eq!(state["account_checked"], true);
    let _ = std::fs::remove_dir_all(dir);
}
