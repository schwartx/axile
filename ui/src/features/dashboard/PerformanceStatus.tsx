import { Info, LoaderCircle, TriangleAlert } from 'lucide-react'
import { NumberTicker } from '@/components/ui/NumberTicker'
import { Tooltip } from '@/components/ui/Tooltip'
import { returnColor } from '@/features/history/performance'
import type { PerformanceSummary } from '@/types/api'

const signed = { signDisplay: 'exceptZero', minimumFractionDigits: 2, maximumFractionDigits: 2 } as const

export function TodayPnl({ pnl, tradingDay }: { pnl: { amount: number; pct: number } | null; tradingDay?: string | null }) {
  const date = tradingDay?.replace(/^(\d{4})(\d{2})(\d{2})$/, '$1-$2-$3')
  const label = tradingDay === undefined ? '今日' : date ? `${date.slice(5)} 交易日` : '交易日'
  const title = date ? `${date} 交易日 · 夜盘与日盘合计，盈亏按权益减去静态权益计算，收益率以静态权益为基准` : undefined
  if (!pnl) return <span title={title} className="text-ink-3">{label} —</span>
  return <span title={title} className={`num whitespace-nowrap ${returnColor(pnl.amount)}`}>
    {label} <NumberTicker value={pnl.amount} format={signed} />（<NumberTicker value={pnl.pct} format={signed} suffix="%" />）
  </span>
}

const LABELS = {
  empty: '暂无历史绩效',
  pending: '历史绩效等待更新',
  stale: '历史绩效待更新',
  failed: '历史绩效更新失败',
  ready: '',
}

/** 固定槽位保留收益行布局；仅等待更新时旋转，不把过期结果表现为计算中。 */
export function PerformanceStatus({ status = 'empty' }: { status?: PerformanceSummary['status'] }) {
  const label = LABELS[status]
  const Icon = status === 'failed' ? TriangleAlert : status === 'empty' ? Info : LoaderCircle
  return <span className="ml-1 inline-grid h-4 w-4 shrink-0 place-items-center align-middle">
    {label && <Tooltip content={label}>
      <span tabIndex={0} role="img" aria-label={label}
        className={`inline-flex cursor-default rounded-sm focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent ${status === 'failed' ? 'text-warn' : 'text-ink-3'}`}>
        <Icon size={13} aria-hidden className={status === 'pending' ? 'animate-spin motion-reduce:animate-none' : undefined} />
      </span>
    </Tooltip>}
  </span>
}
