import { useEffect } from 'react'
import { api, q } from '../services/api'
import { clearQueryCache, useQuery } from './useQuery'

const BREAKDOWN_PATH = '/usage/breakdown'
const PRICING_UPDATED = 'metria:pricing-updated'

export function invalidateUsageBreakdown() {
  clearQueryCache(`${BREAKDOWN_PATH}?`)
  window.dispatchEvent(new CustomEvent(PRICING_UPDATED))
}

// 排行与列表使用同一接口，以完整 URL 区分时间范围、筛选和维度。
export function useUsageBreakdown(params, dim) {
  const path = `${BREAKDOWN_PATH}${q({ ...params, dim })}`
  const query = useQuery(path, () => api(path), { reuseFresh: true })
  const { refresh } = query
  useEffect(() => {
    window.addEventListener(PRICING_UPDATED, refresh)
    return () => window.removeEventListener(PRICING_UPDATED, refresh)
  }, [refresh])
  return query
}
