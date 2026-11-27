-- 页面查询用覆盖索引读用户消息、缓存节省统计与历史时长校验。
CREATE INDEX idx_messages_user_created
    ON messages(created_at) WHERE role = 'user';
CREATE INDEX idx_calls_cache_read
    ON model_calls(model_normalized, started_at, cache_read_tokens) WHERE cache_read_tokens > 0;
CREATE INDEX idx_calls_started_duration
    ON model_calls(started_at, duration_ms);
CREATE INDEX idx_calls_first_response
    ON model_calls(started_at, first_response_at, duration_ms) WHERE first_response_at IS NOT NULL;
CREATE INDEX idx_calls_model_time
    ON model_calls(model_normalized, started_at);

-- 026 的 (session_id, started_at, id) 已涵盖按会话查找与分页。
DROP INDEX IF EXISTS idx_calls_session;
DROP INDEX IF EXISTS idx_tools_session;

ANALYZE messages;
ANALYZE model_calls;
ANALYZE tool_events;
ANALYZE usage_events;
