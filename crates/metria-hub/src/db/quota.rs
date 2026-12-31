//! Codex GPT 订阅额度的持久化与读取模型。
//!
//! 账号由哈希键合并；多节点是同一账号的替代观测者，不累加百分比。
//! 只保存服务端报告的状态变化，当前值和重置周期在读取侧推导。

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use metria_core::model::{QUOTA_PERCENT_BP_MAX, QUOTA_WINDOW_MINUTES_MAX};
use metria_storage::rusqlite::{params, Connection, OptionalExtension};
use metria_storage::StorageError;
use serde_json::{json, Value};

use crate::db::HubDb;

impl HubDb {
    /// 写入一条 quota 快照。返回 true 表示新状态、节点关联或新鲜度发生变化。
    ///
    /// 同一状态在稍后再次被观测时只推进 last_observed_at，不新增历史点；
    /// 精确重复（含相同 observed_at）返回 false，供 ingest 标记 duplicate。
    pub fn upsert_quota_snapshot(&self, v: &Value) -> Result<bool, StorageError> {
        let c = self.conn();
        Self::upsert_quota_snapshot_with(&c, v)
    }

    pub(crate) fn upsert_quota_snapshot_with(
        c: &Connection,
        v: &Value,
    ) -> Result<bool, StorageError> {
        let account_key = required_str(v, "account_key")?;
        validate_account_key(account_key)?;
        let client_id = required_str(v, "client_id")?;
        let node_id = required_str(v, "node_id")?;
        let source_id = required_str(v, "source_id")?;
        let limit_id = required_str(v, "limit_id")?;
        let plan_type = optional_trimmed_str(v, "plan_type")?;

        let window_minutes = v
            .get("window_minutes")
            .and_then(Value::as_i64)
            .ok_or_else(|| query_err("quota.window_minutes 必须是整数"))?;
        if !(1..=QUOTA_WINDOW_MINUTES_MAX).contains(&window_minutes) {
            return Err(query_err("quota.window_minutes 超出允许范围"));
        }
        let used_percent_bp = v
            .get("used_percent_bp")
            .and_then(Value::as_i64)
            .ok_or_else(|| query_err("quota.used_percent_bp 必须是整数"))?;
        if !(0..=i64::from(QUOTA_PERCENT_BP_MAX)).contains(&used_percent_bp) {
            return Err(query_err("quota.used_percent_bp 超出允许范围"));
        }
        let used_percent_bp = used_percent_bp as i32;

        let observed_at = required_time(v, "observed_at")?;
        let resets_at = optional_time(v, "resets_at")?;
        let resets_key = resets_at.map(canonical_time).unwrap_or_default();
        let observed_key = canonical_time(observed_at);
        let now = Utc::now().to_rfc3339();

        // 账号元数据：计划类型只在观测更新或此前未知时更新，迟到旧快照不覆盖新计划。
        let account_changed = upsert_account(
            c,
            account_key,
            client_id,
            plan_type,
            observed_at,
            &observed_key,
            &now,
        )?;

        // 历史状态：主键是账号/桶/窗口/重置时间/使用比例。
        let state_existing: Option<(String, Option<String>)> = c
            .query_row(
                "SELECT last_observed_at, plan_type FROM quota_window_states
                 WHERE account_key = ?1 AND limit_id = ?2 AND window_minutes = ?3
                   AND resets_at = ?4 AND used_percent_bp = ?5",
                params![
                    account_key,
                    limit_id,
                    window_minutes,
                    resets_key,
                    used_percent_bp
                ],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        let state_changed = match state_existing {
            None => {
                c.execute(
                    "INSERT INTO quota_window_states (
                         account_key, limit_id, window_minutes, resets_at, used_percent_bp,
                         plan_type, first_observed_at, last_observed_at, latest_node_id, latest_source_id
                     ) VALUES (?1,?2,?3,?4,?5,?6,?7,?7,?8,?9)",
                    params![
                        account_key,
                        limit_id,
                        window_minutes,
                        resets_key,
                        used_percent_bp,
                        plan_type,
                        observed_key,
                        node_id,
                        source_id,
                    ],
                )?;
                true
            }
            Some((last_observed, existing_plan)) => {
                let last_observed_at =
                    parse_time(&last_observed, "quota_window_states.last_observed_at")?;
                let next_plan = if plan_type.is_some()
                    && (existing_plan.is_none() || observed_at >= last_observed_at)
                {
                    plan_type
                } else {
                    existing_plan.as_deref()
                };
                let advanced =
                    observed_at > last_observed_at || next_plan != existing_plan.as_deref();
                if advanced {
                    c.execute(
                        "UPDATE quota_window_states SET
                             last_observed_at = CASE WHEN ?1 > last_observed_at THEN ?1 ELSE last_observed_at END,
                             latest_node_id = CASE WHEN ?1 > last_observed_at THEN ?2 ELSE latest_node_id END,
                             latest_source_id = CASE WHEN ?1 > last_observed_at THEN ?3 ELSE latest_source_id END,
                             plan_type = COALESCE(?4, plan_type)
                         WHERE account_key = ?5 AND limit_id = ?6 AND window_minutes = ?7
                           AND resets_at = ?8 AND used_percent_bp = ?9",
                        params![
                            observed_key,
                            node_id,
                            source_id,
                            next_plan,
                            account_key,
                            limit_id,
                            window_minutes,
                            resets_key,
                            used_percent_bp,
                        ],
                    )?;
                }
                advanced
            }
        };

        // 上报节点独立于状态行记录，保证同一状态被另一台电脑观测时仍可见。
        let node_existing: Option<String> = c
            .query_row(
                "SELECT last_observed_at FROM quota_reporting_nodes
                 WHERE account_key = ?1 AND node_id = ?2",
                params![account_key, node_id],
                |r| r.get(0),
            )
            .optional()?;
        let node_changed = match node_existing {
            None => {
                c.execute(
                    "INSERT INTO quota_reporting_nodes (account_key, node_id, last_observed_at)
                     VALUES (?1, ?2, ?3)",
                    params![account_key, node_id, observed_key],
                )?;
                true
            }
            Some(last_observed) => {
                let last = parse_time(&last_observed, "quota_reporting_nodes.last_observed_at")?;
                if observed_at > last {
                    c.execute(
                        "UPDATE quota_reporting_nodes SET last_observed_at = ?1
                         WHERE account_key = ?2 AND node_id = ?3",
                        params![observed_key, account_key, node_id],
                    )?;
                    true
                } else {
                    false
                }
            }
        };

        Ok(account_changed || state_changed || node_changed)
    }

