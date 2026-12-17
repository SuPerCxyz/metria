-- 时间窗口先定位消息和工具，关联筛选无需回表读取正文。
-- 缓存统计按节点、客户端筛选时直接在窗口内汇总，纯模型查询保留 029 的索引。
CREATE INDEX idx_messages_window ON messages(created_at, session_id, role);
CREATE INDEX idx_tools_window ON tool_events(started_at, session_id);
CREATE INDEX idx_calls_cache_window ON model_calls(started_at, model_normalized, cache_read_tokens, client_id, node_id) WHERE cache_read_tokens > 0;
ANALYZE idx_messages_window;
ANALYZE idx_tools_window;
ANALYZE idx_calls_cache_window;

-- 常规模型直接查小写键。通配符、空白及非 ASCII 模式交由价格引擎精确匹配。
CREATE INDEX idx_rules_active_match ON pricing_rules (
    CASE WHEN model_pattern GLOB '*[?*]*' OR model_pattern GLOB '*[^!-~]*'
         THEN '*' ELSE lower(model_pattern) END
) WHERE enabled = 1;
