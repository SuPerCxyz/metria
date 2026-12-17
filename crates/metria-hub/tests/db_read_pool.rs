//! A 阶段：只读连接池与 WAL 读写分离。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier};
use std::time::{Duration, Instant};

use axum::body::{to_bytes, Body};
use axum::extract::Request;
use axum::middleware::{from_fn, Next};
use metria_hub::api::{app_router, AppState, SseHub};
use metria_hub::config::HubConfig;
use metria_hub::db::HubDb;
use metria_protocol::UploadResponse;
use serde_json::{json, Value};

fn test_cfg(dir: &std::path::Path) -> HubConfig {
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

fn test_db(tag: &str) -> HubDb {
    let dir = std::env::temp_dir().join(format!("metria-readpool-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = HubDb::open(&test_cfg(&dir)).unwrap();
    db.apply_migrations().unwrap();
    db
}

#[test]
fn read_pool_is_query_only_and_falls_back_before_init() {
    let db = test_db("query-only");
    // 未初始化时回退写连接，旧测试与旧调用仍可用。
    let fallback = db.read_conn();
    let mode: i64 = fallback
        .query_row("PRAGMA query_only", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, 0, "回退写连接时 query_only 为 0");
    drop(fallback);

    db.init_read_pool().unwrap();
    assert!((2..=4).contains(&db.read_pool_size()));
    let pooled = db.read_conn();
    let mode: i64 = pooled
        .query_row("PRAGMA query_only", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, 1, "读池连接必须 query_only");
}

#[test]
fn reader_is_not_blocked_by_writer_transaction() {
    let db = test_db("writer-lock");
    db.init_read_pool().unwrap();
    let mut writer = db.conn();
    let tx = writer.transaction().unwrap();
    tx.execute(
        "INSERT INTO settings (key, value, updated_at) VALUES ('readpool-test', '1', '2026-01-01T00:00:00Z')",
        [],
    )
    .unwrap();

    let started = Instant::now();
    let reader = db.read_conn();
    let count: i64 = reader
        .query_row(
            "SELECT COUNT(*) FROM settings WHERE key = 'readpool-test'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let elapsed = started.elapsed();
    // 未提交的写入对读连接不可见，但读连接不得等待 writer 事务释放。
    assert_eq!(count, 0);
    assert!(
        elapsed < Duration::from_secs(2),
        "读查询被 writer 事务阻塞: {elapsed:?}"
    );
    drop(reader);
    drop(tx);
    drop(writer);
}

#[test]
fn reader_uses_any_idle_slot_even_after_pool_fills() {
    for initially_full in [false, true] {
        let db = test_db(if initially_full { "full" } else { "idle" });
        db.init_read_pool().unwrap();
        let mut held: Vec<_> = (0..db.read_pool_size()).map(|_| db.read_conn()).collect();
        // 下一次分配从 0 开始。只释放末尾的连接，确保没有被第一个锁挡住。
        if !initially_full {
            held.pop();
        }
        let (tx, rx) = mpsc::channel();
        let other = db.clone();
        let reader = std::thread::spawn(move || {
            let guard = other.read_conn();
            tx.send(matches!(guard, metria_hub::db::ReadConn::Pooled(_)))
                .unwrap();
        });
        if initially_full {
            assert!(rx.recv_timeout(Duration::from_millis(40)).is_err());
            held.pop();
        }
        let got = rx.recv_timeout(Duration::from_secs(1));
        drop(held);
        reader.join().unwrap();
        assert_eq!(got, Ok(true));
    }
}

#[test]
fn poisoned_reader_does_not_hide_an_idle_reader() {
    let db = test_db("poison");
    db.init_read_pool().unwrap();
    let other = db.clone();
    assert!(std::thread::spawn(move || {
        let _guard = other.read_conn();
        panic!("poison one reader");
    })
    .join()
    .is_err());
    for _ in 0..db.read_pool_size() {
        assert!(matches!(
            db.read_conn(),
            metria_hub::db::ReadConn::Pooled(_)
        ));
    }
}

#[test]
fn ten_concurrent_queries_use_the_read_pool() {
    let db = test_db("concurrent");
    db.init_read_pool().unwrap();
    let db = Arc::new(db);

    let query =
        "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 50000) \
                 SELECT COUNT(*) FROM cnt";
    let single = {
        let started = Instant::now();
        let c = db.read_conn();
        let _: i64 = c.query_row(query, [], |r| r.get(0)).unwrap();
        started.elapsed()
    };

    let barrier = Arc::new(Barrier::new(10));
    let started = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..10 {
            let db = Arc::clone(&db);
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                barrier.wait();
                let c = db.read_conn();
                let _: i64 = c.query_row(query, [], |r| r.get(0)).unwrap();
            });
        }
    });
    let parallel = started.elapsed();
    println!("single={single:?} parallel10={parallel:?}");
    // 10 个查询、4 条只读连接：串行会接近 10×single，这里应明显低于该上界。
    assert!(
        parallel < single * 8,
        "并发读未复用连接池: single={single:?}, parallel={parallel:?}"
    );
}