    /// 账号级当前额度列表（每个账号/桶/窗口取最新观测状态）。
    pub(crate) fn list_quota_accounts(&self) -> Result<Vec<Value>, StorageError> {
        let c = self.read_conn();
        list_quota_accounts_with(&c, None)
    }

    /// 单账号一个窗口的历史与重置标记；账号或窗口不存在返回 None。
    pub(crate) fn quota_history(
        &self,
        account_id: &str,
        limit_id: &str,
        window_minutes: i64,
        days: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<Value>, StorageError> {
        let c = self.read_conn();
        quota_history_with(&c, account_id, limit_id, window_minutes, days, now)
    }
}

fn upsert_account(
    c: &Connection,
    account_key: &str,
    client_id: &str,
    plan_type: Option<&str>,
    observed_at: DateTime<Utc>,
    observed_key: &str,
    now: &str,
) -> Result<bool, StorageError> {
    let existing: Option<(Option<String>, String, String)> = c
        .query_row(
            "SELECT plan_type, first_observed_at, last_observed_at
             FROM quota_accounts WHERE account_key = ?1",
            [account_key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;

    let Some((existing_plan, existing_first, existing_last)) = existing else {
        c.execute(
            "INSERT INTO quota_accounts (
                 account_key, client_id, plan_type, first_observed_at, last_observed_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?4, ?5)",
            params![account_key, client_id, plan_type, observed_key, now],
        )?;
        return Ok(true);
    };

    let first = parse_time(&existing_first, "quota_accounts.first_observed_at")?;
    let last = parse_time(&existing_last, "quota_accounts.last_observed_at")?;
    let next_plan = if plan_type.is_some() && (existing_plan.is_none() || observed_at >= last) {
        plan_type.map(str::to_string)
    } else {
        existing_plan.clone()
    };
    let next_first = first.min(observed_at);
    let next_last = last.max(observed_at);
    let changed = next_plan != existing_plan || next_first != first || next_last != last;
    if changed {
        c.execute(
            "UPDATE quota_accounts SET client_id = ?1, plan_type = ?2,
                 first_observed_at = ?3, last_observed_at = ?4, updated_at = ?5
             WHERE account_key = ?6",
            params![
                client_id,
                next_plan,
                canonical_time(next_first),
                canonical_time(next_last),
                now,
                account_key,
            ],
        )?;
    }
    Ok(changed)
}

fn list_quota_accounts_with(
    c: &Connection,
    account_filter: Option<&str>,
) -> Result<Vec<Value>, StorageError> {
    let mut windows_by_account: HashMap<String, Vec<Value>> = HashMap::new();
    let mut window_plan_by_account: HashMap<String, String> = HashMap::new();
    // 按组查找最新状态时不要对全部历史行做 ROW_NUMBER 排序。先用覆盖索引
    // 列出窗口分组，再通过同一索引上的 rowid 子查询各取一行；保留期变长后
    // 仍只读取每组的当前行，避免总览额度请求随历史点数线性变慢。
    let mut window_stmt = c.prepare(
        "SELECT qs.account_key, qs.limit_id, qs.window_minutes, qs.resets_at,
                qs.used_percent_bp, qs.plan_type, qs.last_observed_at, qs.latest_node_id
         FROM (
             SELECT DISTINCT account_key, limit_id, window_minutes
             FROM quota_window_states
             WHERE (?1 IS NULL OR account_key = ?1)
         ) g
         JOIN quota_window_states qs ON qs.rowid = (
             SELECT q2.rowid
             FROM quota_window_states q2
             WHERE q2.account_key = g.account_key
               AND q2.limit_id = g.limit_id
               AND q2.window_minutes = g.window_minutes
             ORDER BY q2.last_observed_at DESC, q2.first_observed_at DESC,
                      q2.used_percent_bp DESC
             LIMIT 1
         )
         ORDER BY qs.account_key, qs.limit_id, qs.window_minutes",
    )?;
    let window_rows = window_stmt.query_map(params![account_filter], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, String>(7)?,
        ))
    })?;
    for row in window_rows {
        let (
            account_key,
            limit_id,
            window_minutes,
            resets_at,
            used_percent_bp,
            plan_type,
            observed_at,
            latest_node_id,
        ) = row?;
        if let Some(plan) = plan_type.filter(|p| !p.is_empty()) {
            window_plan_by_account
                .entry(account_key.clone())
                .or_insert(plan);
        }
        windows_by_account
            .entry(account_key)
            .or_default()
            .push(json!({
                "limit_id": limit_id,
                "window_minutes": window_minutes,
                "used_percent_bp": used_percent_bp,
                "resets_at": if resets_at.is_empty() { Value::Null } else { Value::String(resets_at) },
                "observed_at": observed_at,
                "latest_node_id": latest_node_id,
            }));
    }

    let mut nodes_by_account: HashMap<String, i64> = HashMap::new();
    let mut node_stmt = c.prepare(
        "SELECT account_key, COUNT(*) FROM quota_reporting_nodes
         WHERE (?1 IS NULL OR account_key = ?1) GROUP BY account_key",
    )?;
    let node_rows = node_stmt.query_map(params![account_filter], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })?;
    for row in node_rows {
        let (account_key, count) = row?;
        nodes_by_account.insert(account_key, count);
    }

    let mut account_stmt = c.prepare(
        "SELECT account_key, client_id, plan_type, first_observed_at, last_observed_at
         FROM quota_accounts
         WHERE (?1 IS NULL OR account_key = ?1)
         ORDER BY last_observed_at DESC, account_key ASC",
    )?;
    let account_rows = account_stmt.query_map(params![account_filter], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
        ))
    })?;

    let mut accounts = Vec::new();
    for row in account_rows {
        let (account_key, client_id, plan_type, first_observed_at, last_observed_at) = row?;
        let Some(windows) = windows_by_account.remove(&account_key) else {
            continue; // 没有有效窗口的账号不展示，避免生成空壳卡片
        };
        let plan_type = plan_type
            .filter(|p| !p.is_empty())
            .or_else(|| window_plan_by_account.remove(&account_key));
        accounts.push(json!({
            "id": account_key,
            "client_id": client_id,
            "plan_type": plan_type,
            "first_observed_at": first_observed_at,
            "last_observed_at": last_observed_at,
            "reporting_node_count": nodes_by_account.get(&account_key).copied().unwrap_or(0),
            "windows": windows,
        }));
    }
    Ok(accounts)
}

