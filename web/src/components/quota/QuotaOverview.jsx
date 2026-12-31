// 总览的账号级订阅额度区块：只展示识别成功且有有效窗口的账号。

import React from 'react'
import { Link } from 'react-router-dom'
import { quotaAccounts, QUOTA_ACCOUNTS_QUERY_KEY } from '../../services/api'
import { useQuery } from '../../hooks/useQuery'
import { useTimeRange } from '../../hooks/useTimeRange'
import {
  clampQuotaPercent,
  formatQuotaPercent,
  formatQuotaTime,
  formatResetRemaining,
  isStaleObservation,
  nextResetInfo,
  planLabel,
  quotaWindowKey,
  shortAccountId,
  sortQuotaWindows,
  windowOptionLabel,
} from '../../services/quotaFormat'

export function QuotaOverviewView({ accounts = [], serverTime, timezone, nowMs = Date.now() }) {
  const visible = (Array.isArray(accounts) ? accounts : [])
    .map((account) => ({ account, windows: sortQuotaWindows(account?.windows) }))
    .filter(({ windows }) => windows.length > 0)
  if (visible.length === 0) return null

  return (
    <section className="mt-3" aria-labelledby="quota-overview-title">
      <div className="mb-2 flex items-center justify-between gap-3">
        <h2 id="quota-overview-title" className="text-sm font-semibold text-gray-400 dark:text-gray-500 uppercase tracking-wide">订阅额度</h2>
        <span className="text-xs text-gray-400 dark:text-gray-500">账号级最新观测，不随上方筛选变化</span>
      </div>
      <div className="grid grid-cols-1 md:grid-cols-2 xl:grid-cols-3 gap-4">
        {visible.map(({ account, windows }) => {
          const next = nextResetInfo(windows, serverTime, nowMs)
          const stale = isStaleObservation(account.last_observed_at, serverTime, 24 * 60 * 60 * 1000)
            || windows.some((window) => isStaleObservation(window.observed_at, serverTime, 24 * 60 * 60 * 1000))
          const lastObserved = account.last_observed_at
            || windows.map((window) => window.observed_at).filter(Boolean).sort().slice(-1)[0]
            || null
          const resetText = next.status === 'upcoming'
            ? `下次重置 ${formatQuotaTime(next.at, timezone)} · ${formatResetRemaining(next.remainingMs)}`
            : next.status === 'past'
              ? '已到重置时间，等待新快照'
              : '下次重置时间未知'
          const nodeCount = Number(account.reporting_node_count) || 0

          return (
            <article key={account?.id || `${planLabel(account?.plan_type)}-${lastObserved}`} className="min-w-0 bg-white dark:bg-gray-800 shadow-xs rounded-2xl border border-gray-200 dark:border-gray-700/60 p-4">
              <div className="flex items-start justify-between gap-2">
                <div className="min-w-0">
                  <div className="truncate text-sm font-semibold text-gray-800 dark:text-gray-100">{planLabel(account?.plan_type)}</div>
                  <div className="mt-1 text-xs text-gray-400 dark:text-gray-500">账号 {shortAccountId(account?.id)} · {nodeCount} 个节点上报</div>
                </div>
                {stale && (
                  <span className="shrink-0 rounded-md border border-amber-200 bg-amber-50 px-1.5 py-0.5 text-[11px] text-amber-700 dark:border-amber-800 dark:bg-amber-400/10 dark:text-amber-300">
                    数据可能过期
                  </span>
                )}
              </div>

              <div className="mt-3 space-y-3">
                {windows.map((window) => {
                  const label = windowOptionLabel(window, windows)
                  const percent = clampQuotaPercent(window.used_percent_bp)
                  return (
                    <div key={quotaWindowKey(window)}>
                      <div className="flex items-center justify-between gap-2 text-xs text-gray-600 dark:text-gray-300">
                        <span className="min-w-0 truncate">{label}</span>
                        <span className="shrink-0 font-semibold tabular-nums text-gray-800 dark:text-gray-100">{formatQuotaPercent(window.used_percent_bp)}</span>
                      </div>
                      <div
                        role="progressbar"
                        aria-label={`${label} 已用比例`}
                        aria-valuemin="0"
                        aria-valuemax="100"
                        aria-valuenow={Math.round(percent)}
                        className="mt-1 h-2 overflow-hidden rounded-full bg-gray-100 dark:bg-gray-700/50"
                      >
                        <div className="h-full rounded-full bg-indigo-600 dark:bg-indigo-500" style={{ width: `${percent}%` }} />
                      </div>
                    </div>
                  )
                })}
              </div>

              <div className="mt-3 text-xs text-gray-500 dark:text-gray-400">{resetText}</div>
              <div className="mt-2 flex flex-wrap items-center justify-between gap-2 text-xs text-gray-400 dark:text-gray-500">
                <span>上次观测 {formatQuotaTime(lastObserved, timezone)}</span>
                <Link
                  to={`/quota?account=${encodeURIComponent(account?.id || '')}`}
                  className="font-medium text-indigo-600 hover:underline dark:text-indigo-400"
                >
                  查看额度详情
                </Link>
              </div>
            </article>
          )
        })}
      </div>
    </section>
  )
}

export default function QuotaOverview() {
  const { range } = useTimeRange()
  const query = useQuery(QUOTA_ACCOUNTS_QUERY_KEY, quotaAccounts)
  const accounts = query.data?.accounts
  if (!Array.isArray(accounts) || accounts.length === 0) return null
  return (
    <QuotaOverviewView
      accounts={accounts}
      serverTime={query.data?.server_time}
      timezone={range?.timezone}
    />
  )
}
