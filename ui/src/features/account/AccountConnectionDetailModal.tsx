import { formatObservedAt } from '@/lib/scheduleTime'
import { errorOperation } from '@/lib/api/operation'
import { RecentOperations } from '@/features/diagnostics/RecentOperations'
import { DiagnosticButton, DiagnosticSummary } from '@/features/diagnostics/Diagnostics'
import type { MarketDataStatus } from '@/types/api'
import { useAccountSettingsLink } from '@/features/account/useAccountSettingsLink'
import { ConnectionProgressView } from '@/features/account/connectionProgress/ConnectionProgressView'
import { useLiveConnection } from '@/stores/liveConnection'
import { useId, useState, type ReactNode } from 'react'
import { Activity, Check } from 'lucide-react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { Link } from '@/components/ui/nav'
import type { AccountConnectionDetail } from '@/types/api'
import { connectionLabel, connectionProblem } from '@/features/account/connectionProblem'
import { AccountConnectionActions } from '@/features/account/AccountConnectionActions'
import { ConnectionIcon } from '@/features/account/AccountConnectionStatus'

import { useConnectionFeedback } from '@/features/account/useConnectionFeedback'
import { useConnectionOperation } from '@/stores/connectionOperations'

export type ConnectionSelection = { accountId: number; requestId: number; detail: AccountConnectionDetail }

function ConnectionHistory({ children, label, preview, compact = false }: {
  children: ReactNode; label: string; preview?: ReactNode; compact?: boolean
}) {
  const [open, setOpen] = useState(false)
  const id = useId()
  return <section className={`min-w-0 border-t border-line ${compact ? '' : 'py-3'}`}>
    <button type="button" aria-expanded={open} aria-controls={id} onClick={() => setOpen(value => !value)}
      className={`flex w-full cursor-pointer items-baseline gap-2 text-left text-[13px] text-ink-2 focus-visible:outline-2 focus-visible:outline-accent ${compact ? 'min-h-9 py-2' : ''}`}>
      <span aria-hidden="true">{open ? '▾' : '▸'}</span> <span className="shrink-0">{label}</span>{preview}
    </button>
    <div id={id} inert={!open} aria-hidden={!open} className={`grid transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${open ? 'visible grid-rows-[1fr]' : 'invisible grid-rows-[0fr]'}`}>
      <div className="min-h-0 overflow-hidden"><div role="region" aria-label={label}
        className={compact ? 'pb-2' : 'mt-3'}>{children}</div></div>
    </div>
  </section>
}

function ConnectionStatusRow({ label, value, icon, tone }: {
  label: string; value: string; icon: ReactNode; tone?: 'ready' | 'busy' | 'warning'
}) {
  const iconTone = tone === 'ready' || tone === 'busy' ? 'text-accent' : tone === 'warning' ? 'text-warn' : 'text-ink-2'
  return <div className="grid min-h-[34px] grid-cols-[auto_minmax(0,1fr)] items-center gap-3 py-1.5">
    <dt className="flex items-center gap-2 font-medium text-ink-1">
      <span aria-hidden="true" className={`relative size-4 shrink-0 ${iconTone}`}>{icon}</span>
      {label}
    </dt>
    <dd className={`text-right ${tone === 'ready' ? 'font-medium text-accent' : tone === 'warning' ? 'text-warn' : 'text-ink-2'}`}>{value}</dd>
  </div>
}

/** 展示共享实时状态；交易接口提供内容，公共 UI 只解析通用导航意图。 */
const marketLabels: Record<MarketDataStatus, string> = {
  uninitialized: '未使用',
  connecting: '连接中',
  ready: '可用',
  unavailable: '暂不可用',
  disconnected: '已断开',
}

