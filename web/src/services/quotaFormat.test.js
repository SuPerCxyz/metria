import assert from 'node:assert/strict'
import test from 'node:test'
import {
  buildQuotaChartSeries,
  clampQuotaPercent,
  formatQuotaAxisTime,
  formatQuotaPercent,
  formatQuotaTime,
  formatResetRemaining,
  isStaleObservation,
  nextResetInfo,
  normalizeQuotaError,
  planLabel,
  resetKindLabel,
  resetState,
  shortAccountId,
  sortQuotaWindows,
  windowDurationLabel,
  windowOptionLabel,
} from './quotaFormat.js'

test('formats account, plan, credits and percentages honestly', () => {
  assert.equal(shortAccountId('ABCDEF0123456789'), 'abcdef01')
  assert.equal(shortAccountId(null), '未知账号')
  assert.equal(planLabel('plus'), 'Plus')
  assert.equal(planLabel('prolite'), 'Pro Lite')
  assert.equal(planLabel(null), '计划未知')
  assert.equal(formatQuotaPercent(1350), '13.5%')
  assert.equal(formatQuotaPercent(0), '0%')
  assert.equal(formatQuotaPercent(10000), '100%')
  assert.equal(formatQuotaPercent(null), '—')
  assert.equal(clampQuotaPercent(12000), 100)
  assert.equal(clampQuotaPercent(-1), 0)
})

test('derives window labels from reported minutes and distinguishes buckets', () => {
  assert.equal(windowDurationLabel(300), '5 小时')
  assert.equal(windowDurationLabel(10080), '每周')
  assert.equal(windowDurationLabel(1440), '1 天')
  assert.equal(windowDurationLabel(90), '90 分钟')
  const windows = [{ limit_id: 'codex', window_minutes: 300 }, { limit_id: 'premium', window_minutes: 300 }]
  assert.equal(windowOptionLabel(windows[0], windows), 'codex · 5 小时额度')
  assert.equal(windowOptionLabel(windows[0], [windows[0]]), '5 小时额度')
  assert.deepEqual(sortQuotaWindows([{ limit_id: 'codex', window_minutes: 10080 }, { limit_id: 'codex', window_minutes: 300 }]).map((w) => w.window_minutes), [300, 10080])
})

test('formats times in the requested IANA timezone with 24-hour Chinese format', () => {
  const iso = '2026-12-31T12:34:56Z'
  assert.equal(formatQuotaTime(iso, 'UTC'), '2026-12-31 12:34')
  assert.equal(formatQuotaTime(iso, 'Asia/Shanghai'), '2026-12-31 20:34')
  assert.equal(formatQuotaAxisTime(Date.parse(iso), 'UTC', false), '12:34')
  assert.equal(formatQuotaAxisTime(Date.parse(iso), 'UTC', true), '12-31 12:34')
  assert.equal(formatQuotaTime('invalid', 'UTC'), '—')
})

test('describes reset countdown, past reset, unknown reset and staleness', () => {
  const server = '2026-12-31T10:00:00Z'
  assert.deepEqual(resetState('2026-12-31T12:15:00Z', server), {
    status: 'upcoming',
    at: '2026-12-31T12:15:00Z',
    remainingMs: 2 * 3600_000 + 15 * 60_000,
  })
  assert.equal(formatResetRemaining(2 * 3600_000 + 15 * 60_000), '2 小时 15 分后')
  assert.equal(formatResetRemaining(30_000), '不到 1 分钟后')
  assert.equal(resetState('2026-12-31T09:00:00Z', server).status, 'past')
  assert.equal(resetState(null, server).status, 'unknown')
  assert.equal(nextResetInfo([
    { resets_at: '2026-12-31T18:00:00Z' },
    { resets_at: '2026-12-31T11:00:00Z' },
  ], server).at, '2026-12-31T11:00:00Z')
  assert.equal(nextResetInfo([{ resets_at: '2026-12-31T09:00:00Z' }], server).status, 'past')
  assert.equal(nextResetInfo([{ resets_at: null }], server).status, 'unknown')
  assert.equal(formatResetRemaining(0), '')
  assert.equal(isStaleObservation('2026-12-30T09:00:00Z', server), true)
  assert.equal(isStaleObservation('2026-12-31T09:00:00Z', server), false)
  assert.equal(resetKindLabel('scheduled'), '正常重置')
  assert.equal(resetKindLabel('early'), '提前重置（原因未提供）')
  assert.equal(resetKindLabel('unknown'), '重置时间未知')
})

test('splits quota history at period boundaries without connecting across resets', () => {
  const series = buildQuotaChartSeries([
    { observed_at: '2026-12-31T10:00:00Z', used_percent_bp: 1200, period_id: 'p1' },
    { observed_at: '2026-12-31T11:00:00Z', used_percent_bp: 2500, period_id: 'p1' },
    { observed_at: '2026-12-31T12:00:00Z', used_percent_bp: 300, period_id: 'p2' },
  ])
  assert.equal(series.length, 4)
  assert.equal(series[1].y, 25)
  assert.equal(series[2].y, null)
  assert.ok(series[2].x > series[1].x && series[2].x < series[3].x)
  assert.equal(series[3].periodId, 'p2')
  assert.deepEqual(buildQuotaChartSeries([]), [])
  assert.equal(buildQuotaChartSeries([{ observed_at: 'bad', used_percent_bp: 1 }]).length, 0)
})

test('normalizes browser network errors without replacing server messages', () => {
  assert.equal(normalizeQuotaError(new TypeError('Failed to fetch'), '额度加载失败').message, '额度加载失败')
  assert.equal(normalizeQuotaError(new Error('权限不足'), '额度加载失败').message, '权限不足')
  assert.equal(normalizeQuotaError(null), null)
})
