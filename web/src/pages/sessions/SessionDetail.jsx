// 会话详情：摘要 + 趋势图 + Token 构成 + 模型调用列表 + 错误异常。

import React, { useEffect, useMemo, useRef, useState } from 'react'
import { Link, useParams, useNavigate } from 'react-router-dom'
import PageHeader from '../../components/common/PageHeader'
import DetailSummary from '../../components/common/DetailSummary'
import StatusBadge from '../../components/common/StatusBadge'
import DataTable from '../../components/tables/DataTable'
import TrendChart from '../../components/charts/TrendChart'
import Segmented from '../../components/ui/Segmented'
import { ErrorState, LoadingSkeleton, EmptyState } from '../../components/feedback/Feedback'
import { api } from '../../services/api'
import { useQuery } from '../../hooks/useQuery'
import { useTimeRange } from '../../hooks/useTimeRange'
import { useNodeNames } from '../../hooks/useNodeNames'
import { usePagedSessionList } from '../../hooks/usePagedSessionList'
import { useVisibleActivation, useVisibleQuery } from '../../hooks/useVisibleQuery'
import { useVirtualizer } from '@tanstack/react-virtual'
import { buildSessionTrend } from './sessionTrend'
import { trendViewState } from './trendState'
import { fmtTokensShort, fmtUsd, fmtDateTime, fmtDuration, fmtSessionTitle, sumTokens, outputTokens } from '../../services/format'

const TREND_TABS = [
  { key: 'tokens', label: 'Token' },
  { key: 'cost', label: '费用' },
  { key: 'latency', label: '平均延迟' },
]

