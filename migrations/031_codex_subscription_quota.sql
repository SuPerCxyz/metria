-- Codex GPT 订阅额度：账号级当前状态、状态变化历史和上报节点。
-- 原始账号标识不进入 Hub；account_key 是 Agent 计算的域隔离哈希。
CREATE TABLE IF NOT EXISTS quota_accounts (
    account_key        TEXT PRIMARY KEY,
    client_id          TEXT NOT NULL,
    plan_type          TEXT,
    first_observed_at  TEXT NOT NULL,
    last_observed_at   TEXT NOT NULL,
    updated_at         TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_quota_accounts_last_observed
    ON quota_accounts(last_observed_at DESC);

CREATE TABLE IF NOT EXISTS quota_window_states (
    account_key         TEXT NOT NULL REFERENCES quota_accounts(account_key) ON DELETE CASCADE,
    limit_id            TEXT NOT NULL,
    window_minutes      INTEGER NOT NULL CHECK (window_minutes > 0),
    resets_at           TEXT NOT NULL DEFAULT '',
    used_percent_bp     INTEGER NOT NULL CHECK (used_percent_bp >= 0 AND used_percent_bp <= 10000),
    plan_type           TEXT,
    first_observed_at   TEXT NOT NULL,
    last_observed_at    TEXT NOT NULL,
    latest_node_id      TEXT NOT NULL,
    latest_source_id    TEXT,
    PRIMARY KEY (account_key, limit_id, window_minutes, resets_at, used_percent_bp)
);

CREATE INDEX IF NOT EXISTS idx_quota_states_latest
    ON quota_window_states(account_key, limit_id, window_minutes, last_observed_at DESC);
CREATE INDEX IF NOT EXISTS idx_quota_states_history
    ON quota_window_states(account_key, limit_id, window_minutes, first_observed_at);
CREATE INDEX IF NOT EXISTS idx_quota_states_last_observed
    ON quota_window_states(last_observed_at);

CREATE TABLE IF NOT EXISTS quota_reporting_nodes (
    account_key       TEXT NOT NULL REFERENCES quota_accounts(account_key) ON DELETE CASCADE,
    node_id           TEXT NOT NULL,
    last_observed_at  TEXT NOT NULL,
    PRIMARY KEY (account_key, node_id)
);

CREATE INDEX IF NOT EXISTS idx_quota_nodes_last_observed
    ON quota_reporting_nodes(last_observed_at);
CREATE INDEX IF NOT EXISTS idx_quota_nodes_account_last
    ON quota_reporting_nodes(account_key, last_observed_at DESC);
