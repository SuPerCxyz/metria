//! Hub 存储层：连接管理、repository 方法与 ingest 落库。
//!
//! 会话引用统一为规范键 `{node_id}:{source_session_id}`，保证幂等与跨表 join。
//! 所有事件 insert 方法返回 `bool`（是否新插入），用于幂等与 rollup 判定。

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use metria_storage::rusqlite::{params, Connection, OptionalExtension};
use metria_storage::StorageError;
use serde_json::Value;

use crate::config::HubConfig;

pub mod pricing;
pub mod quota;
pub mod traffic;

/// 只读连接池：轮转起点，跳过忙连接。
#[derive(Debug)]
struct ReadPool {
    conns: Vec<Mutex<Connection>>,
    next: AtomicUsize,
}

impl ReadPool {
    fn acquire(&self) -> Option<ReadConn<'_>> {
        let start = self.next.fetch_add(1, Ordering::Relaxed) % self.conns.len();
        // 保留 ReadConn 的 MutexGuard 接口。仅全部繁忙时退避，再检查整个池，
        // 避免排在长查询后面，也避免热循环占用一个核心。
        let mut delay = Duration::from_micros(100);
        loop {
            let mut busy = false;
            for slot in self.conns[start..].iter().chain(&self.conns[..start]) {
                match slot.try_lock() {
                    Ok(c) => return Some(ReadConn::Pooled(c)),
                    Err(std::sync::TryLockError::WouldBlock) => busy = true,
                    Err(std::sync::TryLockError::Poisoned(_)) => continue,
                }
            }
            if !busy {
                return None;
            }
            std::thread::sleep(delay);
            delay = (delay * 2).min(Duration::from_millis(2));
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ReadConnectionTiming {
    pub wait: Duration,
    pub acquisitions: usize,
    pub writer_fallbacks: usize,
}

thread_local! {
    static READ_CONNECTION_TIMING: Cell<Option<ReadConnectionTiming>> = const { Cell::new(None) };
}

/// 一次同步请求内汇总取连接耗时，阻塞线程复用时恢复上一层状态。
pub(crate) fn measure_read_connections<T>(work: impl FnOnce() -> T) -> (T, ReadConnectionTiming) {
    struct Restore(Option<ReadConnectionTiming>);
    impl Drop for Restore {
        fn drop(&mut self) {
            READ_CONNECTION_TIMING.set(self.0);
        }
    }

    let _restore = Restore(READ_CONNECTION_TIMING.replace(Some(ReadConnectionTiming::default())));
    let result = work();
    (result, READ_CONNECTION_TIMING.get().unwrap_or_default())
}

/// 查询连接：优先使用只读池，池未初始化时回退写连接。
#[derive(Debug)]
pub enum ReadConn<'a> {
    Pooled(std::sync::MutexGuard<'a, Connection>),
    Writer(std::sync::MutexGuard<'a, Connection>),
}

impl Deref for ReadConn<'_> {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Pooled(c) => c,
            Self::Writer(c) => c,
        }
    }
}

/// Hub 数据库。
#[derive(Debug, Clone)]
pub struct HubDb {
    conn: Arc<Mutex<Connection>>,
    /// 只读连接池；迁移完成后显式初始化，未初始化时查询回退写连接。
    read_pool: Arc<OnceLock<ReadPool>>,
    db_path: Arc<PathBuf>,
    read_pool_size: usize,
    busy_timeout_ms: u64,
    /// 串行化 rollup 重建：同一时间只允许一个重建任务执行。
    rebuild_lock: Arc<Mutex<()>>,
    /// 进程退出时取消正在进行的性能预聚合重建。
    rebuild_cancel: Arc<AtomicBool>,
    /// 测试用：统计会话聚合刷新次数，验证批次内每会话只刷新一次。
    #[cfg(test)]
    refresh_agg_calls: Arc<AtomicUsize>,
    /// 测试用：统计全量性能预聚合重建次数。
    #[cfg(test)]
    full_rebuilds: Arc<AtomicUsize>,
}

/// 可安全返回给 Web 的用户资料。
#[derive(Debug, Clone)]
pub struct UserProfile {
    pub username: String,
    pub display_name: Option<String>,
    pub avatar_text: Option<String>,
    pub avatar_color: String,
    pub avatar_url: Option<String>,
    pub role: String,
}

/// 一条报告发送记录。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ReportSendRow {
    pub kind: String,
    pub period: String,
    pub channel: String,
    pub status: String,
    pub detail: Option<String>,
    pub created_at: String,
}

const REPORT_HISTORY_LIMIT: i64 = 30;

/// 单次调用时长软上限：超过即视为口径异常，入库时降级为 NULL。
///
/// 生产实测 >24h 仅 8 条（最长 24.2h，全部由 turn 起点虚增造成），而真实模型调用
/// 不可能跨天（正确实现的 codex 最大 40 分钟）。降级而非拒收整批，兼顾零侵入与
/// 数据诚实（缺失用 `null`、禁止填 0、不得用「observed」掩盖不可信时长）。
const MAX_CALL_DURATION_MS: i64 = 24 * 60 * 60 * 1000;

/// 运维表保留策略（键值驱动，默认值由 `migrations/021_table_retention.sql` 写入）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicy {
    /// 上传批次保留小时数：该表只写不读，保留过久只会堆行。
    pub upload_batch_retention_hours: i64,
    /// 被后续重计价覆盖的计价匹配历史保留天数；0 表示每个用量行只留最新一条。
    pub pricing_match_history_days: i64,
}

impl RetentionPolicy {
    pub const DEFAULT_UPLOAD_BATCH_HOURS: i64 = 24;
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            upload_batch_retention_hours: Self::DEFAULT_UPLOAD_BATCH_HOURS,
            pricing_match_history_days: 0,
        }
    }
}

/// 一次运维表清理的结果。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PruneReport {
    pub upload_batches_deleted: i64,
    pub pricing_matches_deleted: i64,
    /// 是否已清理到没有可删行；false 表示触及单轮批次上限，下轮继续。
    pub finished: bool,
}

impl PruneReport {
    pub fn deleted(&self) -> i64 {
        self.upload_batches_deleted + self.pricing_matches_deleted
    }
}

/// 键名常量，供维护任务与系统信息接口共用。
pub const KEY_UPLOAD_BATCH_RETENTION_HOURS: &str = "upload_batch_retention_hours";
pub const KEY_PRICING_MATCH_HISTORY_DAYS: &str = "pricing_match_history_days";
pub const KEY_LAST_CLEANUP_AT: &str = "table_last_cleanup_at";
pub const KEY_LAST_CLEANUP_DELETED: &str = "table_last_cleanup_deleted";
pub const KEY_TOTAL_CLEANUP_DELETED: &str = "table_total_cleanup_deleted";

/// 单批删除行数：保证单个事务有界，不长时间持锁。
const PRUNE_BATCH: i64 = 50_000;
/// 单轮维护最多批次数（200 万行），超出留给下一轮。
const PRUNE_MAX_ROUNDS: usize = 40;
/// 空闲页占比超过该百分比且空闲页数超过下限时启动 VACUUM（迁移删行后首启即命中）。
///
/// 只看占比会让刚建好的小库（例如迁移 `015` 建表后 DROP 留下 1 个空闲页、总页数个位数）
/// 误判为需要回收，因此同时要求绝对页数达到 [`VACUUM_MIN_FREE_PAGES`]。
const VACUUM_FREE_PAGE_PERCENT: i64 = 20;
/// 触发 VACUUM 所需的最小空闲页数（256KiB，按 4KiB 页计）。
const VACUUM_MIN_FREE_PAGES: i64 = 64;

