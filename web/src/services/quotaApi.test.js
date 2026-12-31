import assert from 'node:assert/strict'
import test from 'node:test'
import {
  QUOTA_ACCOUNTS_QUERY_KEY,
  quotaAccounts,
  quotaHistory,
  quotaHistoryKey,
} from './api.js'

function mockFetch(t, body = { ok: true }) {
  const calls = []
  const previous = globalThis.fetch
  globalThis.fetch = async (url) => {
    calls.push(String(url))
    return Response.json(body)
  }
  t.after(() => { globalThis.fetch = previous })
  return calls
}

test('quota query keys include account, bucket, window and day range', () => {
  const codex = { limit_id: 'codex', window_minutes: 300 }
  const premium = { limit_id: 'premium', window_minutes: 300 }
  assert.equal(QUOTA_ACCOUNTS_QUERY_KEY, 'quota-accounts')
  assert.notEqual(quotaHistoryKey('account-a', codex, 30), quotaHistoryKey('account-b', codex, 30))
  assert.notEqual(quotaHistoryKey('account-a', codex, 30), quotaHistoryKey('account-a', premium, 30))
  assert.notEqual(quotaHistoryKey('account-a', codex, 30), quotaHistoryKey('account-a', codex, 90))
})

test('quota API functions target the account and history endpoints', async (t) => {
  const calls = mockFetch(t)
  await quotaAccounts()
  await quotaHistory('abc123', { limit_id: 'codex', window_minutes: 10080 }, 30)
  assert.equal(calls[0], '/api/v1/quota/accounts')
  assert.equal(calls[1], '/api/v1/quota/accounts/abc123/history?limit_id=codex&window_minutes=10080&days=30')
})