export default function SessionDetail() {
  const { id } = useParams()
  const navigate = useNavigate()
  const { range } = useTimeRange()
  const [trendTab, setTrendTab] = useState('tokens')
  const path = `/sessions/${encodeURIComponent(id)}`

  const query = useQuery(`session-detail-${id}`, () => api(path))
  const stats = useQuery(`session-stats-${id}`, () => api(`${path}/stats`))
  const nodeNames = useNodeNames()
  const timelineSection = useVisibleActivation(id)
  const callsSection = useVisibleActivation(id)
  const toolsSection = useVisibleActivation(id)
  const timeline = usePagedSessionList(`${path}/timeline`, 'messages', { enabled: timelineSection.ready, firstLimit: 25 })
  const calls = usePagedSessionList(`${path}/calls`, 'calls', { enabled: callsSection.ready })
  const tools = usePagedSessionList(`${path}/tools`, 'tools', { enabled: toolsSection.ready })
  const subagents = useVisibleQuery(`session-subagents-${id}`, () => api(`${path}/subagents`), { scope: id })

  const callList = calls.items
  const messageList = timeline.items
  const toolList = tools.items
  const subagentRelations = subagents.data?.relations || []
  const subagentChildren = subagents.data?.children || []
  const subagentTotals = subagents.data?.totals || null

  const trendData = useMemo(
    () => buildSessionTrend(stats.data?.series, trendTab),
    [stats.data, trendTab],
  )
  const trendState = trendViewState({
    // SWR 命中缓存时保留图表，只有首次无数据才显示加载态。
    loading: stats.loading && !stats.data,
    error: stats.error,
    labels: trendData.labels,
  })

  const formatY = (v) => {
    if (trendTab === 'tokens') return fmtTokensShort(v)
    if (trendTab === 'cost') return fmtUsd(v)
    return fmtDuration(v)
  }

  const callColumns = [
    { key: 'started_at', label: '调用时间', sortable: true, render: (r) => fmtDateTime(r.started_at) },
    { key: 'model', label: '模型', render: (r) => r.model || '—' },
    { key: 'input_tokens', label: '输入 Token', render: (r) => fmtTokensShort(r.input_tokens) },
    { key: 'output_tokens', label: '输出 Token', sortValue: (r) => outputTokens(r), render: (r) => fmtTokensShort(outputTokens(r)) },
    { key: 'cache_read_tokens', label: '缓存 Token', render: (r) => fmtTokensShort(r.cache_read_tokens) },
    { key: 'calculated_cost_micro_usd', label: '费用', sortValue: (r) => r.reported_cost_micro_usd ?? r.calculated_cost_micro_usd ?? r.estimated_cost_micro_usd, render: (r) => fmtUsd(r.reported_cost_micro_usd ?? r.calculated_cost_micro_usd ?? r.estimated_cost_micro_usd) },
    { key: 'duration_ms', label: '响应时间', hideWhenEmpty: true, render: (r) => fmtDuration(r.duration_ms) },
    { key: 'status', label: '状态', render: (r) => <StatusBadge status={r.status} /> },
  ]

  const toolColumns = [
    { key: 'started_at', label: '时间', sortable: true, render: (r) => fmtDateTime(r.started_at) },
    { key: 'name', label: '工具', render: (r) => r.name || '—' },
    { key: 'tool_type', label: '类型', render: (r) => r.tool_type || '—' },
    { key: 'status', label: '状态', render: (r) => <StatusBadge status={r.status} /> },
    { key: 'input_length', label: '输入长度', render: (r) => Number(r.input_length ?? 0).toLocaleString() },
    { key: 'output_length', label: '输出长度', render: (r) => Number(r.output_length ?? 0).toLocaleString() },
  ]

  const childColumns = [
    { key: 'title', label: '标题', render: (r) => <span className="block min-w-[8rem] max-w-[16rem] truncate" title={r.title || r.source_session_id}>{r.title || r.source_session_id}</span> },
    { key: 'model', label: '模型', render: (r) => r.model || '—' },
    { key: 'model_call_count', label: '调用数', sortValue: (r) => r.model_call_count, render: (r) => Number(r.model_call_count ?? 0).toLocaleString() },
    { key: 'input_tokens', label: '输入 Token', render: (r) => fmtTokensShort(r.input_tokens) },
    { key: 'output', label: '输出（含推理）', sortValue: (r) => outputTokens(r), render: (r) => fmtTokensShort(outputTokens(r)) },
    { key: 'cache_read_tokens', label: '缓存读取', render: (r) => fmtTokensShort(r.cache_read_tokens) },
    { key: 'cost', label: '费用', sortValue: (r) => r.calculated_cost_micro_usd ?? r.estimated_cost_micro_usd, render: (r) => fmtUsd(r.calculated_cost_micro_usd ?? r.estimated_cost_micro_usd) },
    { key: 'last_activity_at', label: '最近活动', sortValue: (r) => r.last_activity_at || r.started_at, render: (r) => fmtDateTime(r.last_activity_at || r.started_at) },
    { key: 'status', label: '状态', render: (r) => <StatusBadge status={r.status} /> },
  ]


  if (query.error) return <ErrorState error={query.error} onRetry={query.refresh} />
  if (query.loading || (query.data?.session?.id && query.data.session.id !== id)) return <LoadingSkeleton rows={8} />
  const s = query.data?.session || {}

  return (
    <>
      <PageHeader
        back={<Link to="/sessions" className="text-sm text-indigo-600 dark:text-indigo-400 hover:underline">← 返回会话</Link>}
        title="会话详情"
        subtitle={
          <span className="inline-flex flex-wrap items-center gap-2">
            {s.parent_session_id && (
              <span className="inline-flex items-center rounded-full bg-violet-600 px-2 py-0.5 text-xs font-medium text-white">子 Agent 会话</span>
            )}
            {s.client_id} · {nodeNames[s.node_id] || s.node_id} · <StatusBadge status={s.status} />
          </span>
        }
      />

      {s.parent_session_id && (
        <p className="mb-3 text-sm">
          <Link to={`/sessions/${encodeURIComponent(s.parent_session_id)}`} className="text-indigo-600 hover:underline dark:text-indigo-400">← 返回主会话</Link>
        </p>
      )}

      <DetailSummary
        items={[
          { label: '标题', value: <span className="block max-w-[14rem] truncate" title={fmtSessionTitle(s.title, s.started_at)}>{fmtSessionTitle(s.title, s.started_at)}</span> },
          { label: '会话 ID', value: <span className="block min-w-0 truncate font-sans" title={s.id || ''} aria-label={`完整会话 ID：${s.id || '未知'}`}>{compactSessionId(s.id)}</span> },
          { label: 'Agent', value: s.client_id || '—' },
          { label: '节点', value: nodeNames[s.node_id] || s.node_id || '—' },
          { label: '开始时间', value: fmtDateTime(s.started_at) },
          { label: '结束时间', value: fmtDateTime(s.last_activity_at || s.ended_at || s.started_at) },
          { label: '持续时间', value: fmtDuration((new Date(s.last_activity_at || s.ended_at || Date.now()) - new Date(s.started_at)).valueOf()) },
          { label: '调用次数', value: String(s.model_call_count ?? 0) },
          { label: '总 Token', value: fmtTokensShort(sumTokens(s)) },
          { label: '总费用', value: fmtUsd(s.reported_cost_micro_usd ?? s.calculated_cost_micro_usd ?? s.estimated_cost_micro_usd) },
          { label: '模型', value: s.model || '—' },
        ]}
      />

      <StartupContext session={s} nodeName={nodeNames[s.node_id] || s.node_id} />

      <div className="mt-4 bg-white dark:bg-gray-800 shadow-xs rounded-2xl border border-gray-200 dark:border-gray-700/60 p-6">
        <div className="flex items-center justify-between mb-4 flex-wrap gap-3">
          <h2 className="text-lg font-bold text-gray-800 dark:text-gray-100">会话趋势</h2>
          <Segmented items={TREND_TABS} value={trendTab} onChange={setTrendTab} />
        </div>
        {trendState === 'loading' && <LoadingSkeleton rows={4} />}
        {trendState === 'error' && <ErrorState error={stats.error} onRetry={stats.refresh} />}
        {trendState === 'empty' && <EmptyState title="该会话暂无模型调用" />}
        {trendState === 'chart' && (
          <TrendChart
            labels={trendData.labels}
            values={trendData.values}
            range={range}
            height={320}
            formatY={formatY}
            ariaLabel={trendTab === 'latency' ? '平均延迟趋势' : '会话趋势'}
          />
        )}
      </div>

      <div className="mt-4 bg-white dark:bg-gray-800 shadow-xs rounded-2xl border border-gray-200 dark:border-gray-700/60 p-6">
        <h2 className="text-lg font-bold text-gray-800 dark:text-gray-100 mb-4">Token 构成</h2>
        <div className="flex flex-wrap gap-6">
          <div className="flex items-baseline gap-2">
            <span className="text-2xl font-bold text-gray-800 dark:text-gray-100 tabular-nums">{fmtTokensShort(s.input_tokens)}</span>
            <span className="text-sm text-gray-500 dark:text-gray-400">输入</span>
          </div>
          <div className="flex items-baseline gap-2">
            <span className="text-2xl font-bold text-gray-800 dark:text-gray-100 tabular-nums">{fmtTokensShort(outputTokens(s))}</span>
            <span className="text-sm text-gray-500 dark:text-gray-400">输出（含推理）</span>
          </div>
          <div className="flex items-baseline gap-2">
            <span className="text-2xl font-bold text-gray-800 dark:text-gray-100 tabular-nums">{fmtTokensShort(s.cache_read_tokens)}</span>
            <span className="text-sm text-gray-500 dark:text-gray-400">缓存</span>
          </div>
          <div className="flex items-baseline gap-2">
            <span className="text-2xl font-bold text-gray-800 dark:text-gray-100 tabular-nums">{fmtTokensShort(s.reasoning_tokens)}</span>
            <span className="text-sm text-gray-500 dark:text-gray-400">其中推理</span>
          </div>
        </div>
      </div>

      <ConversationTimeline sectionRef={timelineSection.ref} query={timeline} messages={messageList} total={timeline.total} hasMore={timeline.hasMore} loadingMore={timeline.loadingMore} onLoadMore={timeline.loadMore} />

      <div ref={subagents.ref} className="min-h-px">
        {subagents.ready && (subagents.loading || subagents.error || subagentRelations.length > 0) && (
          <div className="mt-4 bg-white dark:bg-gray-800 shadow-xs rounded-2xl border border-gray-200 dark:border-gray-700/60 p-6">
            <div className="mb-4 flex flex-wrap items-center justify-between gap-3">
              <h2 className="text-lg font-bold text-gray-800 dark:text-gray-100">子 Agent 使用情况</h2>
              {subagentTotals?.children > 0 && (
                <span className="text-sm tabular-nums text-gray-500 dark:text-gray-400">
                  {subagentTotals.children} 个子会话 · {Number(subagentTotals.model_calls ?? 0).toLocaleString()} 次调用 · {fmtTokensShort(sumTokens(subagentTotals))} Token
                  {subagentTotals.cost_micro_usd != null ? ` · ${fmtUsd(subagentTotals.cost_micro_usd)}` : ' · 费用不可用'}
                </span>
              )}
            </div>
            {subagents.loading && !subagents.data && <LoadingSkeleton rows={3} />}
            {subagents.error && <ErrorState error={subagents.error} onRetry={subagents.refresh} />}
            {subagentTotals?.children > 0 && (
              <DataTable columns={childColumns} data={subagentChildren} pageSize={8} onRowClick={(r) => navigate(`/sessions/${encodeURIComponent(r.id)}`)} />
            )}
            {subagentRelations.length > 0 && !subagentTotals?.children && (
              <p className="text-sm text-gray-500 dark:text-gray-400">
                关联的 {subagentRelations.length} 个子 Agent 未单独采集（用量已并入本会话）。
              </p>
            )}
          </div>
        )}
      </div>

      <div ref={callsSection.ref} className="mt-4 bg-white dark:bg-gray-800 shadow-xs rounded-2xl border border-gray-200 dark:border-gray-700/60 p-4">
        <div className="flex flex-wrap items-center justify-between gap-2 p-2">
          <h2 className="text-lg font-bold text-gray-800 dark:text-gray-100">模型调用列表</h2>
          <span className="text-xs tabular-nums text-gray-400 dark:text-gray-500">
            已加载 {callList.length.toLocaleString()} / {calls.total != null ? calls.total.toLocaleString() : '—'} 次调用
          </span>
        </div>
        {calls.loading && callList.length === 0 && <LoadingSkeleton rows={4} />}
        {calls.error && <ErrorState error={calls.error} onRetry={calls.refresh} />}
        {((!calls.loading && !calls.error) || callList.length > 0) && (
          <DataTable columns={callColumns} data={callList} pageSize={12} onRowClick={(r) => navigate(`/calls/${encodeURIComponent(r.id)}`, { state: { from: path } })} />
        )}
        {calls.hasMore && (
          <div className="flex justify-center p-3">
            <button type="button" onClick={calls.loadMore} disabled={calls.loading || calls.loadingMore} className="rounded-lg border border-gray-200 px-4 py-2 text-sm text-gray-600 hover:bg-gray-50 disabled:opacity-50 dark:border-gray-700 dark:text-gray-300 dark:hover:bg-gray-700/40">
              {calls.loadingMore ? '加载中…' : '加载更多调用'}
            </button>
          </div>
        )}
      </div>

      <div ref={toolsSection.ref} className="min-h-px">
        {toolsSection.ready && (tools.loading || tools.error || toolList.length > 0 || tools.total > 0) && (
          <div className="mt-4 bg-white dark:bg-gray-800 shadow-xs rounded-2xl border border-gray-200 dark:border-gray-700/60 p-4">
            <div className="flex flex-wrap items-center justify-between gap-2 p-2">
              <h2 className="text-lg font-bold text-gray-800 dark:text-gray-100">工具调用</h2>
              <span className="text-xs tabular-nums text-gray-400 dark:text-gray-500">
                已加载 {toolList.length.toLocaleString()} / {tools.total != null ? tools.total.toLocaleString() : '—'} 次工具
              </span>
            </div>
            {tools.loading && toolList.length === 0 && <LoadingSkeleton rows={3} />}
            {tools.error && <ErrorState error={tools.error} onRetry={tools.refresh} />}
            {((!tools.loading && !tools.error) || toolList.length > 0) && <DataTable columns={toolColumns} data={toolList} pageSize={10} />}
            {tools.hasMore && (
              <div className="flex justify-center p-3">
                <button type="button" onClick={tools.loadMore} disabled={tools.loading || tools.loadingMore} className="rounded-lg border border-gray-200 px-4 py-2 text-sm text-gray-600 hover:bg-gray-50 disabled:opacity-50 dark:border-gray-700 dark:text-gray-300 dark:hover:bg-gray-700/40">
                  {tools.loadingMore ? '加载中…' : '加载更多工具'}
                </button>
              </div>
            )}
          </div>
        )}
      </div>

      {(stats.data?.error_count ?? 0) > 0 && (
        <div className="mt-4 bg-white dark:bg-gray-800 shadow-xs rounded-2xl border border-red-200 dark:border-red-800/60 p-6">
          <h2 className="text-lg font-bold text-red-600 dark:text-red-400 mb-4">错误和异常</h2>
          <p className="mb-3 text-sm text-gray-600 dark:text-gray-300">
            当前会话共 <strong>{stats.data.error_count.toLocaleString()}</strong> 次失败调用（统计来自全量数据，不受列表分页影响）。
          </p>
          <div className="flex flex-wrap gap-2">
            {(stats.data.status_counts || []).map((item) => (
              <span key={item.status} className="inline-flex items-center gap-2 rounded-lg bg-red-50 px-3 py-1.5 text-sm dark:bg-red-400/5">
                <StatusBadge status={item.status} />
                <span className="tabular-nums text-gray-600 dark:text-gray-300">{Number(item.count ?? 0).toLocaleString()}</span>
              </span>
            ))}
          </div>
        </div>
      )}
    </>
  )
}