#[test]
fn read_pool_init_is_idempotent() {
    let db = test_db("idempotent");
    db.init_read_pool().unwrap();
    db.init_read_pool().unwrap();
    assert!((2..=4).contains(&db.read_pool_size()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn healthz_stays_responsive_during_long_query() {
    let dir = std::env::temp_dir().join(format!("metria-readpool-health-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = test_cfg(&dir);
    let db = HubDb::open(&cfg).unwrap();
    db.apply_migrations().unwrap();
    db.init_read_pool().unwrap();

    let state = AppState {
        db: db.clone(),
        cfg,
        sse: SseHub::new(),
        sessions: Default::default(),
        oidc: Default::default(),
        collector_token: None,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app_router(state)).await;
    });

    let barrier = Arc::new(Barrier::new(2));
    let worker_barrier = Arc::clone(&barrier);
    let worker_db = db.clone();
    let long_query = std::thread::spawn(move || {
        worker_barrier.wait();
        let c = worker_db.read_conn();
        let _: i64 = c
            .query_row(
                "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 500000) \
                 SELECT COUNT(*) FROM cnt",
                [],
                |r| r.get(0),
            )
            .unwrap();
    });
    barrier.wait();

    let started = Instant::now();
    let status = ureq::get(&format!("http://{addr}/healthz"))
        .call()
        .unwrap()
        .status();
    let elapsed = started.elapsed();
    assert_eq!(status, 200);
    assert!(
        elapsed < Duration::from_secs(2),
        "/healthz 被长查询阻塞: {elapsed:?}"
    );
    long_query.join().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bootstrap_uploads_leave_workers_available() {
    verify_upload_isolation(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registered_uploads_leave_workers_available() {
    verify_upload_isolation(true).await;
}

async fn verify_upload_isolation(registered: bool) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_cfg(dir.path());
    let db = HubDb::open(&cfg).unwrap();
    db.apply_migrations().unwrap();
    db.init_read_pool().unwrap();
    let token = "upload-isolation-test";
    let (collector, _) = db
        .register_node_collector(
            "test-node",
            "test-node",
            None,
            None,
            "test",
            1,
            chrono::Utc::now(),
        )
        .unwrap();
    if registered {
        db.upsert_collector_token(&collector, token).unwrap();
    }

    let app = app_router(AppState {
        db: db.clone(),
        cfg,
        sse: SseHub::new(),
        sessions: Default::default(),
        oidc: Default::default(),
        collector_token: (!registered).then(|| token.into()),
    });
    let (entered, uploads_seen) = mpsc::channel();
    let (arrived, arrivals) = mpsc::channel();
    let batch_count = Arc::new(AtomicUsize::new(0));
    let start_uploads = Arc::new(tokio::sync::Semaphore::new(0));
    let upload_gate = start_uploads.clone();
    let app = app.layer(from_fn(move |req: Request, next: Next| {
        let entered = entered.clone();
        let arrived = arrived.clone();
        let batch_count = batch_count.clone();
        let upload_gate = upload_gate.clone();
        async move {
            if req.uri().path() != "/api/v1/events/batch" {
                return next.run(req).await;
            }
            let (parts, body) = req.into_parts();
            let bytes = to_bytes(body, 16 * 1024).await.unwrap();
            if batch_count.fetch_add(1, Ordering::Relaxed) < 2 {
                // 测试线程从 worker 外同时放行两个完整请求。
                let _ = arrived.send(());
                upload_gate.acquire().await.unwrap().forget();
                let _ = entered.send(());
            }
            next.run(Request::from_parts(parts, Body::from(bytes)))
                .await
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (locked, writer_ready) = mpsc::channel();
    let (release_writer, release) = mpsc::channel();
    let writer_db = db.clone();
    let writer = std::thread::spawn(move || {
        let _guard = writer_db.conn();
        locked.send(()).unwrap();
        // 系统线程独立释放，测试失败时也不依赖 Tokio worker 恢复。
        release.recv_timeout(Duration::from_secs(4)).is_ok()
    });
    writer_ready.recv_timeout(Duration::from_secs(2)).unwrap();
    let client = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(5))
        .build();
    let upload = |batch| {
        client
            .post(&format!("{base}/api/v1/events/batch"))
            .set("Authorization", &format!("Bearer {token}"))
            .send_json(batch)
            .unwrap()
    };
    std::thread::scope(|scope| {
        let first = scope.spawn(|| upload(upload_fixture(&collector, 1)));
        let second = scope.spawn(|| upload(upload_fixture(&collector, 2)));
        for _ in 0..2 {
            arrivals.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        start_uploads.add_permits(2);
        for _ in 0..2 {
            uploads_seen.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        let started = Instant::now();
        let health = ureq::AgentBuilder::new()
            .timeout(Duration::from_millis(500))
            .build()
            .get(&format!("{base}/healthz"))
            .call()
            .map(|response| response.status());
        let elapsed = started.elapsed();
        release_writer.send(()).unwrap();
        assert!(writer.join().unwrap(), "健康探针应在写连接限时前完成");
        println!("registered={registered}, healthz while writer held: {elapsed:?}");
        for (index, handle) in [first, second].into_iter().enumerate() {
            let response = handle.join().unwrap();
            assert_eq!(response.status(), 200);
            let ack: UploadResponse = response.into_json().unwrap();
            assert_eq!(ack.batch_id, format!("upload-{}", index + 1));
            assert_eq!(ack.accepted, vec![format!("event-{}", index + 1)]);
            assert!(ack.ok && ack.failed.is_empty() && ack.duplicate.is_empty());
        }
        assert_eq!(
            health.ok(),
            Some(200),
            "/healthz 在写连接释放前未响应，已等 {elapsed:?}"
        );
    });
    let retry: UploadResponse = upload(upload_fixture(&collector, 1)).into_json().unwrap();
    assert_eq!(retry.duplicate, vec!["event-1"]);
    assert!(retry.ok && retry.accepted.is_empty());
    assert_eq!(db.count("model_calls"), 2);
    let rolled_up_calls: i64 = db
        .read_conn()
        .query_row(
            "SELECT SUM(model_call_count) FROM hourly_rollups",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rolled_up_calls, 2);
}

fn upload_fixture(collector: &str, number: u32) -> Value {
    let call_id = format!("call-{number}");
    json!({
        "schema_version": 1,
        "batch_id": format!("upload-{number}"),
        "node_id": "test-node",
        "collector_id": collector,
        "agent_version": "test",
        "events": [{
            "kind": "call",
            "event_id": format!("event-{number}"),
            "payload": {
                "id": call_id,
                "source_call_id": call_id,
                "node_id": "test-node",
                "collector_id": collector,
                "source_id": "test-source",
                "client_id": "codex",
                "started_at": chrono::Utc::now().to_rfc3339(),
                "status": "success",
                "input_tokens": 7,
            },
        }],
    })
}
