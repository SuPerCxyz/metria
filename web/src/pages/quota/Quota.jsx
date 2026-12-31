// 订阅额度详情页：账号、窗口、当前值、重置时间、历史图与上报节点。

import React, { useState } from 'react'
import { useSearchParams } from 'react-router-dom'
import PageHeader from '../../components/common/PageHeader'
import Segmented from '../../components/ui/Segmented'
import QuotaChart from '../../components/quota/QuotaChart'
import { EmptyState, ErrorState, LoadingSkeleton } from '../../components/feedback/Feedback'
import { quotaAccounts, quotaHistory, quotaHistoryKey, QUOTA_ACCOUNTS_QUERY_KEY } from '../../services/api'
import { useQuery } from '../../hooks/useQuery'
import { useTimeRange } from '../../hooks/useTimeRange'
import {
  clampQuotaPercent,
  formatQuotaPercent,
  formatQuotaTime,
  formatResetRemaining,
  isStaleObservation,
  normalizeQuotaError,
  planLabel,
  quotaWindowKey,
  resetKindLabel,
  resetState,
  shortAccountId,
  sortQuotaWindows,
  windowOptionLabel,
} from '../../services/quotaFormat'

const DAY_OPTIONS = [
  { key: 7, label: '7 天' },
  { key: 30, label: '30 天' },
  { key: 90, label: '90 天' },
]

const EMPTY_ARRAY = []
const STALE_THRESHOLD_MS = 24 * 60 * 60 * 1000

function resetSummary(window, serverTime, timezone, nowMs) {
  const state = resetState(window?.resets_at, serverTime, nowMs)
  if (state.status === 'upcoming') {
    return `下次重置 ${formatQuotaTime(state.at, timezone)}（${formatResetRemaining(state.remainingMs)}）`
  }
  if (state.status === 'past') return '已到重置时间，等待新快照'
  return '重置时间未知'
}

export function QuotaAccountsPanel({ accounts = EMPTY_ARRAY, selectedId, onSelect, serverTime, timezone, nowMs = Date.now() }) {
  if (!Array.isArray(accounts) || accounts.length === 0) return null
  return (
    <section className="min-w-0 rounded-2xl border border-gray-200 bg-white p-4 shadow-xs dark:border-gray-700/60 dark:bg-gray-800" aria-labelledby="quota-accounts-title">
      <div className="mb-3 flex items-center justify-between gap-2">
        <h2 id="quota-accounts-title" className="text-sm font-semibold text-gray-800 dark:text-gray-100">账号</h2>
        <span className="text-xs text-gray-400 dark:text-gray-500">{accounts.length} 个</span>
      </div>
      <div className="space-y-2">
        {accounts.map((account) => {
          const selected = account?.id === selectedId
          const stale = isStaleObservation(account?.last_observed_at, serverTime, STALE_THRESHOLD_MS)
          const nodeCount = Number(account?.reporting_node_count) || 0
          return (
            <button
              key={account?.id}
              type="button"
              aria-pressed={selected}
              onClick={() => onSelect?.(account?.id)}
              className={`w-full min-w-0 rounded-xl border px-3 py-2.5 text-left transition-colors ${selected
                ? 'border-indigo-300 bg-indigo-50 dark:border-indigo-500/70 dark:bg-indigo-500/10'
                : 'border-gray-200 bg-white hover:bg-gray-50 dark:border-gray-700/60 dark:bg-gray-800 dark:hover:bg-gray-700/30'}`}
            >
              <div className="flex items-center justify-between gap-2">
                <span className="min-w-0 truncate text-sm font-semibold text-gray-800 dark:text-gray-100">{planLabel(account?.plan_type)}</span>
                {stale && <span className="shrink-0 text-xs text-amber-600 dark:text-amber-400">可能过期</span>}
              </div>
              <div className="mt-1 text-xs text-gray-500 dark:text-gray-400">账号 {shortAccountId(account?.id)} · {nodeCount} 个节点</div>
              <div className="mt-1 text-xs text-gray-400 dark:text-gray-500">上次观测 {formatQuotaTime(account?.last_observed_at, timezone)}</div>
            </button>
          )
        })}
      </div>
    </section>
  )
}

