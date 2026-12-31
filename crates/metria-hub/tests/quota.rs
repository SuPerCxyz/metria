//! Codex 订阅额度 Hub 集成测试：合并、重置、API、归档、节点删除和 demo。

use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use metria_core::privacy::hash_codex_account_id;
use metria_hub::api::{AppState, SseHub};
use metria_hub::archive;
use metria_hub::config::HubConfig;
use metria_hub::db::HubDb;
use metria_hub::demo;
use metria_storage::rusqlite::params;
use serde_json::{json, Value};
use tokio::net::TcpListener;

fn test_cfg(dir: &Path) -> HubConfig {
    HubConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        data_dir: dir.to_path_buf(),
        database_url: format!("sqlite://{}/hub.db", dir.display()),
        content_mode: metria_core::ContentMode::Metadata,
        timezone: chrono_tz::Tz::UTC,
        log_filter: "error".into(),
        demo: false,
        oidc: None,
    }
}

fn open_db(dir: &Path) -> HubDb {
    let db = HubDb::open(&test_cfg(dir)).expect("open db");
    db.apply_migrations().expect("migrate");
    db
}

async fn spawn_hub_with_db(dir: &Path, db: HubDb) -> String {
    let state = AppState {
        db,
        cfg: test_cfg(dir),
        sse: SseHub::new(),
        sessions: Default::default(),
        oidc: Default::default(),
        collector_token: Some("testtok".into()),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = metria_hub::api::app_router(state);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn spawn_hub(dir: &Path) -> (String, HubDb) {
    let db = open_db(dir);
    let base = spawn_hub_with_db(dir, db.clone()).await;
    (base, db)
}

fn admin_token(base: &str) -> String {
    let resp = ureq::post(&format!("{base}/api/v1/auth/login"))
        .send_json(json!({"username": "admin", "password": "change-me-please"}))
        .unwrap();
    resp.into_json::<Value>().unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

fn get_json(url: &str, token: &str) -> Value {
    ureq::get(url)
        .set("Authorization", &format!("Bearer {token}"))
        .call()
        .unwrap()
        .into_json()
        .unwrap()
}

fn status_for_get(url: &str, token: Option<&str>) -> u16 {
    let result = match token {
        Some(token) => ureq::get(url)
            .set("Authorization", &format!("Bearer {token}"))
            .call(),
        None => ureq::get(url).call(),
    };
    match result {
        Ok(_) => 200,
        Err(ureq::Error::Status(code, _)) => code,
        Err(error) => panic!("HTTP 状态读取失败: {error}"),
    }
}

struct QuotaSpec<'a> {
    account: &'a str,
    node: &'a str,
    plan: &'a str,
    window: i64,
    used: i64,
    resets: Option<DateTime<Utc>>,
    observed: DateTime<Utc>,
}

fn quota_event(event_id: &str, q: &QuotaSpec<'_>) -> Value {
    json!({
        "kind": "quota",
        "event_id": event_id,
        "payload": {
            "schema_version": 1,
            "event_id": event_id,
            "client_id": "codex",
            "account_key": q.account,
            "node_id": q.node,
            "source_id": format!("source-{}", q.node),
            "limit_id": "codex",
            "plan_type": q.plan,
            "window_minutes": q.window,
            "used_percent_bp": q.used,
            "resets_at": q.resets.map(|t| t.to_rfc3339()),
            "observed_at": q.observed.to_rfc3339(),
        }
    })
}

fn upload_batch(base: &str, batch_id: &str, events: Vec<Value>) -> Value {
    let batch = json!({
        "schema_version": 1,
        "batch_id": batch_id,
        "node_id": "batch-node",
        "collector_id": "collector-batch-node",
        "agent_version": "0.1.0",
        "events": events,
    });
    ureq::post(&format!("{base}/api/v1/events/batch"))
        .set("Authorization", "Bearer testtok")
        .send_json(batch)
        .unwrap()
        .into_json()
        .unwrap()
}

fn same_time(value: &Value, expected: DateTime<Utc>) -> bool {
    value
        .as_str()
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .is_some_and(|parsed| parsed.with_timezone(&Utc) == expected)
}

fn count(db: &HubDb, sql: &str) -> i64 {
    db.conn().query_row(sql, [], |r| r.get(0)).unwrap()
}

fn count_account(db: &HubDb, sql: &str, account: &str) -> i64 {
    db.conn()
        .query_row(sql, params![account], |r| r.get(0))
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn quota_migration_is_idempotent_and_empty_list_is_valid() {
    let dir = tempfile::tempdir().unwrap();
    let db = HubDb::open(&test_cfg(dir.path())).unwrap();
    let first = db.apply_migrations().unwrap();
    assert!(first.contains(&31), "应应用迁移 031: {first:?}");
    assert!(db.apply_migrations().unwrap().is_empty());
    db.quick_check().unwrap();
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='quota_accounts'",
        ),
        1
    );

    let base = spawn_hub_with_db(dir.path(), db).await;
    assert_eq!(
        status_for_get(&format!("{base}/api/v1/quota/accounts"), None),
        401
    );
    let token = admin_token(&base);
    let list = get_json(&format!("{base}/api/v1/quota/accounts"), &token);
    assert!(list["server_time"].as_str().is_some());
    assert!(list["accounts"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn quota_merges_accounts_and_derives_reset_history() {
    let dir = tempfile::tempdir().unwrap();
    let (base, db) = spawn_hub(dir.path()).await;
    let token = admin_token(&base);
    let shared = hash_codex_account_id("acct-synthetic-shared")
        .as_str()
        .to_string();
    let other = hash_codex_account_id("acct-synthetic-other")
        .as_str()
        .to_string();
    let now = Utc::now();
    let t_late = now - Duration::hours(8);
    let t1 = now - Duration::hours(6);
    let t2 = now - Duration::hours(3);
    let t3 = now - Duration::hours(1);
    let t4 = now - Duration::minutes(10);
    let reset_previous = now - Duration::hours(2);
    let reset_current = now + Duration::hours(4);
    let other_reset_previous = now + Duration::days(2);
    let other_reset_current = now + Duration::days(6);

    let initial = [
        (
            "batch-shared-1",
            "blake3:quota-shared-1",
            QuotaSpec {
                account: &shared,
                node: "node-a",
                plan: "plus",
                window: 300,
                used: 2_000,
                resets: Some(reset_previous),
                observed: t1,
            },
        ),
        (
            "batch-shared-2",
            "blake3:quota-shared-2",
            QuotaSpec {
                account: &shared,
                node: "node-a",
                plan: "plus",
                window: 300,
                used: 6_500,
                resets: Some(reset_previous),
                observed: t2,
            },
        ),
        (
            "batch-shared-3",
            "blake3:quota-shared-3",
            QuotaSpec {
                account: &shared,
                node: "node-a",
                plan: "plus",
                window: 300,
                used: 500,
                resets: Some(reset_current),
                observed: t3,
            },
        ),
        (
            "batch-shared-4",
            "blake3:quota-shared-4",
            QuotaSpec {
                account: &shared,
                node: "node-b",
                plan: "plus",
                window: 300,
                used: 1_800,
                resets: Some(reset_current),
                observed: t4,
            },
        ),
        (
            "batch-shared-week",
            "blake3:quota-shared-week",
            QuotaSpec {
                account: &shared,
                node: "node-a",
                plan: "plus",
                window: 10_080,
                used: 3_000,
                resets: None,
                observed: t3,
            },
        ),
        (
            "batch-other-1",
            "blake3:quota-other-1",
            QuotaSpec {
                account: &other,
                node: "node-c",
                plan: "pro",
                window: 10_080,
                used: 6_000,
                resets: Some(other_reset_previous),
                observed: now - Duration::hours(4),
            },
        ),
        (
            "batch-other-2",
            "blake3:quota-other-2",
            QuotaSpec {
                account: &other,
                node: "node-c",
                plan: "pro",
                window: 10_080,
                used: 1_200,
                resets: Some(other_reset_current),
                observed: t3,
            },
        ),
    ];
    for (batch_id, event_id, spec) in &initial {
        let response = upload_batch(base.as_str(), batch_id, vec![quota_event(event_id, spec)]);
        assert_eq!(response["ok"], true, "额度上传失败: {response}");
    }

    // 迟到旧状态：写入历史但不覆盖已经更新的当前值。
    let late = upload_batch(
        &base,
        "batch-shared-late",
        vec![quota_event(
            "blake3:quota-shared-late",
            &QuotaSpec {
                account: &shared,
                node: "node-b",
                plan: "plus",
                window: 300,
                used: 1_000,
                resets: Some(reset_previous),
                observed: t_late,
            },
        )],
    );
    assert_eq!(late["ok"], true);

    let list = get_json(&format!("{base}/api/v1/quota/accounts"), &token);
    let accounts = list["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 2, "同一账号跨节点应合并，不同账号分开");
    assert!(!list.to_string().contains("acct-synthetic-shared"));
    assert!(!list.to_string().contains("acct-synthetic-other"));

    let shared_account = accounts
        .iter()
        .find(|a| a["id"] == shared.as_str())
        .unwrap();
    assert_eq!(shared_account["plan_type"], "plus");
    assert_eq!(shared_account["reporting_node_count"], 2);
    let shared_windows = shared_account["windows"].as_array().unwrap();
    assert_eq!(shared_windows.len(), 2);
    let w5 = shared_windows
        .iter()
        .find(|w| w["window_minutes"] == 300)
        .unwrap();
    assert_eq!(w5["used_percent_bp"], 1_800);
    assert!(same_time(&w5["resets_at"], reset_current));
    assert!(same_time(&w5["observed_at"], t4));
    let weekly = shared_windows
        .iter()
        .find(|w| w["window_minutes"] == 10_080)
        .unwrap();
    assert_eq!(weekly["used_percent_bp"], 3_000);
    assert!(weekly["resets_at"].is_null());

    let other_account = accounts.iter().find(|a| a["id"] == other.as_str()).unwrap();
    assert_eq!(other_account["plan_type"], "pro");
    assert_eq!(other_account["reporting_node_count"], 1);
    assert_eq!(other_account["windows"].as_array().unwrap().len(), 1);

    let history = get_json(
        &format!(
            "{base}/api/v1/quota/accounts/{shared}/history?limit_id=codex&window_minutes=300&days=30"
        ),
        &token,
    );
    assert!(history["server_time"].as_str().is_some());
    assert_eq!(history["reporting_nodes"].as_array().unwrap().len(), 2);
    assert_eq!(history["points"].as_array().unwrap().len(), 5);
    assert!(same_time(&history["points"][0]["observed_at"], t_late));
    let resets = history["resets"].as_array().unwrap();
    assert_eq!(resets.len(), 1);
    assert_eq!(resets[0]["kind"], "scheduled");

    let weekly_history = get_json(
        &format!(
            "{base}/api/v1/quota/accounts/{shared}/history?limit_id=codex&window_minutes=10080&days=30"
        ),
        &token,
    );
    assert_eq!(weekly_history["points"].as_array().unwrap().len(), 1);
    assert!(weekly_history["points"][0]["resets_at"].is_null());
    assert!(weekly_history["resets"].as_array().unwrap().is_empty());

    let other_history = get_json(
        &format!(
            "{base}/api/v1/quota/accounts/{other}/history?limit_id=codex&window_minutes=10080&days=30"
        ),
        &token,
    );
    assert_eq!(other_history["resets"][0]["kind"], "early");

    // 精确重复不新增历史；同状态稍后观测只刷新新鲜度。
    let before = count_account(
        &db,
        "SELECT COUNT(*) FROM quota_window_states WHERE account_key = ?1 AND window_minutes = 300",
        &shared,
    );
    let duplicate = upload_batch(
        &base,
        "batch-shared-duplicate",
        vec![quota_event(
            "blake3:quota-shared-4",
            &QuotaSpec {
                account: &shared,
                node: "node-b",
                plan: "plus",
                window: 300,
                used: 1_800,
                resets: Some(reset_current),
                observed: t4,
            },
        )],
    );
    assert_eq!(duplicate["accepted"].as_array().unwrap().len(), 0);
    assert_eq!(duplicate["duplicate"].as_array().unwrap().len(), 1);
    let after_duplicate = count_account(
        &db,
        "SELECT COUNT(*) FROM quota_window_states WHERE account_key = ?1 AND window_minutes = 300",
        &shared,
    );
    assert_eq!(after_duplicate, before);

    let later = Utc::now();
    let refreshed = upload_batch(
        &base,
        "batch-shared-refresh",
        vec![quota_event(
            "blake3:quota-shared-4",
            &QuotaSpec {
                account: &shared,
                node: "node-b",
                plan: "plus",
                window: 300,
                used: 1_800,
                resets: Some(reset_current),
                observed: later,
            },
        )],
    );
    assert_eq!(refreshed["accepted"].as_array().unwrap().len(), 1);
    let after_refresh = count_account(
        &db,
        "SELECT COUNT(*) FROM quota_window_states WHERE account_key = ?1 AND window_minutes = 300",
        &shared,
    );
    assert_eq!(after_refresh, before, "刷新同状态不得新增历史点");
    let latest = get_json(&format!("{base}/api/v1/quota/accounts"), &token);
    let latest_shared = latest["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == shared.as_str())
        .unwrap();
    let latest_5h = latest_shared["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["window_minutes"] == 300)
        .unwrap();
    assert!(same_time(&latest_5h["observed_at"], later));

    // 错误路径与节点删除后的关联清理。
    assert_eq!(
        status_for_get(
            &format!(
                "{base}/api/v1/quota/accounts/not-a-hash/history?limit_id=codex&window_minutes=300"
            ),
            Some(&token),
        ),
        400
    );
    let unknown = "0".repeat(64);
    assert_eq!(
        status_for_get(
            &format!(
                "{base}/api/v1/quota/accounts/{unknown}/history?limit_id=codex&window_minutes=300"
            ),
            Some(&token),
        ),
        404
    );
    assert_eq!(
        status_for_get(
            &format!("{base}/api/v1/quota/accounts/{shared}/history?limit_id=codex&window_minutes=300&days=0"),
            Some(&token),
        ),
        400
    );
    assert_eq!(
        status_for_get(
            &format!(
                "{base}/api/v1/quota/accounts/{shared}/history?limit_id=codex&window_minutes=999"
            ),
            Some(&token),
        ),
        404
    );

    let history_before_delete = count_account(
        &db,
        "SELECT COUNT(*) FROM quota_window_states WHERE account_key = ?1",
        &shared,
    );
    db.delete_node("node-a").unwrap();
    let after_delete = get_json(&format!("{base}/api/v1/quota/accounts"), &token);
    let shared_after = after_delete["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == shared.as_str())
        .unwrap();
    assert_eq!(shared_after["reporting_node_count"], 1);
    assert_eq!(
        count_account(
            &db,
            "SELECT COUNT(*) FROM quota_window_states WHERE account_key = ?1",
            &shared,
        ),
        history_before_delete,
        "删除节点不应删除账号历史"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn quota_history_pushes_days_cutoff_and_keeps_reset_context() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _db) = spawn_hub(dir.path()).await;
    let token = admin_token(&base);
    let account = hash_codex_account_id("acct-synthetic-history-window")
        .as_str()
        .to_string();
    let now = Utc::now();
    let p1_observed = now - Duration::days(60);
    let p1_reset = now - Duration::days(40);
    let p2_observed = now - Duration::days(39);
    let p2_reset = now - Duration::days(9);
    let p3_observed = now - Duration::days(8);
    let p3_reset = now + Duration::days(2);
    let p4_observed = now - Duration::days(1) - Duration::minutes(1);
    let p4_reset = now + Duration::days(6);

    for (index, (used, resets, observed)) in [
        (1_000, p1_reset, p1_observed),
        (2_000, p2_reset, p2_observed),
        (500, p3_reset, p3_observed),
        (100, p4_reset, p4_observed),
    ]
    .into_iter()
    .enumerate()
    {
        let response = upload_batch(
            &base,
            &format!("batch-history-window-{index}"),
            vec![quota_event(
                &format!("blake3:quota-history-window-{index}"),
                &QuotaSpec {
                    account: &account,
                    node: "node-window",
                    plan: "plus",
                    window: 300,
                    used,
                    resets: Some(resets),
                    observed,
                },
            )],
        );
        assert_eq!(response["ok"], true, "额度上传失败: {response}");
    }

    let history = get_json(
        &format!(
            "{base}/api/v1/quota/accounts/{account}/history?limit_id=codex&window_minutes=300&days=30"
        ),
        &token,
    );
    let points = history["points"].as_array().unwrap();
    assert_eq!(points.len(), 2, "范围外旧状态不得返回");
    assert!(same_time(&points[0]["observed_at"], p3_observed));
    assert!(same_time(&points[1]["observed_at"], p4_observed));

    let resets = history["resets"].as_array().unwrap();
    assert_eq!(resets.len(), 2);
    assert_eq!(resets[0]["kind"], "scheduled");
    assert!(same_time(&resets[0]["at"], p3_observed));
    assert!(same_time(&resets[0]["from_resets_at"], p2_reset));
    assert!(same_time(&resets[0]["to_resets_at"], p3_reset));
    assert_eq!(resets[1]["kind"], "early");
    assert!(same_time(&resets[1]["at"], p4_observed));
    assert!(same_time(&resets[1]["from_resets_at"], p3_reset));
    assert!(same_time(&resets[1]["to_resets_at"], p4_reset));

    let short = get_json(
        &format!(
            "{base}/api/v1/quota/accounts/{account}/history?limit_id=codex&window_minutes=300&days=1"
        ),
        &token,
    );
    assert!(short["points"].as_array().unwrap().is_empty());
    assert!(short["resets"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn quota_ingest_isolates_unsupported_events_and_rejects_bad_schema() {
    let dir = tempfile::tempdir().unwrap();
    let (base, _db) = spawn_hub(dir.path()).await;
    let account = hash_codex_account_id("acct-synthetic-isolated")
        .as_str()
        .to_string();
    let now = Utc::now();
    let valid = quota_event(
        "blake3:quota-isolated-valid",
        &QuotaSpec {
            account: &account,
            node: "node-isolated",
            plan: "plus",
            window: 300,
            used: 1_000,
            resets: Some(now + Duration::hours(1)),
            observed: now,
        },
    );
    let unsupported = json!({
        "kind": "unsupported",
        "event_id": "blake3:unsupported-event",
        "payload": {}
    });
    let response = upload_batch(&base, "batch-isolated", vec![valid, unsupported]);
    assert_eq!(response["ok"], false);
    assert_eq!(response["accepted"].as_array().unwrap().len(), 1);
    assert_eq!(response["failed"].as_array().unwrap().len(), 1);
    let token = admin_token(&base);
    let list = get_json(&format!("{base}/api/v1/quota/accounts"), &token);
    assert_eq!(list["accounts"].as_array().unwrap().len(), 1);

    let mut invalid_payload = quota_event(
        "blake3:quota-isolated-invalid",
        &QuotaSpec {
            account: &account,
            node: "node-isolated",
            plan: "plus",
            window: 300,
            used: 1_001,
            resets: Some(now + Duration::hours(1)),
            observed: now,
        },
    );
    invalid_payload["payload"]["used_percent_bp"] = json!(10_001);
    let batch = json!({
        "schema_version": 1,
        "batch_id": "batch-invalid-quota",
        "node_id": "batch-node",
        "collector_id": "collector-batch-node",
        "agent_version": "0.1.0",
        "events": [invalid_payload],
    });
    let error = ureq::post(&format!("{base}/api/v1/events/batch"))
        .set("Authorization", "Bearer testtok")
        .send_json(batch)
        .unwrap_err();
    assert!(matches!(error, ureq::Error::Status(400, _)));
}

#[test]
fn quota_archive_removes_old_states_and_orphan_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_db(dir.path());
    let old = Utc::now() - Duration::days(60);
    let recent = Utc::now() - Duration::days(1);
    let old_account = hash_codex_account_id("acct-synthetic-old")
        .as_str()
        .to_string();
    let current_account = hash_codex_account_id("acct-synthetic-current")
        .as_str()
        .to_string();

    for (account, node, window, used, observed) in [
        (&current_account, "node-old", 300, 1_000, old),
        (&current_account, "node-new", 300, 2_000, recent),
        (&old_account, "node-old", 10_080, 3_000, old),
    ] {
        db.upsert_quota_snapshot(&json!({
            "client_id": "codex",
            "account_key": account,
            "node_id": node,
            "source_id": format!("source-{node}"),
            "limit_id": "codex",
            "plan_type": "plus",
            "window_minutes": window,
            "used_percent_bp": used,
            "resets_at": null,
            "observed_at": observed.to_rfc3339(),
        }))
        .unwrap();
    }
    archive::set_policy(&db, true, 7).unwrap();
    let report = archive::run(&db).unwrap();
    assert!(!report.skipped);
    assert!(report.deleted > 0);
    assert_eq!(
        count_account(
            &db,
            "SELECT COUNT(*) FROM quota_accounts WHERE account_key = ?1",
            &old_account,
        ),
        0
    );
    assert_eq!(
        count_account(
            &db,
            "SELECT COUNT(*) FROM quota_accounts WHERE account_key = ?1",
            &current_account,
        ),
        1
    );
    assert_eq!(
        count_account(
            &db,
            "SELECT COUNT(*) FROM quota_window_states WHERE account_key = ?1 AND used_percent_bp = 1000",
            &current_account,
        ),
        0
    );
    assert_eq!(
        count_account(
            &db,
            "SELECT COUNT(*) FROM quota_window_states WHERE account_key = ?1",
            &current_account,
        ),
        1
    );
    assert_eq!(
        count_account(
            &db,
            "SELECT COUNT(*) FROM quota_reporting_nodes WHERE account_key = ?1 AND node_id = 'node-old'",
            &current_account,
        ),
        0
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn demo_seeds_shared_and_independent_quota_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_db(dir.path());
    demo::seed_demo(&db).unwrap();
    let base = spawn_hub_with_db(dir.path(), db).await;
    let token = admin_token(&base);
    let shared = hash_codex_account_id("demo-account-shared")
        .as_str()
        .to_string();
    let other = hash_codex_account_id("demo-account-other")
        .as_str()
        .to_string();
    let list = get_json(&format!("{base}/api/v1/quota/accounts"), &token);
    let accounts = list["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 2);
    assert!(!list.to_string().contains("demo-account-shared"));
    assert!(!list.to_string().contains("demo-account-other"));

    let shared_account = accounts
        .iter()
        .find(|a| a["id"] == shared.as_str())
        .unwrap();
    assert_eq!(shared_account["reporting_node_count"], 2);
    let shared_windows: Vec<i64> = shared_account["windows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["window_minutes"].as_i64().unwrap())
        .collect();
    assert!(shared_windows.contains(&300));
    assert!(shared_windows.contains(&10_080));

    let other_account = accounts.iter().find(|a| a["id"] == other.as_str()).unwrap();
    assert_eq!(other_account["reporting_node_count"], 1);
    let other_windows: Vec<i64> = other_account["windows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["window_minutes"].as_i64().unwrap())
        .collect();
    assert_eq!(other_windows, vec![10_080]);

    let shared_history = get_json(
        &format!(
            "{base}/api/v1/quota/accounts/{shared}/history?limit_id=codex&window_minutes=300&days=30"
        ),
        &token,
    );
    assert_eq!(shared_history["resets"][0]["kind"], "scheduled");
    let other_history = get_json(
        &format!(
            "{base}/api/v1/quota/accounts/{other}/history?limit_id=codex&window_minutes=10080&days=30"
        ),
        &token,
    );
    assert_eq!(other_history["resets"][0]["kind"], "early");
}
