// 区域可见后才发起的查询：容器首次进入视口激活；顶栏手动刷新可越过可见性门控。
// 激活后与普通 useQuery 行为一致（范围切换、刷新照常请求），激活是一次性的单向门。

import { useCallback, useEffect, useState } from 'react'
import { useQuery } from './useQuery'

const PAGE_SCOPE = Symbol('page')

export function useVisibleActivation(scope = PAGE_SCOPE) {
  const [container, setContainer] = useState(null)
  const [activeScope, setActiveScope] = useState(null)
  const ready = activeScope === scope
  const ref = useCallback(setContainer, [])

  useEffect(() => {
    if (ready || !container) return undefined
    if (typeof IntersectionObserver === 'undefined') {
      setActiveScope(scope)
      return undefined
    }
    const observer = new IntersectionObserver((entries) => {
      if (entries.some((entry) => entry.isIntersecting)) setActiveScope(scope)
    })
    observer.observe(container)
    return () => observer.disconnect()
  }, [container, ready, scope])

  // 尚未启用的查询在下一次渲染首次请求，已启用的查询由自己的刷新监听处理。
  useEffect(() => {
    setActiveScope((current) => current === scope ? current : null)
    const onRefresh = () => setActiveScope(scope)
    window.addEventListener('metria:refresh', onRefresh)
    return () => window.removeEventListener('metria:refresh', onRefresh)
  }, [scope])

  return { ref, ready }
}

/**
 * 用法：`const perf = useVisibleQuery(key, fetcher)`，再把 `perf.ref` 挂到
 * 所在区域的容器元素上；data / loading / error / refresh 与 useQuery 一致。
 * 未激活时 loading 恒为 true，避免把「还没请求」误报成「已加载的空数据」。
 */
export function useVisibleQuery(key, fetcher, { enabled = true, scope } = {}) {
  const activation = useVisibleActivation(scope)
  const ready = activation.ready && enabled
  const query = useQuery(key, fetcher, { enabled: ready })
  return {
    ...query,
    ref: activation.ref,
    ready,
    loading: !ready || query.loading,
  }
}
