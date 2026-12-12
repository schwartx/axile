import { useEffect, useState } from 'react'
import { createPortal } from 'react-dom'
import { RefreshCw } from 'lucide-react'
import { ErrorDetailsModal } from '@/components/ui/ErrorDetailsModal'
import { Tooltip } from '@/components/ui/Tooltip'
import { InkRewrite } from '@/components/ui/InkRewrite'
import { errorInfo, isConnectionError, shortErrorReason, type ErrorInfo } from '@/lib/errorInfo'
import { timeAgo } from '@/lib/format'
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

function DataAge({ updatedAt, prefix = '· 数据 ' }: { updatedAt: number; prefix?: string }) {
  const [, tick] = useState(0)
  useEffect(() => {
    const timer = setInterval(() => tick(value => value + 1), 1000)
    return () => clearInterval(timer)
  }, [])
  return <span className="whitespace-nowrap">{prefix}{timeAgo(updatedAt)}</span>
}

/** 由 dashboard 的真实读取驱动；外壳和设置向导共用唯一的连接入口。 */
export function ServiceConnectionStatus({ badgeTarget }: { badgeTarget?: HTMLSpanElement | null }) {
  const updatedAt = useDomainStore((state) => state.accountsUpdatedAt)
  const error = useDomainStore((state) => state.accountsError)
  const refresh = useDomainStore((state) => state.refreshAccounts)
  const syncInterrupted = useSyncInterrupted()
  const [selection, setSelection] = useState<{ title: string; info: ErrorInfo } | null>(null)
  const connecting = updatedAt == null && error == null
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
      <Tooltip content={<>
        <span className="block">{text}</span>
        {updatedAt != null && <DataAge updatedAt={updatedAt} prefix="数据更新于 " />}
      </>}>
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
      {!error && updatedAt != null && !syncInterrupted && <DataAge updatedAt={updatedAt} />}
    </span>}
    {error && <Tooltip content={`${shortErrorReason(error)}；点击重试`}>
      <button type="button" aria-label="重试连接服务器" className="cursor-pointer text-ink-3 hover:text-warn" onClick={() => void refresh()}>
        <RefreshCw size={14} aria-hidden />
      </button>
    </Tooltip>}
    <ErrorDetailsModal selection={selection} onClose={() => setSelection(null)} />
  </>
}