function compactSessionId(value) {
  if (!value) return '—'
  if (value.length <= 28) return value
  return `${value.slice(0, 18)}…${value.slice(-7)}`
}

function StartupContext({ session, nodeName }) {
  return (
    <div className="mt-4 bg-white dark:bg-gray-800 shadow-xs rounded-2xl border border-gray-200 dark:border-gray-700/60 p-5">
      <div className="mb-4">
        <h2 className="text-lg font-bold text-gray-800 dark:text-gray-100">会话启动信息</h2>
        <p className="mt-1 text-xs text-gray-400 dark:text-gray-500">只读展示已采集的会话上下文，不执行或恢复历史命令。</p>
      </div>
      <div className="grid grid-cols-2 gap-3 sm:grid-cols-4">
        <ContextItem label="Agent" value={session.client_id || '—'} />
        <ContextItem label="模型" value={session.model || '—'} />
        <ContextItem label="节点" value={nodeName || '—'} />
        <ContextItem label="开始时间" value={fmtDateTime(session.started_at)} />
      </div>
      <div className="mt-3 grid grid-cols-1 gap-3 sm:grid-cols-2">
        <ContextItem label="来源会话 ID" value={session.source_session_id || '—'} />
        <div className="rounded-xl bg-gray-50 p-3 dark:bg-gray-700/30">
          <div className="text-xs text-gray-400 dark:text-gray-500">启动命令</div>
          {session.startup_command ? (
            <pre className="mt-1 max-h-32 overflow-auto whitespace-pre-wrap break-words text-xs text-gray-700 dark:text-gray-200">{session.startup_command}</pre>
          ) : (
            <div className="mt-1 text-sm text-gray-500 dark:text-gray-400">未记录启动命令</div>
          )}
        </div>
      </div>
    </div>
  )
}