#[derive(Debug, Clone)]
struct StateRow {
    used_percent_bp: i64,
    first_observed_at: DateTime<Utc>,
    latest_node_id: String,
}

#[derive(Debug)]
struct QuotaPeriod {
    resets_at: String,
    start: DateTime<Utc>,
    rows: Vec<StateRow>,
}

fn quota_history_with(
    c: &Connection,
    account_id: &str,
    limit_id: &str,
    window_minutes: i64,
    days: i64,
    now: DateTime<Utc>,
) -> Result<Option<Value>, StorageError> {
    let accounts = list_quota_accounts_with(c, Some(account_id))?;
    let Some(account) = accounts.into_iter().next() else {
        return Ok(None);
    };
    if !account_has_window(&account, limit_id, window_minutes) {
        return Ok(None);
    }

    let cutoff = now - Duration::days(days);
    let cutoff_key = canonical_time(cutoff);
    let mut state_stmt = c.prepare(
        "SELECT resets_at, used_percent_bp, first_observed_at, latest_node_id
         FROM quota_window_states
         WHERE account_key = ?1 AND limit_id = ?2 AND window_minutes = ?3
           AND first_observed_at >= ?4
         ORDER BY first_observed_at ASC, last_observed_at ASC, used_percent_bp ASC",
    )?;
    let state_rows = state_stmt.query_map(
        params![account_id, limit_id, window_minutes, &cutoff_key],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        },
    )?;
    let mut grouped: HashMap<String, Vec<StateRow>> = HashMap::new();
    for row in state_rows {
        let (resets_at, used_percent_bp, first_raw, latest_node_id) = row?;
        let first_observed_at = parse_time(&first_raw, "quota_window_states.first_observed_at")?;
        grouped
            .entry(resets_at.clone())
            .or_default()
            .push(StateRow {
                used_percent_bp,
                first_observed_at,
                latest_node_id,
            });
    }

    // 首个范围内周期可能从截止时间之前延续过来。只补读截止时间前最后
    // 一条状态的重置时间：用于判断第一个新周期是正常还是提前重置，不把
    // 范围外的历史点读入内存。
    let before_resets: Option<String> = c
        .query_row(
            "SELECT resets_at
             FROM quota_window_states
             WHERE account_key = ?1 AND limit_id = ?2 AND window_minutes = ?3
               AND first_observed_at < ?4
             ORDER BY first_observed_at DESC, last_observed_at DESC, used_percent_bp DESC
             LIMIT 1",
            params![account_id, limit_id, window_minutes, &cutoff_key],
            |r| r.get(0),
        )
        .optional()?;

    let mut periods: Vec<QuotaPeriod> = grouped
        .into_iter()
        .map(|(resets_at, mut rows)| {
            rows.sort_by_key(|row| row.first_observed_at);
            let start = rows.first().map(|row| row.first_observed_at).unwrap_or(now);
            QuotaPeriod {
                resets_at,
                start,
                rows,
            }
        })
        .collect();
    periods.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| a.resets_at.cmp(&b.resets_at))
    });

    let first_resets = periods.first().map(|period| period.resets_at.as_str());
    if let Some(previous) = before_resets {
        if first_resets.is_some_and(|first| first != previous.as_str()) {
            periods.insert(
                0,
                QuotaPeriod {
                    resets_at: previous,
                    start: cutoff,
                    rows: Vec::new(),
                },
            );
        }
    }

    let mut points = Vec::new();
    for period in &periods {
        let resets_at = if period.resets_at.is_empty() {
            Value::Null
        } else {
            Value::String(period.resets_at.clone())
        };
        let period_id = if period.resets_at.is_empty() {
            "unknown".to_string()
        } else {
            period.resets_at.clone()
        };
        for row in &period.rows {
            points.push(json!({
                "observed_at": canonical_time(row.first_observed_at),
                "used_percent_bp": row.used_percent_bp,
                "resets_at": resets_at,
                "period_id": period_id,
                "node_id": row.latest_node_id,
            }));
        }
    }

    let mut resets = Vec::new();
    for idx in 1..periods.len() {
        let prev = &periods[idx - 1];
        let cur = &periods[idx];
        let prev_reset = if prev.resets_at.is_empty() {
            None
        } else {
            Some(parse_time(&prev.resets_at, "quota_previous_resets_at")?)
        };
        let cur_reset = if cur.resets_at.is_empty() {
            None
        } else {
            Some(parse_time(&cur.resets_at, "quota_current_resets_at")?)
        };
        let kind = match (prev_reset, cur_reset) {
            (Some(previous), Some(_)) => {
                if cur.start >= previous - Duration::minutes(5) {
                    "scheduled"
                } else {
                    "early"
                }
            }
            _ => "unknown",
        };
        if cur.start >= cutoff {
            resets.push(json!({
                "at": canonical_time(cur.start),
                "kind": kind,
                "from_resets_at": prev_reset.map(canonical_time),
                "to_resets_at": cur_reset.map(canonical_time),
            }));
        }
    }

    let mut node_stmt = c.prepare(
        "SELECT r.node_id, COALESCE(n.name, r.node_id), r.last_observed_at
         FROM quota_reporting_nodes r
         LEFT JOIN nodes n ON n.id = r.node_id
         WHERE r.account_key = ?1
         ORDER BY r.last_observed_at DESC, r.node_id ASC",
    )?;
    let reporting_nodes: Vec<Value> = node_stmt
        .query_map([account_id], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "last_observed_at": r.get::<_, String>(2)?,
            }))
        })?
        .filter_map(Result::ok)
        .collect();

    Ok(Some(json!({
        "account": account,
        "limit_id": limit_id,
        "window_minutes": window_minutes,
        "days": days,
        "reporting_nodes": reporting_nodes,
        "points": points,
        "resets": resets,
    })))
}