export function QuotaCurrentCard({ account, windows = EMPTY_ARRAY, selectedWindow, onSelectWindow, serverTime, timezone, nowMs = Date.now() }) {
  const sortedWindows = sortQuotaWindows(windows)
  const windowItems = sortedWindows.map((window) => ({
    key: quotaWindowKey(window),
    label: windowOptionLabel(window, sortedWindows),
  }))
  const activeWindow = selectedWindow || sortedWindows[0] || null
  const label = activeWindow ? windowOptionLabel(activeWindow, sortedWindows) : ''
  const stale = activeWindow && isStaleObservation(activeWindow.observed_at, serverTime, STALE_THRESHOLD_MS)
  const percent = clampQuotaPercent(activeWindow?.used_percent_bp)

  return (
    <section className="min-w-0 rounded-2xl border border-gray-200 bg-white p-4 shadow-xs dark:border-gray-700/60 dark:bg-gray-800" aria-labelledby="quota-current-title">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="min-w-0">
          <h2 id="quota-current-title" className="text-sm font-semibold text-gray-800 dark:text-gray-100">当前额度</h2>
          <p className="mt-1 text-xs text-gray-400 dark:text-gray-500">账号 {shortAccountId(account?.id)} · {planLabel(account?.plan_type)} · {Number(account?.reporting_node_count) || 0} 个节点上报</p>
        </div>
        {stale && <span className="rounded-md border border-amber-200 bg-amber-50 px-2 py-0.5 text-xs text-amber-700 dark:border-amber-800 dark:bg-amber-400/10 dark:text-amber-300">数据可能过期</span>}
      </div>

      {sortedWindows.length === 0 || !activeWindow ? (
        <EmptyState title="未识别到额度窗口" desc="该账号没有有效的时间窗口，当前值保持不可用。" />
      ) : (
        <>
          <div className="mt-4 max-w-full overflow-x-auto">
            <Segmented items={windowItems} value={quotaWindowKey(activeWindow)} onChange={(key) => {
              const next = sortedWindows.find((window) => quotaWindowKey(window) === key)
              if (next) onSelectWindow?.(next)
            }} />
          </div>

          <div className="mt-4 grid grid-cols-1 gap-3 sm:grid-cols-2">
            <div className="min-w-0 rounded-xl border border-gray-200 bg-gray-50/60 p-4 dark:border-gray-700/60 dark:bg-gray-700/20">
              <div className="text-xs text-gray-500 dark:text-gray-400">{label} · 已用</div>
              <div className="mt-1 text-3xl font-bold tabular-nums tracking-tight text-gray-800 dark:text-gray-100">{formatQuotaPercent(activeWindow.used_percent_bp)}</div>
              <div
                role="progressbar"
                aria-label={`${label} 已用比例`}
                aria-valuemin="0"
                aria-valuemax="100"
                aria-valuenow={Math.round(percent)}
                className="mt-3 h-2 overflow-hidden rounded-full bg-gray-200 dark:bg-gray-700/60"
              >
                <div className="h-full rounded-full bg-indigo-600 dark:bg-indigo-500" style={{ width: `${percent}%` }} />
              </div>
            </div>
            <div className="min-w-0 rounded-xl border border-gray-200 bg-gray-50/60 p-4 dark:border-gray-700/60 dark:bg-gray-700/20">
              <div className="text-xs text-gray-500 dark:text-gray-400">重置时间</div>
              <div className="mt-1 text-base font-semibold text-gray-800 dark:text-gray-100">{resetSummary(activeWindow, serverTime, timezone, nowMs)}</div>
              <div className="mt-2 text-xs text-gray-400 dark:text-gray-500">上次观测 {formatQuotaTime(activeWindow.observed_at, timezone)}</div>
              {stale && <div className="mt-1 text-xs text-amber-600 dark:text-amber-400">超过 24 小时没有新的额度快照</div>}
            </div>
          </div>
          <p className="mt-3 text-xs text-gray-400 dark:text-gray-500">额度为 Codex 服务端报告的已用比例；收到新的额度快照后更新当前值与历史。</p>
        </>
      )}
    </section>
  )
}

