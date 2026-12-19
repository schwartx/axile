import { useEffect, useState } from 'react'
import { createPortal } from 'react-dom'
import { ErrorDetailsModal } from '@/components/ui/ErrorDetailsModal'
import { Tooltip } from '@/components/ui/Tooltip'
import { InkRewrite } from '@/components/ui/InkRewrite'
import { errorInfo, isConnectionError, shortErrorReason, type ErrorInfo } from '@/lib/errorInfo'
import { useDomainStore } from '@/stores/domain'
import { useLiveConnection } from '@/stores/liveConnection'

/** 后台暂停与短暂重连保持安静，只在前台持续未同步时提示。 */
function useSyncInterrupted() {
  const synced = useLiveConnection(state => state.connected)
  const [interrupted, setInterrupted] = useState(false)
  useEffect(() => {
    let timer: ReturnType<typeof setTimeout> | undefined
    const check = () => {
      clearTimeout(timer)
      setInterrupted(false)
      if (!document.hidden && !synced) timer = setTimeout(() => setInterrupted(true), 5000)
    }
    check()
    document.addEventListener('visibilitychange', check)
    return () => { clearTimeout(timer); document.removeEventListener('visibilitychange', check) }
  }, [synced])
  return !synced && interrupted
}

export function ServiceConnectionStatus({ badgeTarget }: { badgeTarget?: HTMLSpanElement | null }) {
  const ready = useDomainStore((state) => state.accountIds !== null)
  const error = useDomainStore((state) => state.accountsError)
  const syncInterrupted = useSyncInterrupted()
  const [selection, setSelection] = useState<{ title: string; info: ErrorInfo } | null>(null)
  const connecting = !ready && error == null
  const warning = !!error || syncInterrupted
  const compact = badgeTarget !== undefined
  const title = isConnectionError(error) ? '与服务器失联' : '账户数据刷新失败'
  const text = error ? isConnectionError(error) ? title : `${title} · ${shortErrorReason(error)}`
    : syncInterrupted ? '实时同步中断' : connecting ? '正在连接' : '服务正常'
  const dot = <span aria-hidden className={`block shrink-0 rounded-full ${compact ? 'size-[7px]' : 'size-2'} ${warning
    ? 'bg-warn shadow-[0_0_0_3px_var(--color-warn-soft)]'
    : `bg-accent shadow-[0_0_0_3px_var(--color-accent-soft)]${connecting ? ' animate-pulse motion-reduce:animate-none' : ''}`}`} />
  return <>
    {badgeTarget && createPortal(
      <Tooltip content={text}>
        <span role="status" aria-label={text} tabIndex={0}
          className="grid size-5 cursor-help place-items-center rounded-full focus-visible:outline-2 focus-visible:outline-accent">
          {dot}
        </span>
      </Tooltip>, badgeTarget,
    )}
    {(!compact || warning) && <span role="status" className="flex min-w-0 items-center gap-1.5 text-[14px] text-ink-2">
      {!compact && dot}
      <span className="relative min-w-0">
        <InkRewrite text={text} overflow />
        {error && <button type="button" aria-label="查看服务连接错误详情"
          className="absolute inset-0 cursor-pointer rounded focus-visible:outline-2 focus-visible:outline-accent"
          onClick={() => setSelection({ title, info: errorInfo(error) })}><span className="sr-only">{text}</span></button>}
      </span>
    </span>}
    <ErrorDetailsModal selection={selection} onClose={() => setSelection(null)} />
  </>
}