fn account_has_window(account: &Value, limit_id: &str, window_minutes: i64) -> bool {
    account
        .get("windows")
        .and_then(Value::as_array)
        .is_some_and(|windows| {
            windows.iter().any(|window| {
                window.get("limit_id").and_then(Value::as_str) == Some(limit_id)
                    && window.get("window_minutes").and_then(Value::as_i64) == Some(window_minutes)
            })
        })
}

fn required_str<'a>(v: &'a Value, field: &str) -> Result<&'a str, StorageError> {
    v.get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| query_err(format!("quota.{field} 缺失或为空")))
}

fn optional_trimmed_str<'a>(v: &'a Value, field: &str) -> Result<Option<&'a str>, StorageError> {
    match v.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .map(str::trim)
            .map(|s| (!s.is_empty()).then_some(s))
            .ok_or_else(|| query_err(format!("quota.{field} 必须是字符串"))),
    }
}

fn validate_account_key(account_key: &str) -> Result<(), StorageError> {
    if account_key.len() != 64 || !account_key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(query_err("quota.account_key 必须是 64 位十六进制哈希"));
    }
    Ok(())
}

fn required_time(v: &Value, field: &str) -> Result<DateTime<Utc>, StorageError> {
    let raw = required_str(v, field)?;
    parse_time(raw, field)
}

fn optional_time(v: &Value, field: &str) -> Result<Option<DateTime<Utc>>, StorageError> {
    match v.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let raw = value
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| query_err(format!("quota.{field} 必须是 RFC3339 时间")))?;
            parse_time(raw, field).map(Some)
        }
    }
}

fn parse_time(raw: &str, field: &str) -> Result<DateTime<Utc>, StorageError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| query_err(format!("quota {field} 时间非法: {e}")))
}

fn canonical_time(t: DateTime<Utc>) -> String {
    t.to_rfc3339()
}

fn query_err(message: impl Into<String>) -> StorageError {
    StorageError::Query(message.into())
}