export function QuotaHistoryCard({ historyData, historyLoading, historyError, onRetryHistory, days, onDaysChange, timezone }) {
  const points = Array.isArray(historyData?.points) ? historyData.points : EMPTY_ARRAY
  const resets = Array.isArray(historyData?.resets) ? historyData.resets : EMPTY_ARRAY

  return (
    <section className="min-w-0 rounded-2xl border border-gray-200 bg-white p-4 shadow-xs dark:border-gray-700/60 dark:bg-gray-800" aria-labelledby="quota-history-title">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <h2 id="quota-history-title" className="text-sm font-semibold text-gray-800 dark:text-gray-100">额度历史</h2>
        <Segmented items={DAY_OPTIONS} value={days} onChange={(value) => onDaysChange?.(Number(value))} />
      </div>

      {historyError && points.length === 0 ? (
        <ErrorState error={historyError} onRetry={onRetryHistory} />
      ) : historyLoading && points.length === 0 ? (
        <div className="mt-3"><LoadingSkeleton rows={4} /></div>
      ) : points.length === 0 ? (
        <EmptyState title="所选范围暂无历史额度" desc="等待 Codex 产生新的额度快照后再查看变化。" />
      ) : (
        <>
          {historyError && (
            <p className="mt-3 text-xs text-amber-600 dark:text-amber-400" role="alert">
              历史刷新失败：{historyError.message || '请稍后重试'}{' '}
              <button type="button" className="underline" onClick={onRetryHistory}>重试</button>
            </p>
          )}
          <div className="mt-3">
            <QuotaChart points={points} resets={resets} timezone={timezone} ariaLabel="订阅额度历史" />
          </div>
          {points.length === 1 && <p className="mt-2 text-xs text-gray-400 dark:text-gray-500">历史数据不足，仅显示一个观测点；继续使用 Codex 后再查看变化曲线。</p>}
          {resets.length > 0 ? (
            <div className="mt-4">
              <h3 className="text-xs font-semibold text-gray-500 dark:text-gray-400">重置记录</h3>
              <ul className="mt-2 space-y-2">
                {resets.map((reset, index) => {
                  const tone = reset.kind === 'scheduled'
                    ? 'border-emerald-200 bg-emerald-50 text-emerald-700 dark:border-emerald-800 dark:bg-emerald-400/10 dark:text-emerald-300'
                    : reset.kind === 'early'
                      ? 'border-amber-200 bg-amber-50 text-amber-700 dark:border-amber-800 dark:bg-amber-400/10 dark:text-amber-300'
                      : 'border-gray-200 bg-gray-50 text-gray-600 dark:border-gray-700 dark:bg-gray-700/30 dark:text-gray-300'
                  return (
                    <li key={`${reset.at || 'reset'}-${index}`} className="flex flex-wrap items-center gap-2 text-xs text-gray-500 dark:text-gray-400">
                      <span className={`rounded-md border px-1.5 py-0.5 ${tone}`}>{resetKindLabel(reset.kind)}</span>
                      <span>{formatQuotaTime(reset.at, timezone)}</span>
                      {reset.to_resets_at && <span className="text-gray-400 dark:text-gray-500">新重置时间 {formatQuotaTime(reset.to_resets_at, timezone)}</span>}
                    </li>
                  )
                })}
              </ul>
            </div>
          ) : (
            <p className="mt-3 text-xs text-gray-400 dark:text-gray-500">所选范围内暂无重置记录。</p>
          )}
        </>
      )}
    </section>
  )
}

export function QuotaNodesCard({ reportingNodes = EMPTY_ARRAY, historyLoading, historyError, onRetryHistory, timezone }) {
  const nodes = Array.isArray(reportingNodes) ? reportingNodes : EMPTY_ARRAY
  return (
    <section className="min-w-0 rounded-2xl border border-gray-200 bg-white p-4 shadow-xs dark:border-gray-700/60 dark:bg-gray-800" aria-labelledby="quota-nodes-title">
      <h2 id="quota-nodes-title" className="text-sm font-semibold text-gray-800 dark:text-gray-100">上报节点</h2>
      {historyLoading && nodes.length === 0 ? (
        <div className="mt-3"><LoadingSkeleton rows={2} /></div>
      ) : historyError && nodes.length === 0 ? (
        <p className="mt-3 text-xs text-amber-600 dark:text-amber-400" role="alert">
          上报节点加载失败：{historyError.message || '请稍后重试'}{' '}
          <button type="button" className="underline" onClick={onRetryHistory}>重试</button>
        </p>
      ) : nodes.length === 0 ? (
        <p className="mt-3 text-xs text-gray-400 dark:text-gray-500">暂无上报节点信息。</p>
      ) : (
        <ul className="mt-3 divide-y divide-gray-100 dark:divide-gray-700/50">
          {nodes.map((node) => (
            <li key={node.id || node.name} className="flex flex-wrap items-center justify-between gap-2 py-2 text-sm text-gray-700 dark:text-gray-200">
              <span className="min-w-0 break-words">{node.name || node.id || '未知节点'}</span>
              <span className="text-xs text-gray-400 dark:text-gray-500">最近观测 {formatQuotaTime(node.last_observed_at, timezone)}</span>
            </li>
          ))}
        </ul>
      )}
    </section>
  )
}

