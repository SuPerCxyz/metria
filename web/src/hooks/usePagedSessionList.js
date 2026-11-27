// 会话明细分页加载：首批可单独限量，按 next_cursor 追加，按 id 去重。

import { useCallback, useEffect, useRef, useState } from 'react'
import { api } from '../services/api'
import { markRefreshFailure, sharedRequest } from './useQuery'

export function usePagedSessionList(path, field, {
  enabled = true,
  limit = 100,
  firstLimit = limit,
  fetcher = api,
} = {}) {
  const [items, setItems] = useState([])
  const [total, setTotal] = useState(null)
  const [hasMore, setHasMore] = useState(false)
  const [loading, setLoading] = useState(true)
  const [loadingMore, setLoadingMore] = useState(false)
  const [error, setError] = useState(null)
  const requestRef = useRef(0)
  const cursorRef = useRef(null)
  const hasMoreRef = useRef(false)
  const loadingRef = useRef(false)
  const abortRef = useRef(null)

  const fetchPage = useCallback(async (nextCursor, replace) => {
    const requestId = requestRef.current + 1
    requestRef.current = requestId
    // 新的分页/刷新请求取代旧请求：先取消旧等待，避免卸载或切换时泄漏。
    abortRef.current?.abort()
    const controller = new AbortController()
    abortRef.current = controller
    loadingRef.current = true
    if (replace) setLoading(true)
    else setLoadingMore(true)
    try {
      const params = new URLSearchParams({ limit: String(replace ? firstLimit : limit) })
      if (nextCursor) params.set('cursor', nextCursor)
      const url = `${path}?${params.toString()}`
      // 走 sharedRequest：计入顶栏刷新窗口的活动计数，并复用同一套请求生命周期。
      // 传入本组件自己的 signal，卸载时只取消自己的等待。
      const data = await sharedRequest(
        `paged:${url}:${requestId}`,
        (options) => fetcher(url, options),
        { signal: controller.signal },
      )
      if (requestRef.current !== requestId) return
      const page = Array.isArray(data?.[field]) ? data[field] : []
      setItems((previous) => {
        if (replace) return page
        const seen = new Set(previous.map((item) => item.id))
        return [...previous, ...page.filter((item) => !seen.has(item.id))]
      })
      setTotal(typeof data?.total === 'number' ? data.total : null)
      cursorRef.current = data?.next_cursor || null
      hasMoreRef.current = Boolean(data?.has_more)
      setHasMore(hasMoreRef.current)
      setError(null)
    } catch (e) {
      if (requestRef.current !== requestId) return
      if (e?.name === 'AbortError') return
      markRefreshFailure()
      setError(e)
    } finally {
      if (requestRef.current === requestId) {
        loadingRef.current = false
        setLoading(false)
        setLoadingMore(false)
      }
    }
  }, [fetcher, field, firstLimit, limit, path])

  useEffect(() => {
    cursorRef.current = null
    hasMoreRef.current = false
    loadingRef.current = false
    setItems([])
    setTotal(null)
    setHasMore(false)
    setError(null)
    setLoadingMore(false)
    if (enabled) fetchPage(null, true)
    return () => {
      requestRef.current += 1
      abortRef.current?.abort()
    }
  }, [enabled, fetchPage])

  const loadMore = useCallback(() => {
    if (!enabled || !hasMoreRef.current || loadingRef.current) return
    fetchPage(cursorRef.current, false)
  }, [enabled, fetchPage])

  const refresh = useCallback(() => {
    if (!enabled) return
    cursorRef.current = null
    hasMoreRef.current = false
    fetchPage(null, true)
  }, [enabled, fetchPage])

  // 顶栏刷新：重置游标并重新拉第一页；calls/timeline/tools 各自监听自己的路径。
  // 与 session-detail / session-stats 的 useQuery 刷新互不重复（端点不同）。
  useEffect(() => {
    const onRefresh = () => refresh()
    window.addEventListener('metria:refresh', onRefresh)
    return () => window.removeEventListener('metria:refresh', onRefresh)
  }, [refresh])

  return { items, total, hasMore, loading: !enabled || loading, loadingMore, error, loadMore, refresh }
}
