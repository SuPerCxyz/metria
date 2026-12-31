// GPT 订阅额度展示口径：窗口、账号短标识、百分比、重置时间和历史分段。

const DAY_MS = 24 * 60 * 60 * 1000

const PLAN_LABELS = {
  free: 'Free',
  go: 'Go',
  plus: 'Plus',
  pro: 'Pro',
  prolite: 'Pro Lite',
  promax: 'Pro Max',
  team: 'Team',
  business: 'Business',
  self_serve_business_prolite: 'Business Pro Lite',
  self_serve_business_usage_based: 'Business Usage Based',
  enterprise_cbp_automation: 'Enterprise CBP',
  enterprise_cbp_usage_based: 'Enterprise CBP Usage Based',
  enterprise: 'Enterprise',
  edu: 'Edu',
  edu_plus: 'Edu Plus',
  edu_pro: 'Edu Pro',
  sci: 'Sci',
  sci_plus: 'Sci Plus',
}

function validTimeZone(timezone) {
  if (typeof timezone !== 'string' || !timezone.trim()) return null
  try {
    new Intl.DateTimeFormat('en-US', { timeZone: timezone }).format(new Date())
    return timezone
  } catch {
    return null
  }
}

/** 使用传入的 IANA 时区；无效或缺失时使用浏览器 IANA 时区，最后回退 UTC。 */
export function resolveQuotaTimeZone(timezone) {
  const explicit = validTimeZone(timezone)
  if (explicit) return explicit
  try {
    return validTimeZone(Intl.DateTimeFormat().resolvedOptions().timeZone) || 'UTC'
  } catch {
    return 'UTC'
  }
}

/** 中文 24 小时制时间；默认带日期。 */
export function formatQuotaTime(value, timezone, { seconds = false, date = true } = {}) {
  if (value === null || value === undefined || value === '') return '—'
  const parsed = value instanceof Date ? value : new Date(value)
  if (Number.isNaN(parsed.getTime())) return '—'
  const parts = new Intl.DateTimeFormat('zh-CN', {
    timeZone: resolveQuotaTimeZone(timezone),
    year: 'numeric',
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    ...(seconds ? { second: '2-digit' } : {}),
    hour12: false,
    hourCycle: 'h23',
  }).formatToParts(parsed)
  const get = (type) => parts.find((part) => part.type === type)?.value || ''
  const time = `${get('hour')}:${get('minute')}${seconds ? `:${get('second')}` : ''}`
  if (!date) return time
  return `${get('year')}-${get('month')}-${get('day')} ${time}`
}

/** 图表横轴：短窗口只显示时间，超过一天的窗口显示月日和分钟。 */
export function formatQuotaAxisTime(value, timezone, includeDate = false) {
  const full = formatQuotaTime(value, timezone, { date: true })
  if (full === '—') return full
  if (!includeDate) return full.slice(11)
  return full.slice(5)
}

export function formatPercentNumber(value) {
  if (value === null || value === undefined || !Number.isFinite(Number(value))) return '—'
  const n = Number(value)
  return `${n.toFixed(2).replace(/\.00$/, '').replace(/(\.\d)0$/, '$1')}%`
}

export function formatQuotaPercent(usedPercentBp) {
  if (usedPercentBp === null || usedPercentBp === undefined || !Number.isFinite(Number(usedPercentBp))) return '—'
  return formatPercentNumber(Number(usedPercentBp) / 100)
}

export function clampQuotaPercent(usedPercentBp) {
  const n = Number(usedPercentBp)
  if (!Number.isFinite(n)) return 0
  return Math.min(100, Math.max(0, n / 100))
}

export function shortAccountId(id) {
  if (!id) return '未知账号'
  return String(id).toLowerCase().slice(0, 8)
}

export function planLabel(planType) {
  if (!planType || String(planType).toLowerCase() === 'unknown') return '计划未知'
  const key = String(planType).toLowerCase()
  if (PLAN_LABELS[key]) return PLAN_LABELS[key]
  return key.replace(/_/g, ' ').replace(/\b\w/g, (char) => char.toUpperCase())
}

export function windowDurationLabel(windowMinutes) {
  const minutes = Number(windowMinutes)
  if (!Number.isFinite(minutes) || minutes <= 0) return '未知窗口'
  if (minutes === 300) return '5 小时'
  if (minutes === 10080) return '每周'
  if (minutes % 10080 === 0) return `${minutes / 10080} 周`
  if (minutes % 1440 === 0) return `${minutes / 1440} 天`
  if (minutes % 60 === 0) return `${minutes / 60} 小时`
  return `${minutes} 分钟`
}

export function quotaWindowKey(window) {
  return `${window?.limit_id || 'unknown'}:${window?.window_minutes ?? 'unknown'}`
}

export function sortQuotaWindows(windows) {
  const priority = { 300: 0, 10080: 1 }
  return (Array.isArray(windows) ? windows : [])
    .filter((window) => window && Number.isFinite(Number(window.window_minutes)) && Number(window.window_minutes) > 0)
    .slice()
    .sort((left, right) => {
      const leftOrder = priority[left.window_minutes] ?? 100 + Number(left.window_minutes)
      const rightOrder = priority[right.window_minutes] ?? 100 + Number(right.window_minutes)
      return leftOrder - rightOrder || String(left.limit_id || '').localeCompare(String(right.limit_id || ''))
    })
}

