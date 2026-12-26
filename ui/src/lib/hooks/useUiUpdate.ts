import { useEffect, useRef } from 'react'
import { useLocation } from 'react-router'
import { hasPendingWrites } from '@/lib/api/client'
import { subscribeReadRecovery } from '@/lib/readRecovery'
import { useToastStore } from '@/stores/ui'
import { useWizardStore } from '@/stores/wizard'

const reloadKey = 'axile.ui.reload'

/** 只在两张列表的空闲状态更新。向导草稿离开页面后仍会保留。 */
function onList({ pathname, search }: Pick<Location, 'pathname' | 'search'>) {
  return (pathname === '/' || pathname === '/portfolios') && !search
}

function canReload() {
  const { acct } = useWizardStore.getState()
  return onList(window.location)
    && !acct.broker_type && !acct.name && !hasPendingWrites()
    && !document.querySelector('[aria-modal="true"]:not([inert], :empty), :popover-open, [aria-haspopup][aria-expanded="true"], [role="menu"], :active:is(button,a)')
    && !document.activeElement?.matches('input, textarea, select, [contenteditable]')
}

async function prepareUpdate(current: string, signal: AbortSignal) {
  const res = await fetch('/assets/ui-version.json', { cache: 'no-store', signal })
  if (!res.ok) return
  const { version, assets } = await res.json()
  if (typeof version !== 'string' || !/^[a-f0-9]{20}$/.test(version) || !Array.isArray(assets) || !assets.length) return
  if (version === current) {
    sessionStorage.removeItem(reloadKey)
    return
  }
  // 旧入口仍被代理或旧 Service Worker 返回时，同一目标只尝试一次。
  if (sessionStorage.getItem(reloadKey) === version) return
  // 升级过程中可能短暂返回 404，新一次检查需要重新验证缓存。
  await Promise.all(assets.map(async path => {
    if (typeof path !== 'string' || !/^\/assets\/[\w.-]+$/.test(path)) throw new Error('资源路径无效')
    const asset = await fetch(path, { cache: 'no-cache', signal })
    if (!asset.ok || asset.headers.get('content-type')?.includes('text/html')) throw new Error('资源尚未就绪')
    await asset.arrayBuffer()
  }))
  return version
}

/** 版本探测不参与业务重连的等待，也不触发任何写请求。 */
export function useUiUpdate() {
  const list = onList(useLocation())
  const checked = useRef(false)
  const pending = useRef<string | undefined>(undefined)
  useEffect(() => {
    const current = document.querySelector<HTMLMetaElement>('meta[name="axile-ui-version"]')?.content ?? ''
    if (!current) return
    const controller = new AbortController()
    let checking = false
    async function check() {
      if (checking || document.hidden || !navigator.onLine) return
      if (pending.current && !canReload()) return
      checking = true
      try {
        const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(15000)])
        const version = await prepareUpdate(current, signal)
        if (signal.aborted || document.hidden || !navigator.onLine) return
        checked.current = true
        if (!version) {
          pending.current = undefined
          return
        }
        if (canReload()) {
          sessionStorage.setItem(reloadKey, version)
          window.location.reload()
        } else if (pending.current !== version) {
          pending.current = version
          useToastStore.getState().toast('发现新版本，保存后返回列表自动更新', 5000)
        }
      } catch {
        // 旧服务、离线或升级未完成时保留当前页面，下一次恢复时再检查。
      } finally {
        checking = false
      }
    }
    const unsubscribe = subscribeReadRecovery(() => { void check() })
    document.addEventListener('visibilitychange', check)
    window.addEventListener('online', check)
    // 返回列表时给退出中的弹窗留出卸载时间。
    const timer = list && pending.current ? window.setTimeout(check, 500) : undefined
    if (!checked.current) void check()
    return () => {
      controller.abort()
      window.clearTimeout(timer)
      unsubscribe()
      document.removeEventListener('visibilitychange', check)
      window.removeEventListener('online', check)
    }
  }, [list])
}