impl HubDb {
    pub fn open(cfg: &HubConfig) -> Result<Self, StorageError> {
        let path = cfg
            .sqlite_path()
            .map_err(|e| StorageError::Open(e.to_string()))?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(StorageError::Io)?;
            }
        }
        let conn = metria_storage::open(&path, &metria_storage::DbOptions::default())?;
        let read_pool_size = std::env::var("METRIA_DB_READ_CONNECTIONS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|n| n.clamp(2, 4))
            .unwrap_or(4);
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            read_pool: Arc::new(OnceLock::new()),
            db_path: Arc::new(path),
            read_pool_size,
            busy_timeout_ms: metria_storage::DbOptions::default().busy_timeout_ms,
            rebuild_lock: Arc::new(Mutex::new(())),
            rebuild_cancel: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            refresh_agg_calls: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            full_rebuilds: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// 在迁移完成后初始化只读连接池；重复调用为空操作。
    ///
    /// 只读连接使用普通打开 + `query_only=ON`，不修改 `journal_mode`；
    /// WAL 模式下的读连接仍能访问 `-wal`/`-shm`，由 SQLite 保证快照一致性。
    pub fn init_read_pool(&self) -> Result<(), StorageError> {
        if self.read_pool.get().is_some() {
            return Ok(());
        }
        let mut conns = Vec::with_capacity(self.read_pool_size);
        for _ in 0..self.read_pool_size {
            let conn = Connection::open(self.db_path.as_path())
                .map_err(|e| StorageError::Open(e.to_string()))?;
            conn.busy_timeout(Duration::from_millis(self.busy_timeout_ms))
                .map_err(|e| StorageError::Open(e.to_string()))?;
            conn.pragma_update(None, "query_only", true)
                .map_err(|e| StorageError::Open(e.to_string()))?;
            conn.pragma_update(None, "foreign_keys", true)
                .map_err(|e| StorageError::Open(e.to_string()))?;
            conns.push(Mutex::new(conn));
        }
        let pool = ReadPool {
            conns,
            next: AtomicUsize::new(0),
        };
        // 并发初始化时只保留先设置成功的池，其余连接随 Err 丢弃。
        let _ = self.read_pool.set(pool);
        Ok(())
    }

    /// 只读查询连接；未初始化读池或所有读连接均被 poison 时回退写连接，保证旧测试可用。
    pub fn read_conn(&self) -> ReadConn<'_> {
        let started = READ_CONNECTION_TIMING.get().map(|_| Instant::now());
        let connection = self.read_pool.get().and_then(ReadPool::acquire);
        let connection = connection.unwrap_or_else(|| ReadConn::Writer(self.conn()));
        if let Some(started) = started {
            if let Some(mut timing) = READ_CONNECTION_TIMING.get() {
                timing.wait += started.elapsed();
                timing.acquisitions += 1;
                timing.writer_fallbacks += usize::from(matches!(connection, ReadConn::Writer(_)));
                READ_CONNECTION_TIMING.set(Some(timing));
            }
        }
        connection
    }

    /// 在只读连接上执行闭包，便于只读 handler 统一取池。
    pub fn with_read<T>(&self, f: impl FnOnce(&Connection) -> T) -> T {
        let c = self.read_conn();
        f(&c)
    }

    /// 当前读池大小（未初始化时仍返回配置值）。
    pub fn read_pool_size(&self) -> usize {
        self.read_pool_size
    }

    /// 阻塞获取重建锁（启动时的全量修复使用）。
    pub fn rebuild_guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.rebuild_lock.lock().expect("rebuild lock poisoned")
    }

    /// 尝试获取重建锁；已有重建在跑时返回 None（周期任务使用，避免与全量重建互相删写）。
    pub fn try_rebuild_guard(&self) -> Option<std::sync::MutexGuard<'_, ()>> {
        self.rebuild_lock.try_lock().ok()
    }

    /// 请求取消正在进行的性能预聚合重建（进程退出时调用）。
    pub fn cancel_rebuild(&self) {
        self.rebuild_cancel.store(true, Ordering::Relaxed);
    }

    /// 重置取消标志（测试与下一次显式重建使用）。
    pub fn reset_rebuild_cancel(&self) {
        self.rebuild_cancel.store(false, Ordering::Relaxed);
    }

    /// 当前重建是否已被取消。
    pub fn is_rebuild_cancelled(&self) -> bool {
        self.rebuild_cancel.load(Ordering::Relaxed)
    }

    /// 测试用：记录一次全量性能预聚合重建。
    #[cfg(test)]
    pub(crate) fn note_full_rebuild(&self) {
        self.full_rebuilds.fetch_add(1, Ordering::Relaxed);
    }

    /// 测试用：本库全量重建次数。
    #[cfg(test)]
    pub(crate) fn full_rebuild_count(&self) -> usize {
        self.full_rebuilds.load(Ordering::Relaxed)
    }

    /// 测试用：重置全量重建计数。
    #[cfg(test)]
    pub(crate) fn reset_full_rebuild_count(&self) {
        self.full_rebuilds.store(0, Ordering::Relaxed);
    }

    pub fn apply_migrations(&self) -> Result<Vec<i64>, StorageError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StorageError::Query("lock".into()))?;
        metria_storage::migrate_embedded(&mut conn, None)
    }

    pub fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("hub db lock poisoned")
    }

    pub fn quick_check(&self) -> Result<(), StorageError> {
        let c = self.conn();
        metria_storage::quick_check(&c)
    }

    /// 执行 WAL checkpoint（TRUNCATE），回收 WAL 文件。
    pub fn wal_checkpoint(&self) -> Result<(), StorageError> {
        let c = self.conn();
        metria_storage::wal_checkpoint(&c)
    }

    /// 执行 incremental_vacuum，回收空闲页（§9）。阈值由 caller 决定。
    ///
    /// 仅当库处于 `auto_vacuum=INCREMENTAL` 时有效；历史库由 [`Self::compact_if_needed`]
    /// 在首次升级时切换，否则该调用是空操作。
    pub fn incremental_vacuum(&self) -> Result<(), StorageError> {
        let c = self.conn();
        c.execute_batch("PRAGMA incremental_vacuum")
            .map_err(StorageError::from)?;
        Ok(())
    }

    /// 读取运维表保留策略；键缺失或非法时回落到默认值。
    pub fn retention_policy(&self) -> Result<RetentionPolicy, StorageError> {
        let read = |key: &str, default: i64| -> Result<i64, StorageError> {
            match self.setting_get(key)? {
                Some(v) => match v.trim().parse::<i64>() {
                    Ok(n) if n >= 0 => Ok(n),
                    _ => Ok(default),
                },
                None => Ok(default),
            }
        };
        Ok(RetentionPolicy {
            upload_batch_retention_hours: read(
                KEY_UPLOAD_BATCH_RETENTION_HOURS,
                RetentionPolicy::DEFAULT_UPLOAD_BATCH_HOURS,
            )?,
            pricing_match_history_days: read(KEY_PRICING_MATCH_HISTORY_DAYS, 0)?,
        })
    }

    /// 有界增量清理运维表，返回本次删除行数与是否已清理干净。
    ///
    /// 上传批次按保留小时数删除（该表全仓库无读路径）；计价匹配按覆盖关系删除，
    /// 永远保留每个 `usage_event` 的最新一条，保证 `calculated_cost` 仍可追溯。
    /// 每批固定 LIMIT，单轮最多 [`PRUNE_MAX_ROUNDS`] 批，避免长事务与持续写入追不上。
    pub fn prune_operational_tables(&self) -> Result<PruneReport, StorageError> {
        let policy = self.retention_policy()?;
        let upload_cutoff = (Utc::now()
            - chrono::Duration::hours(policy.upload_batch_retention_hours))
        .to_rfc3339();
        let pricing_cutoff = (policy.pricing_match_history_days > 0).then(|| {
            (Utc::now() - chrono::Duration::days(policy.pricing_match_history_days)).to_rfc3339()
        });
        // 关联列 usage_event_id 走 idx_pricing_matches_usage，不产生无索引相关子查询。
        let pricing_sql = match &pricing_cutoff {
            Some(_) => {
                "DELETE FROM pricing_matches WHERE id IN (
                 SELECT m.id FROM pricing_matches m
                 WHERE m.calculated_at < ?1
                   AND EXISTS (SELECT 1 FROM pricing_matches p
                               WHERE p.usage_event_id = m.usage_event_id
                                 AND (p.calculated_at > m.calculated_at
                                   OR (p.calculated_at = m.calculated_at AND p.id > m.id)))
                 LIMIT ?2)"
            }
            None => {
                "DELETE FROM pricing_matches WHERE id IN (
                 SELECT m.id FROM pricing_matches m
                 WHERE EXISTS (SELECT 1 FROM pricing_matches p
                               WHERE p.usage_event_id = m.usage_event_id
                                 AND (p.calculated_at > m.calculated_at
                                   OR (p.calculated_at = m.calculated_at AND p.id > m.id)))
                 LIMIT ?1)"
            }
        };

        let mut report = PruneReport::default();
        for _ in 0..PRUNE_MAX_ROUNDS {
            let (up, pm) = {
                let c = self.conn();
                let up = c.execute(
                    "DELETE FROM upload_batches WHERE rowid IN (
                       SELECT rowid FROM upload_batches WHERE received_at < ?1 LIMIT ?2)",
                    params![upload_cutoff, PRUNE_BATCH],
                )? as i64;
                let pm = match &pricing_cutoff {
                    Some(cut) => c.execute(pricing_sql, params![cut, PRUNE_BATCH])? as i64,
                    None => c.execute(pricing_sql, params![PRUNE_BATCH])? as i64,
                };
                (up, pm)
            };
            report.upload_batches_deleted += up;
            report.pricing_matches_deleted += pm;
            if up == 0 && pm == 0 {
                report.finished = true;
                break;
            }
        }

        self.record_prune(report)?;
        Ok(report)
    }

    /// 记录一次清理结果（本次行数 + 累计行数 + 时间），供系统信息接口回传。
    ///
    /// 一行都没删时不写：否则「最近清理时间」会退化成「最近一次任务运行时间」，
    /// `last_cleanup_deleted` 恒为 0，界面读到的就是误导性信息。
    fn record_prune(&self, report: PruneReport) -> Result<(), StorageError> {
        if report.deleted() == 0 {
            return Ok(());
        }
        let total = self
            .setting_get(KEY_TOTAL_CLEANUP_DELETED)?
            .and_then(|v| v.trim().parse::<i64>().ok())
            .unwrap_or(0)
            .saturating_add(report.deleted());
        let now = Utc::now().to_rfc3339();
        self.settings_set_many(&[
            (KEY_LAST_CLEANUP_AT, now),
            (KEY_LAST_CLEANUP_DELETED, report.deleted().to_string()),
            (KEY_TOTAL_CLEANUP_DELETED, total.to_string()),
        ])
    }

    /// 首次升级把历史库切换为 `auto_vacuum=INCREMENTAL` 并回收空闲页。
    ///
    /// `PRAGMA auto_vacuum` 对已建表的库必须靠 `VACUUM` 才生效，否则既有
    /// `incremental_vacuum` 维护调用是空操作、DELETE 也不会缩文件。副本实测 2.4GB 库
    /// 约 10.7s、2362MiB → 1238MiB；新库在建库时已设置，后续启动空闲页占比低直接跳过。
    /// 返回 `Some(回收页数)` 表示执行了 VACUUM，`None` 表示无需处理。
    pub fn compact_if_needed(&self) -> Result<Option<i64>, StorageError> {
        let (auto_vacuum, pages, free) = {
            let c = self.conn();
            let read = |sql: &str| -> Result<i64, StorageError> {
                c.query_row(sql, [], |r| r.get(0))
                    .map_err(StorageError::from)
            };
            (
                read("PRAGMA auto_vacuum")?,
                read("PRAGMA page_count")?,
                read("PRAGMA freelist_count")?,
            )
        };
        if pages > 0
            && auto_vacuum == 2
            && (free < VACUUM_MIN_FREE_PAGES || free * 100 / pages < VACUUM_FREE_PAGE_PERCENT)
        {
            return Ok(None);
        }
        let c = self.conn();
        // 对已建表的库该 PRAGMA 本身不生效，靠紧随其后的 VACUUM 重写库头。
        c.execute_batch("PRAGMA auto_vacuum=INCREMENTAL")
            .map_err(StorageError::from)?;
        c.execute_batch("VACUUM").map_err(StorageError::from)?;
        Ok(Some(free))
    }

    pub fn schema_version(&self) -> Result<i64, StorageError> {
        let c = self.conn();
        metria_storage::migrations::current_version(&c)
    }

    pub fn count(&self, table: &str) -> i64 {
        self.conn()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap_or(0)
    }

    // ---------- 用户账户 ----------

    pub fn user_password_hash(&self, username: &str) -> Result<Option<String>, StorageError> {
        let c = self.conn();
        c.query_row(
            "SELECT password_hash FROM users WHERE username = ?1",
            [username],
            |r| r.get(0),
        )
        .optional()
        .map_err(StorageError::from)
    }

    pub fn user_credentials(&self, username: &str) -> Result<Option<(String, bool)>, StorageError> {
        let c = self.conn();
        c.query_row(
            "SELECT password_hash, must_change_password FROM users WHERE username = ?1",
            [username],
            |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0)),
        )
        .optional()
        .map_err(StorageError::from)
    }

    pub fn user_profile(&self, username: &str) -> Result<Option<UserProfile>, StorageError> {
        let c = self.conn();
        c.query_row(
            "SELECT username, display_name, avatar_text, avatar_color, avatar_url, role FROM users WHERE username = ?1",
            [username],
            |r| {
                Ok(UserProfile {
                    username: r.get(0)?,
                    display_name: r.get(1)?,
                    avatar_text: r.get(2)?,
                    avatar_color: r.get(3)?,
                    avatar_url: r.get(4)?,
                    role: r.get(5)?,
                })
            },
        )
        .optional()
        .map_err(StorageError::from)
    }

    pub fn update_user_profile(
        &self,
        username: &str,
        display_name: Option<&str>,
        avatar_text: Option<&str>,
        avatar_color: &str,
    ) -> Result<bool, StorageError> {
        let c = self.conn();
        let changed = c
            .execute(
                "UPDATE users SET display_name = ?1, avatar_text = ?2, avatar_color = ?3, updated_at = ?4 WHERE username = ?5",
                params![display_name, avatar_text, avatar_color, Utc::now().to_rfc3339(), username],
            )?;
        Ok(changed > 0)
    }

    pub fn update_user_password(
        &self,
        username: &str,
        password_hash: &str,
    ) -> Result<(), StorageError> {
        let c = self.conn();
        let now = Utc::now().to_rfc3339();
        let changed = c.execute(
            "UPDATE users SET password_hash = ?1, must_change_password = 0, updated_at = ?2 WHERE username = ?3",
            params![password_hash, now, username],
        )?;
        if changed == 0 {
            c.execute(
                "INSERT INTO users (id, username, password_hash, must_change_password, role, created_at, updated_at) VALUES (?1, ?2, ?3, 0, 'admin', ?4, ?4)",
                params![format!("user-{username}"), username, password_hash, now],
            )?;
        }
        Ok(())
    }

    /// 确保 OIDC 白名单用户存在（无本地密码，不可用密码登录）。
    ///
    /// 已存在时不覆盖密码与 profile；仅在 display_name 为空时回填 IdP 显示名。
    pub fn ensure_oidc_user(
        &self,
        username: &str,
        display_name: Option<&str>,
        avatar_url: Option<&str>,
    ) -> Result<(), StorageError> {
        let c = self.conn();
        let now = Utc::now().to_rfc3339();
        // 占位 hash 非 PHC 格式：verify_password 解析必失败，等效于禁用本地密码登录
        c.execute(
            "INSERT OR IGNORE INTO users (id, username, password_hash, must_change_password, role, created_at, updated_at) VALUES (?1, ?2, '!oidc-no-local-password', 0, 'admin', ?3, ?3)",
            params![format!("user-{username}"), username, now],
        )
        .map_err(StorageError::from)?;
        if let Some(dn) = display_name.filter(|s| !s.trim().is_empty()) {
            c.execute(
                "UPDATE users SET display_name = ?1, updated_at = ?2 WHERE username = ?3 AND display_name IS NULL",
                params![dn, now, username],
            )
            .map_err(StorageError::from)?;
        }
        c.execute(
            "UPDATE users SET avatar_url = ?1, updated_at = ?2 WHERE username = ?3",
            params![avatar_url, now, username],
        )
        .map_err(StorageError::from)?;
        Ok(())
    }

    // ---------- 设置与报告 ----------

    /// 读取单个设置项。
    pub fn setting_get(&self, key: &str) -> Result<Option<String>, StorageError> {
        let c = self.conn();
        c.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
            r.get(0)
        })
        .optional()
        .map_err(StorageError::from)
    }

    /// 写入单个设置项（upsert）。
    pub fn setting_set(&self, key: &str, value: &str) -> Result<(), StorageError> {
        self.settings_set_many(&[(key, value.to_string())])
    }

    /// 批量写入设置项（单事务）。
    pub fn settings_set_many(&self, pairs: &[(&str, String)]) -> Result<(), StorageError> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        let now = Utc::now().to_rfc3339();
        {
            let mut stmt = tx.prepare(
                "INSERT INTO settings (key, value, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            )?;
            for (k, v) in pairs {
                stmt.execute(params![k, v, now])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// 记录一次报告发送（一个渠道一行）。
    #[allow(clippy::too_many_arguments)]
    pub fn record_report_send(
        &self,
        kind: &str,
        period: &str,
        channel: &str,
        status: &str,
        detail: Option<&str>,
    ) -> Result<(), StorageError> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO report_sends (id, kind, period, channel, status, detail, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![
                metria_core::model::Id::new().as_str().to_string(),
                kind,
                period,
                channel,
                status,
                detail,
                Utc::now().to_rfc3339()
            ],
        )?;
        tx.execute(
            "DELETE FROM report_sends WHERE rowid NOT IN (
                 SELECT rowid FROM report_sends
                 ORDER BY created_at DESC, rowid DESC LIMIT ?1
             )",
            [REPORT_HISTORY_LIMIT],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 某周期是否已成功发送过（用于重启防重发）。
    pub fn report_period_sent(&self, kind: &str, period: &str) -> Result<bool, StorageError> {
        let c = self.conn();
        let n: i64 = c.query_row(
            "SELECT COUNT(*) FROM report_sends WHERE kind = ?1 AND period = ?2 AND status = 'success'",
            params![kind, period],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    /// 是否已经尝试过该周期，失败后也不再自动重试。
    pub fn report_period_attempted(&self, kind: &str, period: &str) -> Result<bool, StorageError> {
        let n: i64 = self.conn().query_row(
            "SELECT COUNT(*) FROM report_sends WHERE kind = ?1 AND period = ?2",
            params![kind, period],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    /// 最近发送记录（按时间倒序）。
    pub fn recent_report_sends(&self, limit: i64) -> Result<Vec<ReportSendRow>, StorageError> {
        let c = self.conn();
        let mut stmt = c.prepare(
            "SELECT kind, period, channel, status, detail, created_at FROM report_sends ORDER BY created_at DESC LIMIT ?1",
        )?;
        let rows = stmt
            .query_map([limit], |r| {
                Ok(ReportSendRow {
                    kind: r.get(0)?,
                    period: r.get(1)?,
                    channel: r.get(2)?,
                    status: r.get(3)?,
                    detail: r.get(4)?,
                    created_at: r.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 全部已登录/已存在的用户名（用于收件人解析回退）。
    pub fn usernames(&self) -> Result<Vec<String>, StorageError> {
        let c = self.conn();
        let mut stmt = c.prepare("SELECT username FROM users ORDER BY created_at")?;
        let rows = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(rows)
    }

    // ---------- 身份 ----------

    #[allow(clippy::too_many_arguments)]
    pub fn register_node_collector(
        &self,
        node_id: &str,
        node_name: &str,
        platform: Option<&str>,
        arch: Option<&str>,
        agent_version: &str,
        protocol_version: u32,
        now: DateTime<Utc>,
    ) -> Result<(String, bool), StorageError> {
        let c = self.conn();
        let ts = now.to_rfc3339();
        let existed: i64 = c
            .query_row("SELECT COUNT(*) FROM nodes WHERE id = ?1", [node_id], |r| {
                r.get(0)
            })
            .map_err(StorageError::from)?;
        if existed == 0 {
            c.execute(
                "INSERT INTO nodes (id, name, platform, architecture, first_seen_at, last_seen_at, status, created_at, updated_at) VALUES (?1,?2,?3,?4,?5,?5,'online',?5,?5)",
                params![node_id, node_name, platform, arch, ts],
            )
            .map_err(StorageError::from)?;
        } else {
            c.execute(
                "UPDATE nodes SET last_seen_at = ?1, status = 'online', updated_at = ?1 WHERE id = ?2",
                params![ts, node_id],
            )
            .map_err(StorageError::from)?;
        }

        let collector_id = format!("collector-{node_id}");
        let cexists: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM collectors WHERE id = ?1",
                [&collector_id],
                |r| r.get(0),
            )
            .map_err(StorageError::from)?;
        if cexists == 0 {
            c.execute(
                "INSERT INTO collectors (id, node_id, agent_version, protocol_version, started_at, last_heartbeat_at, status, created_at, updated_at) VALUES (?1,?2,?3,?4,?5,?5,'online',?5,?5)",
                params![collector_id, node_id, agent_version, protocol_version, ts],
            )
            .map_err(StorageError::from)?;
        } else {
            c.execute(
                "UPDATE collectors SET agent_version = ?1, last_heartbeat_at = ?2, status = 'online', updated_at = ?2 WHERE id = ?3",
                params![agent_version, ts, collector_id],
            )
            .map_err(StorageError::from)?;
        }
        Ok((collector_id, existed == 0))
    }

    /// Collector token 默认有效期（秒）：7 天。
    pub const TOKEN_TTL_SECONDS: i64 = 7 * 24 * 3600;

    /// 校验 collector token（仅存哈希，检查有效期）。
    pub fn verify_collector_token(&self, token: &str) -> Option<(String, String)> {
        let c = self.conn();
        let hash = blake3_hex(token);
        let now = Utc::now().to_rfc3339();
        c.query_row(
            "SELECT t.collector_id, c.node_id, t.expires_at FROM collector_tokens t JOIN collectors c ON c.id = t.collector_id WHERE t.token_hash = ?1 AND t.status = 'active'",
            [&hash],
            |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<String>>(2)?)),
        )
        .ok()
        .filter(|(_, _, expires_at)| match expires_at {
            None => true, // 迁移前遗留 token 视为永久有效
            Some(exp) => exp.as_str() > now.as_str(),
        })
        .map(|(cid, nid, _)| (cid, nid))
    }

    pub fn upsert_collector_token(
        &self,
        collector_id: &str,
        token: &str,
    ) -> Result<(), StorageError> {
        let c = self.conn();
        let hash = blake3_hex(token);
        let now = Utc::now().to_rfc3339();
        let expires_at =
            (Utc::now() + chrono::Duration::seconds(Self::TOKEN_TTL_SECONDS)).to_rfc3339();
        c.execute(
            "INSERT INTO collector_tokens (id, collector_id, token_hash, status, created_at, expires_at)
             VALUES (?1, ?2, ?3, 'active', ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET status='active', expires_at=excluded.expires_at",
            params![
                format!("tok-{}", &hash[..12]),
                collector_id,
                hash,
                now,
                expires_at
            ],
        )
        .map_err(StorageError::from)?;
        Ok(())
    }

    /// 吊销 collector token（软删除：置为 revoked）。
    pub fn revoke_collector_token(&self, collector_id: &str) -> Result<usize, StorageError> {
        let c = self.conn();
        let n = c
            .execute(
                "UPDATE collector_tokens SET status = 'revoked', revoked_at = ?1
                 WHERE collector_id = ?2 AND status = 'active'",
                params![Utc::now().to_rfc3339(), collector_id],
            )
            .map_err(StorageError::from)?;
        Ok(n)
    }

    /// 列出某 collector 名下全部 Source 游标（无状态轮询采集用）。
    pub fn list_source_cursors(&self, collector_id: &str) -> Vec<(String, String, String)> {
        let c = self.conn();
        let Ok(mut stmt) = c.prepare(
            "SELECT source_id, cursor_json, updated_at FROM source_cursors WHERE collector_id = ?1 ORDER BY source_id",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([collector_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) else {
            return Vec::new();
        };
        rows.flatten().collect()
    }

    /// 幂等 upsert 某 collector 的 Source 游标（Agent 确认上传后推进）。
    pub fn upsert_source_cursors(
        &self,
        collector_id: &str,
        items: &[(String, String)],
        now: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        let c = self.conn();
        let ts = now.to_rfc3339();
        let mut stmt = c
            .prepare(
                "INSERT INTO source_cursors (collector_id, source_id, cursor_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(collector_id, source_id) DO UPDATE SET
                   cursor_json = excluded.cursor_json, updated_at = excluded.updated_at",
            )
            .map_err(StorageError::from)?;
        for (source_id, cursor_json) in items {
            stmt.execute(params![collector_id, source_id, cursor_json, ts])
                .map_err(StorageError::from)?;
        }
        // 游标推进即代表该来源本轮扫描完成，用于数据新鲜度统计。
        if !items.is_empty() {
            let mut touch = c
                .prepare(
                    "UPDATE sources SET last_scan_at = ?1,
                       status = CASE WHEN status = 'missing' THEN 'active' ELSE status END
                     WHERE id = ?2 AND collector_id = ?3",
                )
                .map_err(StorageError::from)?;
            for (source_id, _) in items {
                touch
                    .execute(params![ts, source_id, collector_id])
                    .map_err(StorageError::from)?;
            }
        }
        Ok(())
    }

    /// 记录来源最近一次产生事件的时间（数据新鲜度）。
    ///
    /// 参数为 `(source_id, 事件时间 RFC3339)`：source_id 使用 `sources.id`（原始
    /// path_hash）；调用方在 ingest 批次内用 source 事件把 pseudo source_id 映射回它。
    /// 只前进不后退（按 julianday 比较）。
    pub fn touch_source_events(&self, items: &[(String, String)]) -> Result<(), StorageError> {
        if items.is_empty() {
            return Ok(());
        }
        Self::touch_source_events_with(&self.conn(), items)
    }

    pub(crate) fn touch_source_events_with(
        c: &Connection,
        items: &[(String, String)],
    ) -> Result<(), StorageError> {
        let mut stmt = c
            .prepare(
                "UPDATE sources SET last_event_at =
                     CASE WHEN last_event_at IS NULL
                               OR julianday(last_event_at) < julianday(?1)
                          THEN ?1 ELSE last_event_at END,
                     updated_at = ?1
                 WHERE id = ?2",
            )
            .map_err(StorageError::from)?;
        for (id, ts) in items {
            stmt.execute(params![ts, id]).map_err(StorageError::from)?;
        }
        Ok(())
    }

    /// 用 Agent 上报的当前来源集合同步状态：集合内标记 active，集合外标记 missing。
    pub fn sync_collector_sources(
        &self,
        collector_id: &str,
        source_ids: &[String],
        now: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        Self::sync_collector_sources_with(&self.conn(), collector_id, source_ids, now)
    }

    pub(crate) fn sync_collector_sources_with(
        c: &Connection,
        collector_id: &str,
        source_ids: &[String],
        now: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        if collector_id.is_empty() {
            return Ok(());
        }
        let ts = now.to_rfc3339();
        c.execute(
            "UPDATE sources SET status = 'missing', updated_at = ?1 WHERE collector_id = ?2",
            params![ts, collector_id],
        )
        .map_err(StorageError::from)?;
        let mut stmt = c
            .prepare(
                "UPDATE sources SET status = 'active', last_scan_at = ?1, updated_at = ?1
                 WHERE collector_id = ?2 AND id = ?3",
            )
            .map_err(StorageError::from)?;
        for id in source_ids {
            stmt.execute(params![ts, collector_id, id])
                .map_err(StorageError::from)?;
        }
        Ok(())
    }

    /// 为 collector 生成并注册新 token（轮换：吊销旧 token，写入新 token 哈希）。
    pub fn rotate_collector_token(
        &self,
        collector_id: &str,
        new_token: &str,
    ) -> Result<(), StorageError> {
        self.revoke_collector_token(collector_id)?;
        self.upsert_collector_token(collector_id, new_token)
    }

    /// 列出某 collector 的全部 token 记录（用于管理界面展示）。
    pub fn list_collector_tokens(&self, collector_id: &str) -> Vec<serde_json::Value> {
        let c = self.conn();
        let Ok(mut stmt) = c.prepare(
            "SELECT id, label, status, created_at, expires_at, revoked_at
             FROM collector_tokens WHERE collector_id = ?1 ORDER BY created_at DESC",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([collector_id], |r| {
            Ok(serde_json::json!({
                "id": r.get::<_, String>(0)?,
                "label": r.get::<_, Option<String>>(1)?,
                "status": r.get::<_, String>(2)?,
                "created_at": r.get::<_, String>(3)?,
                "expires_at": r.get::<_, Option<String>>(4)?,
                "revoked_at": r.get::<_, Option<String>>(5)?,
            }))
        }) else {
            return Vec::new();
        };
        rows.filter_map(|x| x.ok()).collect()
    }

    // ---------- 节点管理（前端创建 / 编辑 / 删除） ----------

    /// 创建节点并预建 collector 与专属 token（同一事务）。
    /// 返回 (node_id, collector_id, 明文 token)。明文 token 仅此一次返回。
    #[allow(clippy::too_many_arguments)]
    pub fn create_node(
        &self,
        name: &str,
        description: Option<&str>,
        labels: Vec<String>,
        ip: Option<&str>,
        hub_url: Option<&str>,
        platform: &str,
        architecture: &str,
        poll_interval_seconds: Option<i64>,
        now: DateTime<Utc>,
    ) -> Result<(String, String, String), StorageError> {
        let node_id = format!("node-{}", metria_core::model::Id::new());
        let collector_id = format!("collector-{node_id}");
        let plain_token = format!("mct-{}", metria_core::model::Id::new());
        let c = self.conn();
        let ts = now.to_rfc3339();
        let labels_json = serde_json::to_string(&labels)
            .map_err(|e| StorageError::Serde(format!("labels 序列化失败: {e}")))?;
        let tx = c.unchecked_transaction().map_err(StorageError::from)?;
        tx.execute(
            "INSERT INTO nodes (id, name, description, labels, ip, hub_url, platform, architecture, poll_interval_seconds, status, first_seen_at, last_seen_at, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'pending', ?10, ?10, ?10, ?10)",
            params![
                node_id,
                name,
                description,
                labels_json,
                ip,
                hub_url,
                platform,
                architecture,
                poll_interval_seconds,
                ts
            ],
        )
        .map_err(StorageError::from)?;
        tx.execute(
            "INSERT INTO collectors (id, node_id, agent_version, protocol_version, started_at, last_heartbeat_at, status, created_at, updated_at)
             VALUES (?1, ?2, '', 0, ?3, ?3, 'pending', ?3, ?3)",
            params![collector_id, node_id, ts],
        )
        .map_err(StorageError::from)?;
        let hash = blake3_hex(&plain_token);
        let expires_at = (now + chrono::Duration::seconds(Self::TOKEN_TTL_SECONDS)).to_rfc3339();
        tx.execute(
            "INSERT INTO collector_tokens (id, collector_id, token_hash, status, created_at, expires_at)
             VALUES (?1, ?2, ?3, 'active', ?4, ?5)",
            params![
                format!("tok-{}", &hash[..12]),
                collector_id,
                hash,
                ts,
                expires_at
            ],
        )
        .map_err(StorageError::from)?;
        tx.commit().map_err(StorageError::from)?;
        Ok((node_id, collector_id, plain_token))
    }

    /// 更新节点信息（name/ip/description/labels/hub_url/poll_interval_seconds）。返回是否命中。
    #[allow(clippy::too_many_arguments)]
    pub fn update_node(
        &self,
        node_id: &str,
        name: &str,
        description: Option<&str>,
        labels: Vec<String>,
        ip: Option<&str>,
        hub_url: Option<&str>,
        platform: Option<&str>,
        architecture: Option<&str>,
        poll_interval_seconds: Option<i64>,
        now: DateTime<Utc>,
    ) -> Result<bool, StorageError> {
        let c = self.conn();
        let labels_json = serde_json::to_string(&labels)
            .map_err(|e| StorageError::Serde(format!("labels 序列化失败: {e}")))?;
        let n = c
            .execute(
                "UPDATE nodes SET name = ?1, description = ?2, labels = ?3, ip = ?4, hub_url = ?5, platform = COALESCE(?6, platform), architecture = COALESCE(?7, architecture), poll_interval_seconds = COALESCE(?8, poll_interval_seconds), updated_at = ?9 WHERE id = ?10",
                params![
                    name,
                    description,
                    labels_json,
                    ip,
                    hub_url,
                    platform,
                    architecture,
                    poll_interval_seconds,
                    now.to_rfc3339(),
                    node_id
                ],
            )
            .map_err(StorageError::from)?;
        Ok(n > 0)
    }

    /// 删除节点：级联清理 sources / collectors / collector_tokens，保留业务数据。
    /// sources 为来源发现记录（sources.node_id 有外键），Agent 重新注册后会重建；
    /// 业务数据（sessions/model_calls/usage_events）的 node_id 无外键约束，予以保留。
    /// 返回是否命中。
    pub fn delete_node(&self, node_id: &str) -> Result<bool, StorageError> {
        let c = self.conn();
        let tx = c.unchecked_transaction().map_err(StorageError::from)?;
        tx.execute(
            "DELETE FROM quota_reporting_nodes WHERE node_id = ?1",
            params![node_id],
        )
        .map_err(StorageError::from)?;
        tx.execute(
            "DELETE FROM source_errors WHERE source_id IN (SELECT id FROM sources WHERE node_id = ?1)",
            params![node_id],
        )
        .map_err(StorageError::from)?;
        tx.execute("DELETE FROM sources WHERE node_id = ?1", params![node_id])
            .map_err(StorageError::from)?;
        tx.execute(
            "DELETE FROM collector_tokens WHERE collector_id IN (SELECT id FROM collectors WHERE node_id = ?1)",
            params![node_id],
        )
        .map_err(StorageError::from)?;
        tx.execute(
            "DELETE FROM source_cursors WHERE collector_id IN (SELECT id FROM collectors WHERE node_id = ?1)",
            params![node_id],
        )
        .map_err(StorageError::from)?;
        tx.execute(
            "DELETE FROM collectors WHERE node_id = ?1",
            params![node_id],
        )
        .map_err(StorageError::from)?;
        let n = tx
            .execute("DELETE FROM nodes WHERE id = ?1", params![node_id])
            .map_err(StorageError::from)?;
        tx.commit().map_err(StorageError::from)?;
        Ok(n > 0)
    }

    /// 查询单节点基础信息。
    pub fn get_node(&self, node_id: &str) -> Option<serde_json::Value> {
        let c = self.conn();
        let r = c
            .query_row(
                "SELECT id, name, description, labels, ip, hub_url, platform, architecture, timezone, status,
                        first_seen_at, last_seen_at, created_at, updated_at,
                        agent_url, last_pull_at, last_pull_error, poll_interval_seconds
                 FROM nodes WHERE id = ?1",
                [node_id],
                |r| {
                    Ok(serde_json::json!({
                        "id": r.get::<_, String>(0)?,
                        "name": r.get::<_, String>(1)?,
                        "description": r.get::<_, Option<String>>(2)?,
                        "labels": r.get::<_, String>(3)?,
                        "ip": r.get::<_, Option<String>>(4)?,
                        "hub_url": r.get::<_, Option<String>>(5)?,
                        "platform": r.get::<_, Option<String>>(6)?,
                        "architecture": r.get::<_, Option<String>>(7)?,
                        "timezone": r.get::<_, Option<String>>(8)?,
                        "status": r.get::<_, String>(9)?,
                        "first_seen_at": r.get::<_, String>(10)?,
                        "last_seen_at": r.get::<_, String>(11)?,
                        "created_at": r.get::<_, String>(12)?,
                        "updated_at": r.get::<_, String>(13)?,
                        "agent_url": r.get::<_, Option<String>>(14)?,
                        "last_pull_at": r.get::<_, Option<String>>(15)?,
                        "last_pull_error": r.get::<_, Option<String>>(16)?,
                        "poll_interval_seconds": r.get::<_, Option<i64>>(17)?,
                    }))
                },
            )
            .ok()?;
        Some(r)
    }

    /// 设置节点 Agent 地址与节点级加密 token（pull 模式身份）。
    pub fn set_node_agent_config(
        &self,
        node_id: &str,
        agent_url: Option<&str>,
        token_enc: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        let c = self.conn();
        c.execute(
            "UPDATE nodes SET agent_url = ?1, node_token_enc = COALESCE(?2, node_token_enc), updated_at = ?3 WHERE id = ?4",
            params![agent_url, token_enc, now.to_rfc3339(), node_id],
        )
        .map_err(StorageError::from)?;
        Ok(())
    }

    /// 更新节点级加密 token（安装命令重签时同步）。
    pub fn set_node_token_enc(&self, node_id: &str, token_enc: &str) -> Result<(), StorageError> {
        let c = self.conn();
        c.execute(
            "UPDATE nodes SET node_token_enc = ?1, updated_at = ?2 WHERE id = ?3",
            params![token_enc, Utc::now().to_rfc3339(), node_id],
        )
        .map_err(StorageError::from)?;
        Ok(())
    }

    /// 列出配置了 Agent 地址的 pull 节点：(node_id, agent_url, node_token_enc)。
    pub fn list_pull_nodes(&self) -> Vec<(String, String, Option<String>)> {
        let c = self.conn();
        let mut stmt = match c
            .prepare("SELECT id, agent_url, node_token_enc FROM nodes WHERE agent_url IS NOT NULL AND agent_url != ''")
        {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        });
        match rows {
            Ok(rows) => rows.flatten().collect(),
            Err(_) => Vec::new(),
        }
    }

    /// 记录一次 pull 结果：成功清空错误并更新在线状态，失败记录原因。
    pub fn record_pull_result(
        &self,
        node_id: &str,
        error: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        let c = self.conn();
        let ts = now.to_rfc3339();
        c.execute(
            "UPDATE nodes SET last_pull_at = ?1, last_pull_error = ?2, updated_at = ?1 WHERE id = ?3",
            params![ts, error, node_id],
        )
        .map_err(StorageError::from)?;
        if error.is_none() {
            c.execute(
                "UPDATE nodes SET last_seen_at = ?1, status = 'online', updated_at = ?1 WHERE id = ?2",
                params![ts, node_id],
            )
            .map_err(StorageError::from)?;
        } else {
            c.execute(
                "UPDATE nodes SET status = 'unreachable', updated_at = ?1 WHERE id = ?2",
                params![ts, node_id],
            )
            .map_err(StorageError::from)?;
        }
        Ok(())
    }

    /// 记录 pull 到的 Agent 状态（版本与 spool 统计写入 collector 展示）。
    pub fn record_pull_agent_status(
        &self,
        node_id: &str,
        collector_id: &str,
        agent_version: &str,
        pending: i64,
        size: i64,
        now: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        let c = self.conn();
        let ts = now.to_rfc3339();
        c.execute(
            "UPDATE collectors SET agent_version = ?1, last_heartbeat_at = ?2, spool_pending_events = ?3, spool_size_bytes = ?4, status = 'online', updated_at = ?2 WHERE id = ?5",
            params![agent_version, ts, pending, size, collector_id],
        )
        .map_err(StorageError::from)?;
        let _ = node_id;
        Ok(())
    }

    /// 查询节点的 collector_id（最新一个）。
    pub fn get_node_collector_id(&self, node_id: &str) -> Option<String> {
        let c = self.conn();
        c.query_row(
            "SELECT id FROM collectors WHERE node_id = ?1 ORDER BY created_at DESC LIMIT 1",
            [node_id],
            |r| r.get::<_, String>(0),
        )
        .ok()
    }

    /// 为 collector 新签发一个 active token（不吊销既有 token，保证运行中 agent 不受影响）。
    /// 返回明文 token（仅本次返回，Hub 只存哈希）。
    pub fn issue_collector_token(
        &self,
        collector_id: &str,
        now: DateTime<Utc>,
    ) -> Result<String, StorageError> {
        let plain_token = format!("mct-{}", metria_core::model::Id::new());
        let c = self.conn();
        let hash = blake3_hex(&plain_token);
        let ts = now.to_rfc3339();
        let expires_at = (now + chrono::Duration::seconds(Self::TOKEN_TTL_SECONDS)).to_rfc3339();
        c.execute(
            "INSERT INTO collector_tokens (id, collector_id, token_hash, status, created_at, expires_at)
             VALUES (?1, ?2, ?3, 'active', ?4, ?5)",
            params![
                format!("tok-{}", &hash[..12]),
                collector_id,
                hash,
                ts,
                expires_at
            ],
        )
        .map_err(StorageError::from)?;
        Ok(plain_token)
    }

    pub fn heartbeat(
        &self,
        node_id: &str,
        collector_id: &str,
        pending: i64,
        size: i64,
        now: DateTime<Utc>,
        clock_skew_seconds: i64,
    ) -> Result<(), StorageError> {
        let c = self.conn();
        let ts = now.to_rfc3339();
        c.execute(
            "UPDATE collectors SET last_heartbeat_at = ?1, spool_pending_events = ?2, spool_size_bytes = ?3, clock_skew_seconds = ?5, status = 'online', updated_at = ?1 WHERE id = ?4",
            params![ts, pending, size, collector_id, clock_skew_seconds],
        )
        .map_err(StorageError::from)?;
        c.execute(
            "UPDATE nodes SET last_seen_at = ?1, status = 'online', updated_at = ?1 WHERE id = ?2",
            params![ts, node_id],
        )
        .map_err(StorageError::from)?;
        Ok(())
    }

    pub fn record_batch(
        &self,
        batch_id: &str,
        node_id: &str,
        collector_id: &str,
        count: i64,
        bytes: i64,
    ) -> Result<(), StorageError> {
        Self::record_batch_with(&self.conn(), batch_id, node_id, collector_id, count, bytes)
    }

    pub(crate) fn record_batch_with(
        c: &Connection,
        batch_id: &str,
        node_id: &str,
        collector_id: &str,
        count: i64,
        bytes: i64,
    ) -> Result<(), StorageError> {
        c.execute(
            "INSERT OR IGNORE INTO upload_batches (batch_id, node_id, collector_id, received_at, status, event_count, bytes) VALUES (?1,?2,?3,?4,'accepted',?5,?6)",
            params![batch_id, node_id, collector_id, Utc::now().to_rfc3339(), count, bytes],
        )
        .map_err(StorageError::from)?;
        Ok(())
    }

    // ---------- 来源 ----------

    pub fn upsert_client(&self, canonical: &str, display: &str) -> Result<(), StorageError> {
        let c = self.conn();
        let now = Utc::now().to_rfc3339();
        c.execute(
            "INSERT OR IGNORE INTO clients (id, canonical_name, display_name, category, created_at, updated_at) VALUES (?1, ?2, ?3, NULL, ?4, ?4)",
            params![canonical, canonical, display, now],
        )
        .map_err(StorageError::from)?;
        Ok(())
    }

    pub fn upsert_source(&self, v: &Value) -> Result<bool, StorageError> {
        Self::upsert_source_with(&self.conn(), v)
    }

    pub(crate) fn upsert_source_with(c: &Connection, v: &Value) -> Result<bool, StorageError> {
        let now = Utc::now().to_rfc3339();
        let get = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
        let capabilities = v
            .get("capabilities")
            .and_then(|value| serde_json::to_string(value).ok())
            .unwrap_or_else(|| "[]".into());
        let client_id = get("client_id");
        if !client_id.is_empty() {
            let _ = c.execute(
                "INSERT OR IGNORE INTO clients (id, canonical_name, display_name, category, created_at, updated_at) VALUES (?1, ?2, ?2, NULL, ?3, ?3)",
                params![client_id, client_id, now],
            );
        }
        let n = c
            .execute(
                "INSERT OR IGNORE INTO sources (id, node_id, collector_id, client_id, adapter_id, adapter_version, source_fingerprint, source_path_hash, capabilities, status, created_at, updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'active',?10,?10)",
                params![
                    get("id"),
                    get("node_id"),
                    get("collector_id"),
                    client_id,
                    get("adapter_id"),
                    get("adapter_version"),
                    get("source_fingerprint"),
                    get("source_path_hash"),
                    capabilities,
                    now,
                ],
            )
            .map_err(StorageError::from)?;
        c.execute(
            "UPDATE sources SET capabilities = CASE WHEN ?1 = '[]' THEN capabilities ELSE ?1 END, client_version = COALESCE(?2, client_version), updated_at = ?3 WHERE id = ?4",
            params![
                v.get("capabilities")
                    .and_then(|value| serde_json::to_string(value).ok())
                    .unwrap_or_else(|| "[]".into()),
                v.get("client_version").and_then(|x| x.as_str()),
                now,
                get("id"),
            ],
        )
        .map_err(StorageError::from)?;
        Ok(n > 0)
    }

    pub fn upsert_project(&self, canonical_key: &str, path_hash: &str) -> Result<(), StorageError> {
        let c = self.conn();
        let now = Utc::now().to_rfc3339();
        c.execute(
            "INSERT OR IGNORE INTO projects (id, canonical_key, path_hash, metadata, first_seen_at, last_seen_at, created_at, updated_at) VALUES (?1,?2,?3,'{}',?4,?4,?4,?4)",
            params![
                format!("project-{}", &blake3_hex(canonical_key)[..16]),
                canonical_key,
                path_hash,
                now,
            ],
        )
        .map_err(StorageError::from)?;
        Ok(())
    }

    // ---------- 事件落库 ----------

    pub fn session_key(node: &str, source: &str) -> String {
        format!("{node}:{source}")
    }

    pub fn upsert_session(&self, v: &Value) -> Result<bool, StorageError> {
        Self::upsert_session_with(&self.conn(), v)
    }

    pub(crate) fn upsert_session_with(c: &Connection, v: &Value) -> Result<bool, StorageError> {
        let now = Utc::now().to_rfc3339();
        let g = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
        let gn = |k: &str| v.get(k).and_then(|x| x.as_i64());
        let gf = |k: &str| v.get(k).and_then(|x| x.as_f64());
        let key = Self::session_key(g("node_id"), g("source_session_id"));
        // 同步维护 projects 维度表（project_id 存在时，使用已持有的 conn 避免重入死锁）
        let project_id = g("project_id");
        if !project_id.is_empty() {
            let _ = c.execute(
                "INSERT OR IGNORE INTO projects (id, canonical_key, path_hash, metadata, first_seen_at, last_seen_at, created_at, updated_at) VALUES (?1,?2,?3,'{}',?4,?4,?4,?4)",
                params![
                    format!("project-{}", &blake3_hex(project_id)[..16]),
                    project_id,
                    g("working_directory_hash"),
                    now,
                ],
            );
        }
        let n = c
            .execute(
                "INSERT OR IGNORE INTO sessions (
                    id, source_session_id, node_id, collector_id, source_id, client_id, project_id,
                    parent_session_id, title, working_directory_hash, started_at, ended_at, last_activity_at,
                    provider_raw, provider_normalized, primary_model_raw, primary_model_normalized, status,
                    message_count, tool_call_count, subagent_count, model_call_count,
                    input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens,
                    reported_cost_micro_usd, calculated_cost_micro_usd, estimated_cost_micro_usd,
                    estimated_request_bytes, estimated_response_bytes, estimated_total_bytes,
                    traffic_confidence, content_available, created_at, updated_at
                ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34,?35,?36,?37)",
                params![
                    key,
                    g("source_session_id"),
                    g("node_id"),
                    g("collector_id"),
                    g("source_id"),
                    g("client_id"),
                    opt(g("project_id")),
                    opt(g("parent_session_id")),
                    opt(g("title")),
                    opt(g("working_directory_hash")),
                    g("started_at"),
                    opt(g("ended_at")),
                    opt(g("last_activity_at")),
                    opt(g("provider_raw")),
                    opt(g("provider_normalized")),
                    opt(g("primary_model_raw")),
                    opt(g("primary_model_normalized")),
                    g("status"),
                    gn("message_count").unwrap_or(0),
                    gn("tool_call_count").unwrap_or(0),
                    gn("subagent_count").unwrap_or(0),
                    gn("model_call_count").unwrap_or(0),
                    gn("input_tokens"),
                    gn("output_tokens"),
                    gn("cache_read_tokens"),
                    gn("cache_write_tokens"),
                    gn("reasoning_tokens"),
                    gn("reported_cost_micro_usd"),
                    gn("calculated_cost_micro_usd"),
                    gn("estimated_cost_micro_usd"),
                    gn("estimated_request_bytes"),
                    gn("estimated_response_bytes"),
                    gn("estimated_total_bytes"),
                    gf("traffic_confidence"),
                    bool_i(v.get("content_available")),
                    g("created_at"),
                    now,
                ],
            )
            .map_err(StorageError::from)?;
        // 已有会话标题为空时补充（如旧数据重扫后生成标题），不改变 duplicate 判定。
        let title = g("title");
        if !title.is_empty() {
            let _ = c.execute(
                "UPDATE sessions SET title = ?1, updated_at = ?2 WHERE id = ?3 AND (title IS NULL OR title = '')",
                params![title, now, key],
            );
        }
        Ok(n > 0)
    }

    pub fn insert_message(&self, v: &Value, session_key: &str) -> Result<bool, StorageError> {
        Self::insert_message_with(&self.conn(), v, session_key)
    }

    pub(crate) fn insert_message_with(
        c: &Connection,
        v: &Value,
        session_key: &str,
    ) -> Result<bool, StorageError> {
        let g = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
        let gn = |k: &str| v.get(k).and_then(|x| x.as_i64()).unwrap_or(0);
        let now = Utc::now().to_rfc3339();
        let n = c
            .execute(
                "INSERT OR IGNORE INTO messages (id, turn_id, session_id, source_message_id, sequence, role, content_type, content, content_hash, content_length, utf8_bytes, created_at, redacted) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                params![
                    g("id"),
                    opt(g("turn_id")),
                    session_key,
                    opt(g("source_message_id")),
                    gn("sequence"),
                    g("role"),
                    g("content_type"),
                    v.get("content").and_then(|x| x.as_str()).map(|s| s.to_string()),
                    opt(g("content_hash")),
                    gn("content_length"),
                    gn("utf8_bytes"),
                    if g("created_at").is_empty() {
                        &now
                    } else {
                        g("created_at")
                    },
                    bool_i(v.get("redacted")),
                ],
            )
            .map_err(StorageError::from)?;
        Ok(n > 0)
    }

    pub fn insert_call(&self, v: &Value, session_key: &str) -> Result<bool, StorageError> {
        let c = self.conn();
        self.insert_call_with(&c, v, session_key, true)
    }

    /// 批次内插入调用但不立即刷新会话聚合；由调用方在批次结束后统一刷新。
    pub fn insert_call_deferred(&self, v: &Value, session_key: &str) -> Result<bool, StorageError> {
        let c = self.conn();
        self.insert_call_with(&c, v, session_key, false)
    }

    pub(crate) fn insert_call_with(
        &self,
        c: &Connection,
        v: &Value,
        session_key: &str,
        refresh_agg: bool,
    ) -> Result<bool, StorageError> {
        let g = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
        let gn = |k: &str| v.get(k).and_then(|x| x.as_i64());
        let now = Utc::now().to_rfc3339();
        // 软降级防线：超过 24h 的单次调用时长按口径异常处理，置 NULL 并把时长质量
        // 标为不可用；不拒收整批，避免历史 backfill 因个别异常行整体丢失。
        let raw_duration_ms = gn("duration_ms");
        let duration_ms = raw_duration_ms.filter(|ms| *ms <= MAX_CALL_DURATION_MS);
        let duration_over_limit = raw_duration_ms.is_some_and(|ms| ms > MAX_CALL_DURATION_MS);
        let n = c
            .execute(
                "INSERT OR IGNORE INTO model_calls (
                    id, source_call_id, node_id, collector_id, client_id, source_id, project_id, session_id,
                    turn_id, provider_raw, provider_normalized, model_raw, model_normalized, started_at,
                    first_response_at, completed_at, duration_ms, status, status_code, streaming, stream_completed,
                    client_aborted, retry_count, call_granularity, input_tokens, output_tokens, cache_read_tokens,
                    cache_write_tokens, reasoning_tokens, reported_cost_micro_usd, calculated_cost_micro_usd,
                    estimated_cost_micro_usd, usage_event_id, traffic_estimate_id, created_at, updated_at,
                    timing_source, timing_quality, first_byte_at, first_token_at, last_output_at,
                    first_byte_latency_ms, ttft_ms, generation_duration_ms, output_tokens_per_second_milli,
                    inter_token_latency_avg_ms, inter_token_latency_p95_ms, stall_count, stall_duration_ms,
                    observability_source, observability_quality, endpoint, finish_reason, error_kind, rate_limited,
                    observed_request_payload_bytes, observed_response_payload_bytes,
                    observed_request_wire_bytes, observed_response_wire_bytes
                ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34,?35,?36,?37,?38,?39,?40,?41,?42,?43,?44,?45,?46,?47,?48,?49,?50,?51,?52,?53,?54,?55,?56,?57,?58,?59)",
                params![
                    g("id"),
                    opt(g("source_call_id")),
                    g("node_id"),
                    g("collector_id"),
                    g("client_id"),
                    g("source_id"),
                    opt(g("project_id")),
                    session_key,
                    opt(g("turn_id")),
                    opt(g("provider_raw")),
                    opt(g("provider_normalized")),
                    opt(g("model_raw")),
                    opt(g("model_normalized")),
                    g("started_at"),
                    opt(g("first_response_at")),
                    opt(g("completed_at")),
                    duration_ms,
                    g("status"),
                    gn("status_code"),
                    bool_i(v.get("streaming")),
                    opt_bool_i(v.get("stream_completed")),
                    bool_i(v.get("client_aborted")),
                    gn("retry_count").unwrap_or(0),
                    g("call_granularity"),
                    gn("input_tokens"),
                    gn("output_tokens"),
                    gn("cache_read_tokens"),
                    gn("cache_write_tokens"),
                    gn("reasoning_tokens"),
                    gn("reported_cost_micro_usd"),
                    gn("calculated_cost_micro_usd"),
                    gn("estimated_cost_micro_usd"),
                    opt(g("usage_event_id")),
                    opt(g("traffic_estimate_id")),
                    now,
                    now,
                    opt(g("timing_source")),
                    if duration_over_limit {
                        Some("unavailable".to_string())
                    } else {
                        opt(g("timing_quality"))
                    },
                    opt(g("first_byte_at")),
                    opt(g("first_token_at")),
                    opt(g("last_output_at")),
                    gn("first_byte_latency_ms"),
                    gn("ttft_ms"),
                    gn("generation_duration_ms"),
                    gn("output_tokens_per_second_milli"),
                    gn("inter_token_latency_avg_ms"),
                    gn("inter_token_latency_p95_ms"),
                    gn("stall_count"),
                    gn("stall_duration_ms"),
                    opt(g("observability_source")),
                    opt(g("observability_quality")),
                    opt(g("endpoint")),
                    opt(g("finish_reason")),
                    opt(g("error_kind")),
                    opt_bool_i(v.get("rate_limited")),
                    gn("observed_request_payload_bytes"),
                    gn("observed_response_payload_bytes"),
                    gn("observed_request_wire_bytes"),
                    gn("observed_response_wire_bytes"),
                ],
            )
            .map_err(StorageError::from)?;
        c.execute(
            "UPDATE model_calls SET traffic_estimate_id = COALESCE(
                traffic_estimate_id,
                (SELECT id FROM traffic_estimates WHERE model_call_id = ?1 ORDER BY created_at DESC LIMIT 1)
             ) WHERE id = ?1",
            [g("id")],
        )?;
        self.link_usage_to_call(c, g("id"))?;
        // 即使这是上传重试中的重复 call，也重算一次；若上次 call 已提交但聚合刷新失败，
        // 本次重试仍能修复 session 摘要。批次路径由调用方统一刷新。
        if refresh_agg {
            self.refresh_session_agg(c, session_key)?;
        }
        Ok(n > 0)
    }

    /// 查询调用的业务发生时间，供估算流量按调用时间进入汇总。
    pub fn model_call_started_at(&self, call_id: &str) -> Option<String> {
        self.conn()
            .query_row(
                "SELECT started_at FROM model_calls WHERE id = ?1",
                [call_id],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    /// 对旧版适配器写入的同值 timing 做一次保守回填。
    ///
    /// 只使用已持久化的 turn 起点、assistant/message 时间和原 duration；无法
    /// 证明首输出的来源保持 NULL。
    pub fn repair_legacy_call_timings(&self) -> Result<usize, StorageError> {
        let c = self.conn();
        let opencode = c.execute(
            "UPDATE model_calls
             SET completed_at = strftime('%Y-%m-%dT%H:%M:%fZ', julianday(started_at) + duration_ms / 86400000.0),
                 first_response_at = started_at,
                 duration_ms = CAST(MAX(0, (julianday(strftime('%Y-%m-%dT%H:%M:%fZ', julianday(started_at) + duration_ms / 86400000.0)) - julianday(COALESCE((SELECT started_at FROM turns WHERE turns.id = model_calls.turn_id), started_at))) * 86400000.0) AS INTEGER),
                 started_at = COALESCE((SELECT started_at FROM turns WHERE turns.id = model_calls.turn_id), started_at),
                 timing_source = 'opencode_message_timestamps',
                 timing_quality = 'observed'
             WHERE client_id = 'opencode' AND timing_source IS NULL AND duration_ms IS NOT NULL",
            [],
        )?;
        let bounded = c.execute(
            "UPDATE model_calls
             SET completed_at = started_at,
                 first_response_at = NULL,
                 duration_ms = CAST(MAX(0, (julianday(started_at) - julianday(COALESCE((SELECT started_at FROM turns WHERE turns.id = model_calls.turn_id), started_at))) * 86400000.0) AS INTEGER),
                 started_at = COALESCE((SELECT started_at FROM turns WHERE turns.id = model_calls.turn_id), started_at),
                 timing_source = CASE client_id WHEN 'codex' THEN 'codex_turn_to_token_count' ELSE 'claude_message_timestamps' END,
                 timing_quality = 'bounded'
             WHERE client_id IN ('codex','claude-code') AND timing_source IS NULL
               AND EXISTS (SELECT 1 FROM turns WHERE turns.id = model_calls.turn_id AND turns.started_at <= model_calls.started_at)",
            [],
        )?;
        let legacy = c.execute(
            "UPDATE model_calls
             SET started_at = CASE
                    WHEN duration_ms IS NOT NULL AND completed_at IS NOT NULL
                    THEN strftime('%Y-%m-%dT%H:%M:%fZ', julianday(completed_at) - duration_ms / 86400000.0)
                    ELSE started_at END,
                 completed_at = COALESCE(completed_at, started_at),
                 first_response_at = NULL,
                 timing_source = CASE
                    WHEN duration_ms IS NOT NULL THEN 'legacy_bounded_duration'
                    ELSE 'legacy_unavailable' END,
                 timing_quality = CASE
                    WHEN duration_ms IS NOT NULL THEN 'bounded'
                    ELSE 'unavailable' END
             WHERE client_id IN ('codex','claude-code') AND timing_source IS NULL",
            [],
        )?;
        Ok(opencode + bounded + legacy)
    }

    /// 新调用落库后刷新会话聚合字段。
    ///
    /// call 事件与 session 事件可能不在同一批次到达，session 表的聚合字段必须在
    /// 新 call 入库时实时重算，避免会话列表显示空值。
    /// 复用调用方已持有的连接（避免重入 Mutex 死锁）。
    pub(crate) fn refresh_session_agg(
        &self,
        c: &Connection,
        session_key: &str,
    ) -> Result<(), StorageError> {
        if session_key.is_empty() {
            return Ok(());
        }
        #[cfg(test)]
        self.refresh_agg_calls.fetch_add(1, Ordering::Relaxed);
        let agg = c
            .query_row(
                "SELECT COUNT(*), SUM(input_tokens), SUM(output_tokens),
                        SUM(cache_read_tokens), SUM(cache_write_tokens), SUM(reasoning_tokens),
                        SUM(calculated_cost_micro_usd), SUM(estimated_cost_micro_usd),
                        SUM(reported_cost_micro_usd),
                        MAX(COALESCE(completed_at, started_at)),
                        (SELECT model_raw FROM model_calls latest
                         WHERE latest.session_id = ?1 AND latest.model_raw IS NOT NULL
                         ORDER BY latest.started_at DESC, latest.id DESC LIMIT 1),
                        (SELECT model_normalized FROM model_calls latest
                         WHERE latest.session_id = ?1 AND latest.model_normalized IS NOT NULL
                         ORDER BY latest.started_at DESC, latest.id DESC LIMIT 1)
                 FROM model_calls WHERE session_id = ?1",
                [session_key],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                        r.get::<_, Option<i64>>(5)?,
                        r.get::<_, Option<i64>>(6)?,
                        r.get::<_, Option<i64>>(7)?,
                        r.get::<_, Option<i64>>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, Option<String>>(10)?,
                        r.get::<_, Option<String>>(11)?,
                    ))
                },
            )
            .map_err(StorageError::from)?;
        let (
            count,
            in_tok,
            out_tok,
            cr_tok,
            cw_tok,
            rs_tok,
            calc_cost,
            est_cost,
            rep_cost,
            last,
            model_raw,
            model_normalized,
        ) = agg;
        c.execute(
            "UPDATE sessions SET
                model_call_count = ?1,
                input_tokens = ?2, output_tokens = ?3,
                cache_read_tokens = ?4, cache_write_tokens = ?5, reasoning_tokens = ?6,
                calculated_cost_micro_usd = ?7, estimated_cost_micro_usd = ?8, reported_cost_micro_usd = ?9,
                last_activity_at = COALESCE(?10, last_activity_at),
                primary_model_raw = COALESCE(?11, primary_model_raw),
                primary_model_normalized = COALESCE(?12, primary_model_normalized),
                updated_at = ?13
             WHERE id = ?14",
            params![
                count,
                in_tok,
                out_tok,
                cr_tok,
                cw_tok,
                rs_tok,
                calc_cost,
                est_cost,
                rep_cost,
                last,
                model_raw,
                model_normalized,
                Utc::now().to_rfc3339(),
                session_key,
            ],
        )
        .map_err(StorageError::from)?;
        Ok(())
    }

    /// 批量刷新多个会话的聚合；同一事务内逐会话复用单条刷新逻辑。
    ///
    /// 入参用 `HashSet` 表达“每会话一次”的语义；批次内重复的 call/usage
    /// 不会重复执行聚合查询。
    pub fn refresh_sessions(&self, session_keys: &HashSet<String>) -> Result<(), StorageError> {
        if session_keys.is_empty() {
            return Ok(());
        }
        let mut c = self.conn();
        let tx =
            c.transaction_with_behavior(metria_storage::rusqlite::TransactionBehavior::Immediate)?;
        for session_key in session_keys {
            self.refresh_session_agg(&tx, session_key)?;
        }
        tx.commit().map_err(StorageError::from)?;
        Ok(())
    }

    /// 测试用：本进程内会话聚合刷新次数。
    #[cfg(test)]
    pub(crate) fn refresh_agg_calls(&self) -> usize {
        self.refresh_agg_calls.load(Ordering::Relaxed)
    }

    /// 落库 usage_event（幂等），返回是否为新事件。
    pub fn insert_usage(&self, v: &Value, session_key: &str) -> Result<bool, StorageError> {
        let c = self.conn();
        self.insert_usage_with(&c, v, session_key, true)
    }

    /// 批次内插入用量但不立即刷新会话聚合；由调用方在批次结束后统一刷新。
    pub fn insert_usage_deferred(
        &self,
        v: &Value,
        session_key: &str,
    ) -> Result<bool, StorageError> {
        let c = self.conn();
        self.insert_usage_with(&c, v, session_key, false)
    }

    pub(crate) fn insert_usage_with(
        &self,
        c: &Connection,
        v: &Value,
        session_key: &str,
        refresh_agg: bool,
    ) -> Result<bool, StorageError> {
        let g = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
        let usage = v.get("usage").unwrap_or(&Value::Null);
        let u = |k: &str| usage.get(k).and_then(|x| x.as_i64());
        let cost = v.get("cost").unwrap_or(&Value::Null);
        let cost_f = |k: &str| cost.get(k).and_then(|x| x.as_i64());
        let quality = v.get("quality").unwrap_or(&Value::Null);
        let n = c
            .execute(
                "INSERT OR IGNORE INTO usage_events (
                    event_id, schema_version, node_id, collector_id, source_id, client_id, adapter_id, adapter_version,
                    session_id, turn_id, model_call_id, timestamp, provider_raw, provider_normalized, model_raw, model_normalized,
                    input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens,
                    reported_cost_micro_usd, calculated_cost_micro_usd, estimated_cost_micro_usd, pricing_rule_id, pricing_snapshot_id,
                    usage_source, usage_granularity, usage_confidence
                ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29)",
                params![
                    g("event_id"),
                    v.get("schema_version").and_then(|x| x.as_u64()).unwrap_or(1) as i64,
                    g("node_id"),
                    g("collector_id"),
                    g("source_id"),
                    g("client_id"),
                    g("adapter_id"),
                    g("adapter_version"),
                    session_key.to_string(),
                    opt(g("turn_id")),
                    opt(g("model_call_id")),
                    g("timestamp"),
                    opt(g("provider_raw")),
                    opt(g("provider_normalized")),
                    opt(g("model_raw")),
                    opt(g("model_normalized")),
                    u("input"),
                    u("output"),
                    u("cache_read"),
                    u("cache_write"),
                    u("reasoning"),
                    cost_f("reported_micro_usd"),
                    cost_f("calculated_micro_usd"),
                    cost_f("estimated_micro_usd"),
                    opt(cost.get("pricing_rule_id").and_then(|x| x.as_str()).unwrap_or("")),
                    opt(cost.get("pricing_snapshot_id").and_then(|x| x.as_str()).unwrap_or("")),
                    quality.get("usage_source").and_then(|x| x.as_str()).unwrap_or("reported"),
                    quality.get("granularity").and_then(|x| x.as_str()).unwrap_or("call"),
                    quality.get("confidence").and_then(|x| x.as_f64()),
                ],
            )
            .map_err(StorageError::from)?;
        if n > 0
            && (cost_f("reported_micro_usd").is_some()
                || cost_f("calculated_micro_usd").is_some()
                || cost_f("estimated_micro_usd").is_some())
        {
            c.execute(
                "INSERT INTO pricing_matches (id, usage_event_id, pricing_rule_id, pricing_snapshot_id, match_type, calculated_at, total_cost)
                 VALUES (?1,?2,?3,?4,'ingest',?5,?6)",
                params![
                    metria_core::model::Id::new().as_str().to_string(),
                    g("event_id"),
                    opt(cost.get("pricing_rule_id").and_then(|x| x.as_str()).unwrap_or("")),
                    opt(cost.get("pricing_snapshot_id").and_then(|x| x.as_str()).unwrap_or("")),
                    Utc::now().to_rfc3339(),
                    cost_f("reported_micro_usd")
                        .or_else(|| cost_f("calculated_micro_usd"))
                        .or_else(|| cost_f("estimated_micro_usd")),
                ],
            )?;
        }
        let model_call_id = g("model_call_id");
        if !model_call_id.is_empty() {
            self.link_usage_to_call(c, model_call_id)?;
            if refresh_agg {
                self.refresh_session_agg(c, session_key)?;
            }
        }
        Ok(n > 0)
    }

    /// 双向补齐 usage_event 与 model_call 的关联，兼容两类事件先后到达。
    fn link_usage_to_call(&self, c: &Connection, model_call_id: &str) -> Result<(), StorageError> {
        if model_call_id.is_empty() {
            return Ok(());
        }
        c.execute(
            "UPDATE model_calls SET
                usage_event_id = COALESCE(model_calls.usage_event_id, u.event_id),
                reported_cost_micro_usd = COALESCE(u.reported_cost_micro_usd, model_calls.reported_cost_micro_usd),
                calculated_cost_micro_usd = COALESCE(u.calculated_cost_micro_usd, model_calls.calculated_cost_micro_usd),
                estimated_cost_micro_usd = COALESCE(u.estimated_cost_micro_usd, model_calls.estimated_cost_micro_usd)
             FROM (SELECT event_id, reported_cost_micro_usd, calculated_cost_micro_usd, estimated_cost_micro_usd
                   FROM usage_events WHERE model_call_id = ?1 ORDER BY timestamp, event_id LIMIT 1) u
             WHERE model_calls.id = ?1",
            [model_call_id],
        )
        .map_err(StorageError::from)?;
        Ok(())
    }

    pub fn insert_traffic(&self, v: &Value) -> Result<bool, StorageError> {
        let c = self.conn();
        let g = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
        let gn = |k: &str| v.get(k).and_then(|x| x.as_i64());
        let gf = |k: &str| v.get(k).and_then(|x| x.as_f64());
        let n = c
            .execute(
                "INSERT OR IGNORE INTO traffic_estimates (
                    id, model_call_id, node_id, client_id, session_id, turn_id, provider, model,
                    request_payload_bytes, response_payload_bytes, estimated_request_http_bytes, estimated_response_http_bytes,
                    estimated_request_wire_bytes, estimated_response_wire_bytes, estimated_total_wire_bytes,
                    lower_bound_bytes, upper_bound_bytes, estimation_source, context_transport_mode, cache_transport_behavior,
                    request_reconstruction_quality, response_reconstruction_quality, profile_id, profile_version, confidence,
                    calculated_at, created_at
                ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27)",
                params![
                    g("id"),
                    g("model_call_id"),
                    g("node_id"),
                    g("client_id"),
                    opt(g("session_id")),
                    opt(g("turn_id")),
                    opt(g("provider")),
                    opt(g("model")),
                    gn("request_payload_bytes"),
                    gn("response_payload_bytes"),
                    gn("estimated_request_http_bytes"),
                    gn("estimated_response_http_bytes"),
                    gn("estimated_request_wire_bytes"),
                    gn("estimated_response_wire_bytes"),
                    gn("estimated_total_wire_bytes"),
                    gn("lower_bound_bytes"),
                    gn("upper_bound_bytes"),
                    g("estimation_source"),
                    g("context_transport_mode"),
                    g("cache_transport_behavior"),
                    g("request_reconstruction_quality"),
                    g("response_reconstruction_quality"),
                    opt(g("profile_id")),
                    gn("profile_version"),
                    gf("confidence"),
                    g("calculated_at"),
                    Utc::now().to_rfc3339(),
                ],
            )
            .map_err(StorageError::from)?;
        if n > 0 && !g("model_call_id").is_empty() {
            c.execute(
                "UPDATE model_calls SET traffic_estimate_id = ?1
                 WHERE id = ?2 AND (traffic_estimate_id IS NULL OR traffic_estimate_id = '')",
                params![g("id"), g("model_call_id")],
            )?;
        }
        Ok(n > 0)
    }

    pub fn insert_tool(&self, v: &Value) -> Result<bool, StorageError> {
        Self::insert_tool_with(&self.conn(), v)
    }

    pub(crate) fn insert_tool_with(c: &Connection, v: &Value) -> Result<bool, StorageError> {
        let g = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
        let gn = |k: &str| v.get(k).and_then(|x| x.as_i64()).unwrap_or(0);
        let gf = |k: &str| v.get(k).and_then(|x| x.as_f64());
        let n = c
            .execute(
                "INSERT OR IGNORE INTO tool_events (id, session_id, model_call_id, turn_id, source_tool_id, name, tool_type, status, input_content_hash, output_content_hash, input_length, output_length, started_at, completed_at, duration_ms, error, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
                params![
                    g("id"),
                    opt(g("session_id")),
                    opt(g("model_call_id")),
                    opt(g("turn_id")),
                    opt(g("source_tool_id")),
                    g("name"),
                    g("tool_type"),
                    g("status"),
                    opt(g("input_content_hash")),
                    opt(g("output_content_hash")),
                    gn("input_length"),
                    gn("output_length"),
                    g("started_at"),
                    opt(g("completed_at")),
                    gf("duration_ms").map(|f| f as i64),
                    opt(g("error")),
                    Utc::now().to_rfc3339(),
                ],
            )
            .map_err(StorageError::from)?;
        Ok(n > 0)
    }

    pub fn insert_subagent(&self, v: &Value) -> Result<bool, StorageError> {
        Self::insert_subagent_with(&self.conn(), v)
    }

    pub(crate) fn insert_subagent_with(c: &Connection, v: &Value) -> Result<bool, StorageError> {
        let g = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
        let n = c
            .execute(
                "INSERT OR IGNORE INTO subagent_relations (id, session_id, parent_model_call_id, child_session_id, relation, created_at) VALUES (?1,?2,?3,?4,?5,?6)",
                params![
                    g("id"),
                    opt(g("session_id")),
                    opt(g("parent_model_call_id")),
                    g("child_session_id"),
                    g("relation"),
                    Utc::now().to_rfc3339(),
                ],
            )
            .map_err(StorageError::from)?;
        Ok(n > 0)
    }

    /// 根据 ULID 会话 id 查找规范键（批次内映射兜底）。
    pub fn resolve_session_key_by_id(&self, session_id: &str) -> Option<String> {
        Self::resolve_session_key_by_id_with(&self.conn(), session_id)
    }

    pub(crate) fn resolve_session_key_by_id_with(
        c: &Connection,
        session_id: &str,
    ) -> Option<String> {
        c.query_row(
            "SELECT id FROM sessions WHERE source_session_id = ?1 OR id = ?1",
            [session_id],
            |r| r.get(0),
        )
        .ok()
    }

    /// 从 subagent_relations 回填历史子会话的 `parent_session_id`（幂等：只填空值）。
    ///
    /// 关系表的 `session_id` 已是父会话规范键；child_session_id 为原始子会话 id，
    /// 与 `sessions.source_session_id`/`id` 匹配。返回回填行数。
    pub fn backfill_subagent_parents(&self) -> Result<usize, StorageError> {
        let c = self.conn();
        let n = c
            .execute(
                "UPDATE sessions SET parent_session_id = (
                     SELECT r.session_id FROM subagent_relations r
                     WHERE r.child_session_id = sessions.source_session_id
                        OR r.child_session_id = sessions.id
                     LIMIT 1
                 )
                 WHERE parent_session_id IS NULL
                   AND EXISTS (
                     SELECT 1 FROM subagent_relations r
                     WHERE r.child_session_id = sessions.source_session_id
                        OR r.child_session_id = sessions.id
                   )",
                [],
            )
            .map_err(StorageError::from)?;
        Ok(n)
    }

    /// 删除重复的子代理关系（同一父会话 + 同一子会话只保留最早一行）。
    ///
    /// 历史 Agent 每次扫描都会新建随机 id 的关系行；本方法幂等清理重复。
    pub fn dedupe_subagent_relations(&self) -> Result<usize, StorageError> {
        let c = self.conn();
        let n = c
            .execute(
                "DELETE FROM subagent_relations
                 WHERE rowid NOT IN (
                     SELECT MIN(rowid) FROM subagent_relations
                     GROUP BY session_id, child_session_id
                 )",
                [],
            )
            .map_err(StorageError::from)?;
        Ok(n)
    }

    /// 批次内映射：ULID 会话 id → 规范键。
    pub fn session_key_map(&self, v: &Value) -> HashMap<String, String> {
        let mut m = HashMap::new();
        if let Some(sessions) = v.get("sessions").and_then(|s| s.as_array()) {
            for s in sessions {
                let node = s.get("node_id").and_then(|x| x.as_str()).unwrap_or("");
                let src = s
                    .get("source_session_id")
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                let id = s.get("id").and_then(|x| x.as_str()).unwrap_or("");
                m.insert(id.to_string(), Self::session_key(node, src));
            }
        }
        m
    }
}

fn blake3_hex(s: &str) -> String {
    metria_core::model::ContentHash::hash_str(s)
        .as_str()
        .to_string()
}

fn opt(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

fn bool_i(v: Option<&Value>) -> i64 {
    match v.and_then(|x| x.as_bool()) {
        Some(true) => 1,
        _ => 0,
    }
}

fn opt_bool_i(v: Option<&Value>) -> Option<i64> {
    v.and_then(|x| x.as_bool()).map(|b| if b { 1 } else { 0 })
}