export function historyBelongsToSelection(data, account, window, days) {
  if (!data || !account || !window) return false
  return data.account?.id === account.id
    && data.limit_id === window.limit_id
    && Number(data.window_minutes) === Number(window.window_minutes)
    && Number(data.days) === Number(days)
}

function QuotaDetailSections({
  account,
  windows,
  selectedWindow,
  onSelectWindow,
  timezone,
  nowMs,
  serverTime,
  historyData = null,
  historyLoading = false,
  historyError = null,
  onRetryHistory,
  days = 30,
  onDaysChange,
}) {
  const safeHistoryError = normalizeQuotaError(historyError, '额度历史加载失败，请检查网络后重试')
  return (
    <>
      <QuotaCurrentCard
        account={account}
        windows={windows}
        selectedWindow={selectedWindow}
        onSelectWindow={onSelectWindow}
        serverTime={serverTime}
        timezone={timezone}
        nowMs={nowMs}
      />
      <QuotaHistoryCard
        historyData={historyData}
        historyLoading={historyLoading}
        historyError={safeHistoryError}
        onRetryHistory={onRetryHistory}
        days={days}
        onDaysChange={onDaysChange}
        timezone={timezone}
      />
      <QuotaNodesCard
        reportingNodes={historyData?.reporting_nodes || EMPTY_ARRAY}
        historyLoading={historyLoading}
        historyError={safeHistoryError}
        onRetryHistory={onRetryHistory}
        timezone={timezone}
      />
    </>
  )
}

/** 历史查询随选择 key 重新挂载，阻止上一账号的数据、节点或错误跨选择存在。 */
function QuotaHistoryLoader({
  account,
  windows,
  selectedWindow,
  onSelectWindow,
  days,
  onDaysChange,
  timezone,
  accountServerTime,
  nowMs = Date.now(),
}) {
  const historyKey = quotaHistoryKey(account.id, selectedWindow, days)
  const historyQuery = useQuery(
    historyKey,
    () => quotaHistory(account.id, selectedWindow, days),
    { enabled: Boolean(account && selectedWindow) },
  )
  const historyData = historyBelongsToSelection(historyQuery.data, account, selectedWindow, days)
    ? historyQuery.data
    : null

  return (
    <QuotaDetailSections
      account={account}
      windows={windows}
      selectedWindow={selectedWindow}
      onSelectWindow={onSelectWindow}
      timezone={timezone}
      nowMs={nowMs}
      serverTime={historyData?.server_time || accountServerTime}
      historyData={historyData}
      historyLoading={historyQuery.loading}
      historyError={historyQuery.error}
      onRetryHistory={historyQuery.refresh}
      days={days}
      onDaysChange={onDaysChange}
    />
  )
}

function QuotaLayout({
  accounts = EMPTY_ARRAY,
  selectedAccount,
  onSelectAccount,
  accountLoading = false,
  accountError = null,
  onRetryAccounts,
  timezone,
  serverTime,
  nowMs = Date.now(),
  children,
}) {
  const hasAccounts = Array.isArray(accounts) && accounts.length > 0
  const safeAccountError = normalizeQuotaError(accountError, '额度账号加载失败，请检查网络后重试')
  const header = <PageHeader title="订阅额度" subtitle="GPT 订阅额度、重置周期与上报节点" />
  const pageTitle = (
    <div className="mb-4">
      <h1 className="text-lg font-bold text-gray-800 dark:text-gray-100">订阅额度</h1>
      <p className="mt-1 text-sm text-gray-400 dark:text-gray-500">GPT 订阅额度、重置周期与上报节点</p>
    </div>
  )

  if (accountLoading && !hasAccounts) {
    return <>{header}{pageTitle}<div className="rounded-2xl border border-gray-200 bg-white p-4 dark:border-gray-700/60 dark:bg-gray-800"><LoadingSkeleton rows={6} /></div></>
  }
  if (safeAccountError && !hasAccounts) {
    return <>{header}{pageTitle}<div className="rounded-2xl border border-gray-200 bg-white p-4 dark:border-gray-700/60 dark:bg-gray-800"><ErrorState error={safeAccountError} onRetry={onRetryAccounts} /></div></>
  }
  if (!hasAccounts) {
    return (
      <>
        {header}{pageTitle}
        <div className="rounded-2xl border border-gray-200 bg-white p-4 dark:border-gray-700/60 dark:bg-gray-800">
          <EmptyState
            title="未识别到 GPT 订阅额度"
            desc="请确认节点已挂载 Codex 数据目录、登录的是 ChatGPT 订阅账号，并在使用 Codex 后刷新；第三方模型或无法识别账号的记录不会显示。"
          />
        </div>
      </>
    )
  }

  const activeAccount = selectedAccount || accounts[0]

  return (
    <>
      {header}{pageTitle}
      {safeAccountError && (
        <p className="mb-3 text-xs text-amber-600 dark:text-amber-400" role="alert">
          账号刷新失败：{safeAccountError.message || '请稍后重试'}{' '}
          <button type="button" className="underline" onClick={onRetryAccounts}>重试</button>
        </p>
      )}
      <div className="grid grid-cols-1 gap-4 xl:grid-cols-4">
        <div className="min-w-0 xl:col-span-1">
          <QuotaAccountsPanel
            accounts={accounts}
            selectedId={activeAccount?.id}
            onSelect={onSelectAccount}
            serverTime={serverTime}
            timezone={timezone}
            nowMs={nowMs}
          />
        </div>
        <div className="min-w-0 space-y-4 xl:col-span-3">
          {children}
        </div>
      </div>
    </>
  )
}

