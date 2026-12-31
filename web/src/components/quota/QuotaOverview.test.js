import '../../../test-support/setup-dom.js'

import assert from 'node:assert/strict'
import test from 'node:test'
import React from 'react'
import { render } from '@testing-library/react'
import { MemoryRouter } from 'react-router-dom'

import { QuotaOverviewView } from './QuotaOverview.jsx'

const SERVER_TIME = '2026-12-31T10:00:00Z'
const NOW_MS = Date.parse(SERVER_TIME)

function renderOverview(accounts) {
  return render(
    React.createElement(
      MemoryRouter,
      null,
      React.createElement(QuotaOverviewView, { accounts, serverTime: SERVER_TIME, timezone: 'UTC', nowMs: NOW_MS }),
    ),
  )
}

function account(overrides = {}) {
  return {
    id: 'abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789',
    client_id: 'codex',
    plan_type: 'plus',
    first_observed_at: '2026-12-31T09:00:00Z',
    last_observed_at: '2026-12-31T10:00:00Z',
    reporting_node_count: 1,
    windows: [
      {
        limit_id: 'codex',
        window_minutes: 300,
        used_percent_bp: 1350,
        resets_at: '2026-12-31T12:00:00Z',
        observed_at: '2026-12-31T10:00:00Z',
        latest_node_id: 'node-a',
      },
    ],
    ...overrides,
  }
}

test('overview quota section is completely omitted without recognized accounts', () => {
  const view = renderOverview([])
  assert.equal(view.container.textContent, '')
  view.unmount()
})

test('overview shows multiple accounts with their current windows and next reset', () => {
  const shared = account({
    reporting_node_count: 2,
    windows: [
      account().windows[0],
      { limit_id: 'codex', window_minutes: 10080, used_percent_bp: 6900, resets_at: '2027-01-03T00:00:00Z', observed_at: '2026-12-31T10:00:00Z', latest_node_id: 'node-a' },
    ],
  })
  const other = account({
    id: 'ffff000122223333444455556666777788889999aaaabbbbccccddddeeeeffff',
    plan_type: 'pro',
    reporting_node_count: 1,
    windows: [
      { limit_id: 'codex', window_minutes: 10080, used_percent_bp: 4000, resets_at: '2027-01-02T00:00:00Z', observed_at: '2026-12-31T10:00:00Z', latest_node_id: 'node-b' },
    ],
  })
  const view = renderOverview([shared, other])

  assert.ok(view.getByText('Plus'))
  assert.ok(view.getByText('Pro'))
  assert.ok(view.getByText(/账号 abcdef01 · 2 个节点上报/))
  assert.ok(view.getByText(/账号 ffff0001 · 1 个节点上报/))
  assert.equal(view.getAllByText('5 小时额度').length, 1)
  assert.equal(view.getAllByText('每周额度').length, 2)
  assert.ok(view.getByText('13.5%'))
  assert.ok(view.getByText('69%'))
  assert.ok(view.getByText('40%'))
  assert.ok(view.getByText(/下次重置 2026-12-31 12:00/))
  const links = view.getAllByRole('link', { name: '查看额度详情' })
  assert.equal(links.length, 2)
  assert.match(links[0].getAttribute('href'), /^\/quota\?account=abcdef01/)
  view.unmount()
})

test('weekly-only and unknown-reset accounts stay honest', () => {
  const weeklyOnly = account({
    plan_type: null,
    windows: [
      { limit_id: 'codex', window_minutes: 10080, used_percent_bp: 2500, resets_at: null, observed_at: '2026-12-31T10:00:00Z', latest_node_id: 'node-b' },
    ],
  })
  const view = renderOverview([weeklyOnly])
  assert.ok(view.getByText('计划未知'))
  assert.ok(view.getByText('每周额度'))
  assert.equal(view.queryByText('5 小时额度'), null)
  assert.ok(view.getByText('下次重置时间未知'))
  view.unmount()
})