function ContextItem({ label, value }) {
  return (
    <div className="min-w-0 rounded-xl bg-gray-50 p-3 dark:bg-gray-700/30">
      <div className="text-xs text-gray-400 dark:text-gray-500">{label}</div>
      <div className="mt-1 truncate text-sm font-semibold text-gray-700 dark:text-gray-200" title={value}>{value}</div>
    </div>
  )
}

function ConversationTimeline({ sectionRef, query, messages, total, hasMore, loadingMore, onLoadMore }) {
  const parentRef = useRef(null)
  const sentinelRef = useRef(null)
  const virtualizer = useVirtualizer({
    count: messages.length,
    getScrollElement: () => parentRef.current,
    estimateSize: () => 140,
    overscan: 5,
  })
  const setSize = total ?? messages.length

  useEffect(() => {
    const sentinel = sentinelRef.current
    if (!sentinel || !hasMore) return undefined
    if (typeof IntersectionObserver === 'undefined') return undefined
    const observer = new IntersectionObserver((entries) => {
      if (entries.some((entry) => entry.isIntersecting)) onLoadMore()
    }, { root: parentRef.current, rootMargin: '200px' })
    observer.observe(sentinel)
    return () => observer.disconnect()
  }, [hasMore, onLoadMore, query.error, query.loading])

  return (
    <div ref={sectionRef} className="mt-4 bg-white dark:bg-gray-800 shadow-xs rounded-2xl border border-gray-200 dark:border-gray-700/60 p-5">
      <div className="flex items-center justify-between gap-3 mb-4">
        <div>
          <h2 className="text-lg font-bold text-gray-800 dark:text-gray-100">对话列表</h2>
          <p className="mt-1 text-xs text-gray-400 dark:text-gray-500">按会话发生顺序展示已采集的消息，长列表使用虚拟滚动。</p>
        </div>
        {messages.length > 0 && (
          <span className="text-xs tabular-nums text-gray-400 dark:text-gray-500">
            已加载 {messages.length.toLocaleString()} / {setSize.toLocaleString()} 条
          </span>
        )}
      </div>
      {query.loading && <LoadingSkeleton rows={4} />}
      {query.error && <ErrorState error={query.error} onRetry={query.refresh} />}
      {!query.loading && !query.error && messages.length === 0 && <EmptyState title="暂无对话内容" desc="当前会话没有可展示的消息，或内容保存策略未记录正文。" />}
      {!query.loading && !query.error && messages.length > 0 && (
        <>
          <div
            ref={parentRef}
            role="list"
            aria-label="对话消息列表"
            className="max-h-[640px] overflow-auto pr-1"
          >
            <div style={{ height: `${virtualizer.getTotalSize()}px`, position: 'relative' }}>
              {virtualizer.getVirtualItems().map((item) => {
                const message = messages[item.index]
                return (
                  <div
                    key={message.id || item.index}
                    ref={virtualizer.measureElement}
                    data-index={item.index}
                    role="listitem"
                    aria-setsize={setSize}
                    aria-posinset={item.index + 1}
                    className="pb-3"
                    style={{
                      position: 'absolute',
                      top: 0,
                      left: 0,
                      width: '100%',
                      transform: `translateY(${item.start}px)`,
                    }}
                  >
                    <ConversationMessage message={message} />
                  </div>
                )
              })}
            </div>
            <div ref={sentinelRef} className="h-px" aria-hidden="true" />
          </div>
          <div className="mt-3 flex justify-center">
            {hasMore ? (
              <button
                type="button"
                onClick={onLoadMore}
                disabled={loadingMore}
                className="rounded-lg border border-gray-200 px-4 py-2 text-sm text-gray-600 hover:bg-gray-50 disabled:opacity-50 dark:border-gray-700 dark:text-gray-300 dark:hover:bg-gray-700/40"
              >
                {loadingMore ? '加载中…' : '加载更多消息'}
              </button>
            ) : (
              <span className="text-xs text-gray-400 dark:text-gray-500">已加载全部消息</span>
            )}
          </div>
        </>
      )}
    </div>
  )
}

