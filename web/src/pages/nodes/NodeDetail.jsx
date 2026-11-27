// 节点详情：摘要 + 趋势 + 节点上的 Agent + 使用的模型 + 最近会话 + 上报状态。

import React, { useMemo } from 'react'
import { Link, useParams, useNavigate } from 'react-router-dom'
import PageHeader from '../../components/common/PageHeader'
import DetailSummary from '../../components/common/DetailSummary'
import SortableList from '../../components/common/SortableList'
import StatusBadge from '../../components/common/StatusBadge'
import TrendChart from '../../components/charts/TrendChart'
import RankingList from '../../components/cards/RankingList'
import { ErrorState, LoadingSkeleton, EmptyState } from '../../components/feedback/Feedback'
import { api, q, rangeParams } from '../../services/api'
import { useQuery } from '../../hooks/useQuery'
import { useTimeRange } from '../../hooks/useTimeRange'
import { fmtTokensShort, fmtUsd, fmtPct100, fmtDateTime, fmtRelative, fmtAgentAddress, fmtSessionTitle, sumTokens, cacheHitRate } from '../../services/format'

export default function NodeDetail() {
  const { id } = useParams()
  const navigate = useNavigate()
  const { range } = useTimeRange()
  const params = rangeParams(range)

  const query = useQuery(`node-detail-${id}${q(params)}`, () => api(`/nodes/${encodeURIComponent(id)}${q(params)}`))
  const series = useQuery(`node-ts-${id}${q(params)}`, () => api(`/usage/timeseries${q({ ...params, node_id: id })}`))

  const trend = useMemo(() => ({
    labels: (series.data?.series || []).map((p) => p.bucket),
    values: (series.data?.series || []).map((p) => sumTokens(p)),
  }), [series.data])

  if (query.error) return <ErrorState error={query.error} onRetry={query.refresh} />
  if (query.loading) return <LoadingSkeleton rows={8} />
  const n = query.data?.node || {}
  const rs = query.data?.range_summary || {}

  const isOnline = n.status === 'online' || n.status === 'active'

  return (
    <>
      <PageHeader
        back={<Link to="/nodes" className="text-sm text-indigo-600 dark:text-indigo-400 hover:underline">← 返回节点</Link>}
        title={n.name || id}
        subtitle={<span>{n.id} · <StatusBadge status={n.status} /></span>}
      />

      {!isOnline && (
        <div className="mb-4 px-4 py-3 rounded-xl border border-amber-200 dark:border-amber-800 bg-amber-50 dark:bg-amber-400/5 text-sm text-amber-700 dark:text-amber-400">
          节点离线或停止上报，最近上报：{fmtRelative(n.last_seen_at)}
        </div>
      )}

      {n.agent_url && (
        <div className="mb-4 px-4 py-3 rounded-xl border border-gray-200 dark:border-gray-700/60 bg-gray-50 dark:bg-gray-800/60 text-sm text-gray-600 dark:text-gray-300">
          <span className="font-medium">Pull 模式</span> · Hub 主动拉取 <code className="font-mono text-xs">{fmtAgentAddress(n.agent_url)}</code>
          {n.last_pull_at && <> · 最近拉取 <span title={fmtDateTime(n.last_pull_at)}>{fmtRelative(n.last_pull_at)}</span></>}
          {n.last_pull_error && <span className="text-red-600 dark:text-red-400"> · 最近失败：{n.last_pull_error}</span>}
        </div>
      )}

      <DetailSummary
        items={[
          { label: '平台', value: `${n.platform || '—'} / ${n.architecture || '—'}` },
          { label: '状态', value: n.status || '—' },
          { label: 'Agent 数量', value: String((query.data?.collectors || []).length) },
          { label: '会话数', value: String(rs.sessions ?? '—') },
          { label: 'Token', value: fmtTokensShort(sumTokens(rs)) },
          { label: '缓存命中率', value: cacheHitRate(rs) != null ? fmtPct100(cacheHitRate(rs)) : '—' },
          { label: '费用', value: fmtUsd(rs.cost_micro_usd) },
          { label: '最后上报', value: fmtDateTime(n.last_seen_at) },
        ]}
      />

      <div className="mt-4 bg-white dark:bg-gray-800 shadow-xs rounded-2xl border border-gray-200 dark:border-gray-700/60 p-6">
        <h2 className="text-lg font-bold text-gray-800 dark:text-gray-100 mb-4">Token / 费用趋势</h2>
        {trend.labels.length === 0 ? <EmptyState title="当前范围无数据" /> : <TrendChart labels={trend.labels} values={trend.values} range={range} height={320} formatY={fmtTokensShort} />}
      </div>

      <div className="mt-4 grid grid-cols-1 xl:grid-cols-2 gap-6">
        <div className="bg-white dark:bg-gray-800 shadow-xs rounded-2xl border border-gray-200 dark:border-gray-700/60 p-6">
          <h2 className="text-lg font-bold text-gray-800 dark:text-gray-100 mb-4">节点上的 Agent</h2>
          <SortableList
            items={query.data?.collectors || []}
            options={[
              { key: 'id', label: 'Agent', getValue: (c) => c.id },
              { key: 'version', label: '版本', getValue: (c) => c.agent_version },
              { key: 'status', label: '状态', getValue: (c) => c.status },
            ]}
            empty={<EmptyState title="暂无 Agent" />}
            className="space-y-2"
            renderItem={(c) => (
              <div key={c.id} className="flex items-center justify-between px-3 py-2 rounded-lg bg-gray-50 dark:bg-gray-700/30">
                <div>
                  <div className="text-sm font-medium text-gray-700 dark:text-gray-200">{c.id}</div>
                  <div className="text-xs text-gray-400 dark:text-gray-500">v{c.agent_version} · 协议 {c.protocol_version}</div>
                </div>
                <StatusBadge status={c.status} />
              </div>
            )}
          />
        </div>
        {(query.data?.by_model || []).length > 0 && <div className="bg-white dark:bg-gray-800 shadow-xs rounded-2xl border border-gray-200 dark:border-gray-700/60 p-6">
          <h2 className="text-lg font-bold text-gray-800 dark:text-gray-100 mb-4">使用的模型</h2>
          <RankingList items={(query.data?.by_model || []).map((m) => ({ id: m.model, name: m.model, value: m.calls ?? 0, cost: m.cost_micro_usd }))} valueKey="value" labelKey="name" format={fmtTokensShort} secondaryKey="cost" secondaryFormat={fmtUsd} limit={6} onItemClick={(m) => navigate(`/models/${encodeURIComponent(m.id)}`)} />
        </div>}
      </div>

      {(query.data?.recent_sessions || query.data?.sessions || []).length > 0 && <div className="mt-4 bg-white dark:bg-gray-800 shadow-xs rounded-2xl border border-gray-200 dark:border-gray-700/60 p-6">
        <h2 className="text-lg font-bold text-gray-800 dark:text-gray-100 mb-4">最近会话</h2>
        <SortableList
          items={query.data?.recent_sessions || query.data?.sessions || []}
          limit={8}
          options={[
            { key: 'started_at', label: '时间', getValue: (s) => s.started_at },
            { key: 'title', label: '标题', getValue: (s) => fmtSessionTitle(s.title, s.started_at) || s.source_session_id },
            { key: 'input_tokens', label: 'Token', getValue: (s) => s.input_tokens },
          ]}
          empty={<EmptyState title="暂无会话" />}
          className="space-y-2"
          renderItem={(s) => (
            <button key={s.id} type="button" onClick={() => navigate(`/sessions/${encodeURIComponent(s.id)}`)} className="w-full flex items-center justify-between px-3 py-2 rounded-lg hover:bg-gray-50 dark:hover:bg-gray-700/30 text-left">
                <span className="text-sm text-gray-700 dark:text-gray-200 truncate">{fmtSessionTitle(s.title, s.started_at) || s.source_session_id}</span>
              <span className="text-xs text-gray-400 dark:text-gray-500 tabular-nums">{fmtDateTime(s.started_at)} · {fmtTokensShort(s.input_tokens)} tokens</span>
            </button>
          )}
        />
      </div>}
    </>
  )
}