export function QuotaPageView({
  accounts = EMPTY_ARRAY,
  selectedAccount,
  selectedWindow,
  onSelectAccount,
  onSelectWindow,
  accountLoading = false,
  accountError = null,
  onRetryAccounts,
  historyData = null,
  historyLoading = false,
  historyError = null,
  onRetryHistory,
  days = 30,
  onDaysChange,
  timezone,
  serverTime,
  nowMs = Date.now(),
}) {
  const activeAccount = selectedAccount || accounts[0]
  const windows = sortQuotaWindows(activeAccount?.windows)
  const activeWindow = selectedWindow || windows[0] || null
  return (
    <QuotaLayout
      accounts={accounts}
      selectedAccount={activeAccount}
      onSelectAccount={onSelectAccount}
      accountLoading={accountLoading}
      accountError={accountError}
      onRetryAccounts={onRetryAccounts}
      timezone={timezone}
      serverTime={serverTime}
      nowMs={nowMs}
    >
      <QuotaDetailSections
        account={activeAccount}
        windows={windows}
        selectedWindow={activeWindow}
        onSelectWindow={onSelectWindow}
        timezone={timezone}
        nowMs={nowMs}
        serverTime={serverTime}
        historyData={historyData}
        historyLoading={historyLoading}
        historyError={historyError}
        onRetryHistory={onRetryHistory}
        days={days}
        onDaysChange={onDaysChange}
      />
    </QuotaLayout>
  )
}

export default function Quota() {
  const [searchParams, setSearchParams] = useSearchParams()
  const { range } = useTimeRange()
  const accountsQuery = useQuery(QUOTA_ACCOUNTS_QUERY_KEY, quotaAccounts)
  const [days, setDays] = useState(30)
  const [selectedWindowKey, setSelectedWindowKey] = useState('')

  const accounts = Array.isArray(accountsQuery.data?.accounts) ? accountsQuery.data.accounts : EMPTY_ARRAY
  const requestedId = searchParams.get('account')
  const selectedAccount = accounts.find((account) => account?.id === requestedId) || accounts[0] || null
  const windows = sortQuotaWindows(selectedAccount?.windows)
  const selectedWindow = windows.find((window) => quotaWindowKey(window) === selectedWindowKey) || windows[0] || null
  const historyEnabled = Boolean(selectedAccount && selectedWindow)
  const historyKey = historyEnabled
    ? quotaHistoryKey(selectedAccount.id, selectedWindow, days)
    : 'quota-history-unavailable'

  const handleSelectAccount = (accountId) => {
    setSelectedWindowKey('')
    setSearchParams({ account: accountId }, { replace: true })
  }
  const handleSelectWindow = (window) => {
    if (window) setSelectedWindowKey(quotaWindowKey(window))
  }

  return (
    <QuotaLayout
      accounts={accounts}
      selectedAccount={selectedAccount}
      onSelectAccount={handleSelectAccount}
      accountLoading={accountsQuery.loading && !accountsQuery.data}
      accountError={accountsQuery.error}
      onRetryAccounts={accountsQuery.refresh}
      timezone={range?.timezone}
      serverTime={accountsQuery.data?.server_time}
    >
      {historyEnabled ? (
        <QuotaHistoryLoader
          key={historyKey}
          account={selectedAccount}
          windows={windows}
          selectedWindow={selectedWindow}
          onSelectWindow={handleSelectWindow}
          days={days}
          onDaysChange={setDays}
          timezone={range?.timezone}
          accountServerTime={accountsQuery.data?.server_time}
        />
      ) : null}
    </QuotaLayout>
  )
}