function ConversationMessage({ message }) {
  const role = {
    user: '用户',
    assistant: '助手',
    system: '系统',
    tool: '工具',
  }[message.role] || message.role || '消息'
  const roleTone = message.role === 'user'
    ? 'border-indigo-200 dark:border-indigo-800/60'
    : message.role === 'assistant'
      ? 'border-emerald-200 dark:border-emerald-800/60'
      : 'border-gray-200 dark:border-gray-700/60'
  const content = message.redacted
    ? '正文已按隐私策略脱敏。'
    : message.content || (message.content_length > 0
      ? `正文未保存（仅保留元数据，长度 ${message.content_length} 字符）。`
      : '无正文内容。')
  return (
    <article className={`rounded-xl border-l-4 bg-gray-50 p-4 dark:bg-gray-700/30 ${roleTone}`}>
      <div className="mb-2 flex items-center justify-between gap-3">
        <span className="text-sm font-semibold text-gray-700 dark:text-gray-200">{role}</span>
        <time className="shrink-0 text-xs text-gray-400 dark:text-gray-500 tabular-nums">{fmtDateTime(message.created_at)}</time>
      </div>
      <div className={`max-h-80 overflow-auto whitespace-pre-wrap break-words text-sm leading-6 ${message.content ? 'text-gray-700 dark:text-gray-200' : 'text-gray-400 dark:text-gray-500'}`}>
        {content}
      </div>
    </article>
  )
}
