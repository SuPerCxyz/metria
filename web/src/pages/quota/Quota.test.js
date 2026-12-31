import '../../../test-support/setup-dom.js'

import assert from 'node:assert/strict'
import test from 'node:test'
import React from 'react'
import { act, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router-dom'

import { clearQueryCache } from '../../hooks/useQuery.js'
import { TimeRangeProvider } from '../../hooks/useTimeRange.jsx'
import Quota, { QuotaPageView, historyBelongsToSelection } from './Quota.jsx'

const SERVER_TIME = '2026-12-31T10:00:00Z'
const NOW_MS = Date.parse(SERVER_TIME)

const ACCOUNT = {
  id: 'abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789',
  client_id: 'codex',
  plan_type: 'plus',
  first_observed_at: '2026-12-31T09:00:00Z',
  last_observed_at: '2026-12-31T10:00:00Z',
  reporting_node_count: 2,
  windows: [
    { limit_id: 'codex', window_minutes: 300, used_percent_bp: 1350, resets_at: '2026-12-31T12:00:00Z', observed_at: '2026-12-31T10:00:00Z', latest_node_id: 'node-a' },
    { limit_id: 'codex', window_minutes: 10080, used_percent_bp: 6900, resets_at: '2027-01-03T00:00:00Z', observed_at: '2026-12-31T10:00:00Z', latest_node_id: 'node-a' },
  ],
}

const OTHER_ACCOUNT = {
  ...ACCOUNT,
  id: 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
  plan_type: 'pro',
  windows: [ACCOUNT.windows[0]],
}

function historyFor(account, nodeName, usedPercentBp) {
  const nodeId = `node-${account.id.slice(0, 1)}`
  return {
    server_time: SERVER_TIME,
    account,
    limit_id: 'codex',
    window_minutes: 300,
    days: 30,
    reporting_nodes: [{ id: nodeId, name: nodeName, last_observed_at: SERVER_TIME }],
    points: [{
      observed_at: SERVER_TIME,
      used_percent_bp: usedPercentBp,
      resets_at: '2026-12-31T12:00:00Z',
      period_id: '2026-12-31T12:00:00Z',
      node_id: nodeId,
    }],
    resets: [],
  }
}

function renderQuota() {
  return render(
    React.createElement(
      MemoryRouter,
      { initialEntries: ['/quota'] },
      React.createElement(TimeRangeProvider, null, React.createElement(Quota)),
    ),
  )
}

function props(overrides = {}) {
  return {
    accounts: [ACCOUNT],
    selectedAccount: ACCOUNT,
    selectedWindow: ACCOUNT.windows[0],
    serverTime: SERVER_TIME,
    timezone: 'UTC',
    nowMs: NOW_MS,
    days: 30,
    ...overrides,
  }
}

function stubCanvas(t) {
  const original = window.HTMLCanvasElement.prototype.getContext
  window.HTMLCanvasElement.prototype.getContext = () => null
  t.after(() => { window.HTMLCanvasElement.prototype.getContext = original })
}

test('quota page shows a loading state and retryable account error', () => {
  const loading = render(React.createElement(QuotaPageView, { accounts: [], accountLoading: true }))
  assert.ok(loading.getByRole('status'))
  loading.unmount()

  let retried = false
  const failed = render(React.createElement(QuotaPageView, {
    accounts: [],
    accountError: new Error('账号查询失败'),
    onRetryAccounts: () => { retried = true },
  }))
  assert.ok(failed.getByRole('alert').textContent.includes('账号查询失败'))
  fireEvent.click(failed.getByRole('button', { name: '重试' }))
  assert.equal(retried, true)
  failed.unmount()
})

test('quota page explains the empty state instead of creating placeholder accounts', () => {
  const view = render(React.createElement(QuotaPageView, { accounts: [] }))
  assert.ok(view.getByText('未识别到 GPT 订阅额度'))
  assert.ok(view.getByText(/第三方模型或无法识别账号的记录不会显示/))
  view.unmount()
})

test('quota detail shows current value, reset time, short history and early reset', (t) => {
  stubCanvas(t)
  const history = {
    server_time: SERVER_TIME,
    reporting_nodes: [
      { id: 'node-a', name: '办公电脑', last_observed_at: '2026-12-31T10:00:00Z' },
      { id: 'node-b', name: '家里电脑', last_observed_at: '2026-12-31T09:30:00Z' },
    ],
    points: [
      { observed_at: '2026-12-31T09:30:00Z', used_percent_bp: 250, resets_at: '2026-12-31T13:00:00Z', period_id: '2026-12-31T13:00:00Z', node_id: 'node-b' },
    ],
    resets: [
      { at: '2026-12-31T09:30:00Z', kind: 'early', from_resets_at: '2026-12-31T08:00:00Z', to_resets_at: '2026-12-31T13:00:00Z' },
    ],
  }
  const view = render(React.createElement(QuotaPageView, props({ historyData: history })))

  assert.ok(view.getByText('当前额度'))
  assert.ok(view.getByText('13.5%'))
  assert.ok(view.getByText(/下次重置 2026-12-31 12:00/))
  assert.ok(view.getByText(/历史数据不足，仅显示一个观测点/))
  assert.ok(view.getByText('提前重置（原因未提供）'))
  assert.ok(view.getByText('办公电脑'))
  assert.ok(view.getByText('家里电脑'))
  assert.match(view.getByRole('img').getAttribute('aria-label'), /共 1 个额度状态点/)
  view.unmount()
})

test('quota detail handles missing plan, missing reset time and empty history', () => {
  const partial = {
    ...ACCOUNT,
    plan_type: null,
    windows: [{ ...ACCOUNT.windows[0], resets_at: null }],
  }
  const view = render(React.createElement(QuotaPageView, props({
    accounts: [partial],
    selectedAccount: partial,
    selectedWindow: partial.windows[0],
  })))
  assert.ok(view.getAllByText('计划未知').length > 0)
  assert.ok(view.getByText('重置时间未知'))
  assert.ok(view.getByText('所选范围暂无历史额度'))
  view.unmount()
})

test('quota detail keeps history errors recoverable', (t) => {
  stubCanvas(t)
  let retried = false
  const view = render(React.createElement(QuotaPageView, props({
    historyData: null,
    historyError: new Error('历史查询失败'),
    onRetryHistory: () => { retried = true },
  })))
  assert.ok(view.getByText('历史查询失败'))
  const retryButtons = view.getAllByRole('button', { name: '重试' })
  fireEvent.click(retryButtons[0])
  assert.equal(retried, true)
  view.unmount()
})

test('history responses are accepted only for the selected account, bucket, window and range', () => {
  const history = historyFor(ACCOUNT, '账号 A 节点', 1250)
  assert.equal(historyBelongsToSelection(history, ACCOUNT, ACCOUNT.windows[0], 30), true)
  assert.equal(historyBelongsToSelection(history, OTHER_ACCOUNT, OTHER_ACCOUNT.windows[0], 30), false)
  assert.equal(historyBelongsToSelection(history, ACCOUNT, ACCOUNT.windows[1], 30), false)
  assert.equal(historyBelongsToSelection({ ...history, limit_id: 'premium' }, ACCOUNT, ACCOUNT.windows[0], 30), false)
  assert.equal(historyBelongsToSelection(history, ACCOUNT, ACCOUNT.windows[0], 90), false)
})

test('switching accounts clears previous history and nodes while next history loads', async (t) => {
  stubCanvas(t)
  clearQueryCache()
  let finishNext
  t.mock.method(globalThis, 'fetch', (input, options) => {
    const url = String(input)
    if (url === '/api/v1/quota/accounts') {
      return Promise.resolve(Response.json({ server_time: SERVER_TIME, accounts: [ACCOUNT, OTHER_ACCOUNT] }))
    }
    if (url.includes(`/quota/accounts/${ACCOUNT.id}/history`)) {
      return Promise.resolve(Response.json(historyFor(ACCOUNT, '账号 A 节点', 1250)))
    }
    if (url.includes(`/quota/accounts/${OTHER_ACCOUNT.id}/history`)) {
      return new Promise((resolve, reject) => {
        const abort = () => reject(new DOMException('Aborted', 'AbortError'))
        if (options?.signal?.aborted) return abort()
        options?.signal?.addEventListener('abort', abort, { once: true })
        finishNext = () => {
          options?.signal?.removeEventListener('abort', abort)
          resolve(Response.json(historyFor(OTHER_ACCOUNT, '账号 B 节点', 2500)))
        }
      })
    }
    return Promise.reject(new Error(`unexpected fetch ${url}`))
  })
  const view = renderQuota()
  t.after(() => {
    view.unmount()
    clearQueryCache()
  })

  await waitFor(() => assert.ok(view.getByText('账号 A 节点')))
  fireEvent.click(view.getAllByText(/账号 bbbbbbbb/).find((el) => el.closest('button')).closest('button'))

  await waitFor(() => assert.equal(typeof finishNext, 'function'))
  assert.equal(view.queryByText('账号 A 节点'), null)
  assert.equal(view.queryByText(/历史数据不足/), null)
  assert.ok(view.getAllByRole('status').length > 0)

  await act(async () => { finishNext() })
  await waitFor(() => assert.ok(view.getByText('账号 B 节点')))
  assert.equal(view.queryByText('账号 A 节点'), null)
})

test('switching accounts clears a previous history error before the next request resolves', async (t) => {
  stubCanvas(t)
  clearQueryCache()
  let finishNext
  t.mock.method(globalThis, 'fetch', (input, options) => {
    const url = String(input)
    if (url === '/api/v1/quota/accounts') {
      return Promise.resolve(Response.json({ server_time: SERVER_TIME, accounts: [ACCOUNT, OTHER_ACCOUNT] }))
    }
    if (url.includes(`/quota/accounts/${ACCOUNT.id}/history`)) {
      return Promise.resolve(Response.json(
        { error: 'server_error', message: '账号 A 历史失败' },
        { status: 500 },
      ))
    }
    if (url.includes(`/quota/accounts/${OTHER_ACCOUNT.id}/history`)) {
      return new Promise((resolve, reject) => {
        const abort = () => reject(new DOMException('Aborted', 'AbortError'))
        if (options?.signal?.aborted) return abort()
        options?.signal?.addEventListener('abort', abort, { once: true })
        finishNext = () => {
          options?.signal?.removeEventListener('abort', abort)
          resolve(Response.json(historyFor(OTHER_ACCOUNT, '账号 B 节点', 2500)))
        }
      })
    }
    return Promise.reject(new Error(`unexpected fetch ${url}`))
  })
  const view = renderQuota()
  t.after(() => {
    view.unmount()
    clearQueryCache()
  })

  await waitFor(() => assert.ok(view.getAllByText('账号 A 历史失败').length > 0))
  fireEvent.click(view.getAllByText(/账号 bbbbbbbb/).find((el) => el.closest('button')).closest('button'))

  await waitFor(() => assert.equal(typeof finishNext, 'function'))
  assert.equal(view.queryAllByText('账号 A 历史失败').length, 0)
  assert.ok(view.getAllByRole('status').length > 0)

  await act(async () => { finishNext() })
  await waitFor(() => assert.ok(view.getByText('账号 B 节点')))
  assert.equal(view.queryAllByText('账号 A 历史失败').length, 0)
})