export function AccountConnectionDetailModal({ selection, onClose }: {
  selection: ConnectionSelection | null; onClose: () => void
}) {
  const settingsLink = useAccountSettingsLink()
  const synced = useLiveConnection(state => state.connected)
  const market = synced ? selection?.detail.market_status : null
  const hasMarket = selection?.detail.market_status != null
  const { pending } = useConnectionOperation(selection?.accountId ?? -1)
  const feedback = useConnectionFeedback(selection?.accountId ?? -1)
  const view = selection ? connectionProblem(selection.detail) : null
  const messages = [...new Set([view?.title, view?.summary].map(message => message?.trim()))].filter(Boolean)
  const progress = selection?.detail.progress
  const trade = synced ? selection?.detail.status : 'unknown'
  const progressActive = !!trade && !['unknown', 'disconnected'].includes(trade)
  const tradeBusy = trade === 'connecting' || trade === 'recovering' || pending === 'reconnect' || pending === 'connect-account'
  const tradeWarning = trade === 'unavailable'
  const liveProgress = progressActive && (progress?.status === 'running' || (tradeWarning && progress?.status === 'failed'))
  const marketLabel = market ? marketLabels[market] : '待确认'
  const facts = view && <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-5 gap-y-2 text-ink-2">{view.facts.map(field => <div key={field.label} className="contents">
    <dt className="text-[12px] text-ink-3">{field.label}</dt><dd className="min-w-0 tabular-nums">{field.value}</dd>
  </div>)}</dl>
  const progressView = selection && progress && <ConnectionProgressView key={progress.run_id} progress={progress} active={progressActive} compactSummary={hasMarket}
    source={{ kind: 'account', accountId: selection.accountId, runId: progress.run_id }} />
  const current = selection && progress?.run_id && !['queued', 'running'].includes(progress.status)
    ? { accountId: selection.accountId, runId: progress.run_id } : undefined
  const failedRequest = errorOperation(feedback.error)
  const last = selection?.detail.last_failure_run_id
  const history = selection && last && last !== current?.runId ? { accountId: selection.accountId, runId: last } : undefined
  const footerActions = <>
    <DiagnosticButton target={failedRequest ?? current}
      failure={!failedRequest && tradeWarning && progress?.status === 'failed' && view
        ? { title: view.title, message: view.summary } : undefined} />
    <button type="button" aria-label="关闭详情" onClick={onClose} className="cursor-pointer rounded-lg border border-line px-3 py-2 text-[13px] text-ink-2">关闭</button>
  </>
  return <CenteredModal open={selection !== null} title={selection?.detail.status === 'unavailable' ? '账户连接告警' : '账户连接详情'} onClose={onClose}
    widthClassName={hasMarket ? 'w-[440px]' : 'w-[640px]'}
    footer={selection
      ? <AccountConnectionActions key={selection.accountId} accountId={selection.accountId} detail={selection.detail}>{footerActions}</AccountConnectionActions>
      : <div className="flex flex-wrap items-center justify-end gap-2 border-t border-line px-[22px] py-3">{footerActions}</div>}>
    <div className={`min-w-0 text-[13px] leading-relaxed [overflow-wrap:anywhere] ${hasMarket ? 'space-y-1.5' : 'space-y-4'}`}>
      {view && <>
        {hasMarket && selection && <dl aria-label="当前连接状态" className="divide-y divide-line">
          <ConnectionStatusRow label="交易"
            value={tradeBusy && trade !== 'recovering' ? '连接中…' : tradeWarning ? '连接异常' : synced ? connectionLabel(selection.detail) : '待确认'}
            icon={<ConnectionIcon connected={trade === 'ready'} busy={tradeBusy} className="connection-link-detail"
              phase={tradeBusy ? 'connecting' : trade === 'ready' ? 'closed' : 'open'} />}
            tone={tradeBusy ? 'busy' : tradeWarning ? 'warning' : trade === 'ready' ? 'ready' : undefined} />
          <ConnectionStatusRow label="行情" value={marketLabel} icon={<>
            <Activity size={16} />
            {market === 'connecting' && <Activity size={16} className="connection-market-sweep absolute inset-0 text-accent motion-reduce:hidden" />}
          </>} tone={market === 'ready' ? 'ready' : market === 'unavailable' ? 'warning' : undefined} />
        </dl>}
        {(!hasMarket || tradeWarning) && <p className="whitespace-pre-wrap text-[14px] text-ink-2">{messages.join('\n')}</p>}
        {current && progressActive && !tradeBusy && ((tradeWarning && progress?.status === 'failed') || (trade === 'ready' && progress?.status === 'succeeded')) &&
          <DiagnosticSummary target={current} failed={tradeWarning} />}
        {hasMarket && progressView && (liveProgress ? <section className="border-t border-line pt-2">
          <h3 className="font-medium text-ink-1">交易连接进度</h3>
          {progressView}
        </section> : <ConnectionHistory compact key={`trade:${selection?.requestId}:${progress?.run_id}`} label="上次交易连接"
          preview={<span className="ml-auto flex items-center gap-1.5 text-xs tabular-nums">
            {progress?.finished_at && <time dateTime={progress.finished_at}>{formatObservedAt(progress.finished_at, Date.now(), 'second')}</time>}
            {progress?.status === 'succeeded' && <><Check size={14} aria-hidden className="text-accent" />成功</>}
            {progress?.status === 'failed' && <span className="text-warn">失败</span>}
            {progress?.status === 'cancelled' && <span>已取消</span>}
          </span>}>{progressView}</ConnectionHistory>)}
        {!hasMarket && <>{progressView}{facts}</>}
        {feedback.label && !tradeWarning && <p className="text-warn">{feedback.label}</p>}
        {tradeWarning && selection && <Link {...settingsLink(selection.accountId, 'connection')} onClick={onClose}
          className="inline-flex rounded-lg border border-line px-3 py-2 text-accent focus-visible:outline-2 focus-visible:outline-accent">检查连接设置</Link>}
        {history && history.runId !== failedRequest?.runId && <section className="flex flex-wrap items-center justify-between gap-x-4 border-t border-line py-2">
          <span className="text-ink-2">上次连接失败 {selection?.detail.last_failure_at && <time className="ml-1 text-[12px] text-ink-3 tabular-nums" dateTime={selection.detail.last_failure_at}>{formatObservedAt(selection.detail.last_failure_at, Date.now(), 'second')}</time>}</span>
          <DiagnosticButton target={history} label="查看上次失败" />
        </section>}
        {hasMarket && <ConnectionHistory compact key={`connection:${selection!.requestId}`} label="连接状态记录">{facts}</ConnectionHistory>}
        {selection && <RecentOperations key={`recent:${selection.accountId}`} accountId={selection.accountId} />}
        {!hasMarket && <p className="pb-2 text-[12px] text-ink-3">连接后会核对资产和委托，交易任务需另行执行。</p>}
      </>}
    </div>
  </CenteredModal>
}