/** 账号存在多个限额桶时在窗口名中带上桶名，避免相同 duration 无法区分。 */
export function windowOptionLabel(window, allWindows = []) {
  const base = `${windowDurationLabel(window?.window_minutes)}额度`
  const limitIds = new Set((Array.isArray(allWindows) ? allWindows : [])
    .map((item) => item?.limit_id)
    .filter(Boolean))
  if (window?.limit_id && limitIds.size > 1) return `${window.limit_id} · ${base}`
  return base
}

function referenceNow(serverTime, nowMs) {
  const serverMs = Date.parse(serverTime || '')
  return Number.isFinite(serverMs) ? serverMs : nowMs
}

export function resetState(resetsAt, serverTime, nowMs = Date.now()) {
  if (!resetsAt) return { status: 'unknown', at: null, remainingMs: null }
  const resetMs = Date.parse(resetsAt)
  if (!Number.isFinite(resetMs)) return { status: 'unknown', at: null, remainingMs: null }
  const remainingMs = resetMs - referenceNow(serverTime, nowMs)
  if (remainingMs <= 0) return { status: 'past', at: resetsAt, remainingMs: 0 }
  return { status: 'upcoming', at: resetsAt, remainingMs }
}

export function nextResetInfo(windows, serverTime, nowMs = Date.now()) {
  const now = referenceNow(serverTime, nowMs)
  const times = (Array.isArray(windows) ? windows : [])
    .map((window) => ({ raw: window?.resets_at || null, time: Date.parse(window?.resets_at || '') }))
    .filter((item) => Number.isFinite(item.time))
  const future = times.filter((item) => item.time > now).sort((left, right) => left.time - right.time)
  if (future.length > 0) {
    return {
      status: 'upcoming',
      at: future[0].raw,
      remainingMs: future[0].time - now,
    }
  }
  if (times.length > 0) return { status: 'past', at: null, remainingMs: 0 }
  return { status: 'unknown', at: null, remainingMs: null }
}

export function formatResetRemaining(remainingMs) {
  if (remainingMs === null || remainingMs === undefined || !Number.isFinite(Number(remainingMs)) || Number(remainingMs) <= 0) return ''
  const totalMinutes = Math.floor(Number(remainingMs) / 60000)
  if (totalMinutes < 1) return '不到 1 分钟后'
  if (totalMinutes < 60) return `${totalMinutes} 分钟后`
  const hours = Math.floor(totalMinutes / 60)
  const minutes = totalMinutes % 60
  if (hours < 24) return `${hours} 小时${minutes ? ` ${minutes} 分` : ''}后`
  const days = Math.floor(hours / 24)
  const remainderHours = hours % 24
  return `${days} 天${remainderHours ? ` ${remainderHours} 小时` : ''}后`
}

export function isStaleObservation(observedAt, serverTime, thresholdMs = DAY_MS) {
  const observedMs = Date.parse(observedAt || '')
  if (!Number.isFinite(observedMs)) return false
  const now = referenceNow(serverTime, Date.now())
  return now - observedMs > thresholdMs
}

export function resetKindLabel(kind) {
  if (kind === 'scheduled') return '正常重置'
  if (kind === 'early') return '提前重置（原因未提供）'
  return '重置时间未知'
}

/** 将浏览器英文网络错误转成可读提示；服务端返回的中文错误保持原样。 */
export function normalizeQuotaError(error, fallback = '加载失败，请稍后重试') {
  if (!error) return null
  const message = typeof error === 'string' ? error : error.message
  if (!message || /^(failed to fetch|networkerror|load failed|aborted)$/i.test(String(message).trim())) {
    return new Error(fallback)
  }
  return error instanceof Error ? error : new Error(String(message))
}

/**
 * 把额度状态点构造成单序列折线数据：按时间排序，遇到新额度周期插入 null
 * 分隔点，图表不会跨重置连线。x 为 epoch ms，供 LinearScale 使用。
 */
export function buildQuotaChartSeries(points) {
  const rows = (Array.isArray(points) ? points : [])
    .map((point) => {
      const time = Date.parse(point?.observed_at || '')
      const used = Number(point?.used_percent_bp) / 100
      if (!Number.isFinite(time) || !Number.isFinite(used)) return null
      return {
        x: time,
        y: used,
        periodId: point.period_id || point.resets_at || 'unknown',
        resetsAt: point.resets_at || null,
        nodeId: point.node_id || null,
      }
    })
    .filter(Boolean)
    .sort((left, right) => left.x - right.x || left.periodId.localeCompare(right.periodId))

  if (rows.length === 0) return []
  const series = []
  let previous = null
  for (const row of rows) {
    if (previous && row.periodId !== previous.periodId) {
      let gapX = previous.x + (row.x - previous.x) / 2
      if (!Number.isFinite(gapX) || gapX <= previous.x) gapX = previous.x + 0.5
      if (gapX >= row.x) gapX = Math.max(previous.x + 0.25, row.x - 0.25)
      series.push({ x: gapX, y: null, periodId: '__gap__' })
    }
    series.push(row)
    previous = row
  }
  return series
}
