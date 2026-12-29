import { CircleHelp } from 'lucide-react'
import { useMemo, useState } from 'react'
import { Tooltip } from '@/components/ui/Tooltip'
import { nearestIndex, type ChartSelection } from '@/features/history/chartModel'
import type { CapitalPoint } from '@/lib/api/performance'
import { formatMoney } from '@/lib/derive'
import { formatBeijingTimestamp } from '@/lib/scheduleTime'

const percentage = (value: number | null) => value == null ? '—' : value.toFixed(2) + '%'
const amount = (value: number | null, currency: string | null) =>
  value == null ? '—' : [formatMoney(value), currency].filter(Boolean).join(' ')

function series(rows: CapitalPoint[]) {
  const times = rows.map(row => Date.parse(row.time))
  const first = times[0], span = times[times.length - 1] - first
  let low = 0, high = 0
  for (const { percent } of rows) {
    if (percent == null) continue
    low = Math.min(low, percent)
    high = Math.max(high, percent)
  }
  if (low === high) high = 100
  const x = (index: number) => span ? (times[index] - first) / span : 0.5
  const y = (value: number) => 96 - 92 * (value - low) / (high - low)
  const path = rows.map(({ percent }, i) => {
    if (percent == null) return ''
    const position = x(i) * 1000 + ' ' + y(percent)
    // 零长度线段用圆头显示孤立快照，缺失点两侧不连线。
    return rows[i - 1]?.percent == null ? 'M' + position + 'l0 0' : 'L' + position
  }).join('')
  return { path, times, first, span, x, y, low, high }
}

export function CapitalUsage({ points, selection }: { points: CapitalPoint[]; selection: ChartSelection }) {
  const rows = useMemo(() => selection?.kind === 'interval'
    ? points.filter(row => { const t = Date.parse(row.time); return t >= selection.start && t <= selection.end })
    : points, [points, selection])
  const chart = useMemo(() => series(rows), [rows])
  const [cursor, setCursor] = useState<number | null>(null)
  const last = rows.length - 1
  const index = cursor == null ? last : Math.min(last, cursor)
  const point = rows[index]
  const title = <h3 className="flex items-center gap-1 text-sm font-medium text-ink-1">
    账户资金利用率
    <Tooltip arrow content="资金不可用比例 =（账户权益 − 可用资金）÷ 账户权益。按同一账户资产快照计算，切换品种不改变口径。权益非正或数据不全时留空。">
      <button type="button" aria-label="资金利用率计算口径" className="grid size-6 place-items-center rounded-chip text-ink-3 hover:text-ink-1 focus-visible:outline-accent"><CircleHelp size={14} /></button>
    </Tooltip>
  </h3>
  if (!point) return <div className="flex flex-wrap items-center gap-x-3 border-t border-line py-3">{title}<span className="text-sm text-ink-3">所选时段暂无账户资产快照</span></div>
  const at = formatBeijingTimestamp(point.time)
  const readout = ['不可用比例 ' + percentage(point.percent), '权益 ' + amount(point.equity, point.currency), '可用资金 ' + amount(point.available, point.currency)]
  return <section className="min-w-0 border-t border-line py-3">
    <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-sm tabular-nums text-ink-2">
      {title}
      {readout.map((item, i) => <span key={i} className={i === 0 ? 'font-medium text-ink-1' : undefined}>{item}</span>)}
      <time className="ml-auto text-xs" dateTime={point.time}>{at}</time>
    </div>
    <div className="mt-2 flex gap-2 text-xs tabular-nums text-ink-3">
      <div className="flex h-28 flex-col justify-between text-right"><span>{percentage(chart.high)}</span><span>{percentage(chart.low)}</span></div>
      <div className="min-w-0 flex-1">
        <div className="relative h-28 cursor-crosshair rounded-sm focus-visible:outline-2 focus-visible:outline-accent"
          tabIndex={0} role="slider" aria-label="按时间查看账户资金利用率" aria-valuemin={0} aria-valuemax={last}
          aria-valuenow={index} aria-valuetext={[at, ...readout].join('，')}
          onPointerMove={event => {
            const box = event.currentTarget.getBoundingClientRect()
            setCursor(nearestIndex(chart.times, chart.first + (event.clientX - box.left) / box.width * chart.span))
          }}
          onPointerLeave={() => setCursor(null)}
          onKeyDown={event => {
            const next = { ArrowLeft: index - 1, ArrowRight: index + 1, ArrowDown: index - 1, ArrowUp: index + 1, Home: 0, End: last }[event.key]
            if (next != null) { event.preventDefault(); setCursor(Math.max(0, Math.min(last, next))) }
          }}>
          <svg aria-hidden viewBox="0 0 1000 100" preserveAspectRatio="none" className="size-full overflow-visible">
            <path d="M0 4H1000 M0 96H1000" className="stroke-line" vectorEffect="non-scaling-stroke" />
            <path d={chart.path} fill="none" stroke="currentColor" strokeWidth={2} strokeLinecap="round" vectorEffect="non-scaling-stroke" className="text-accent" />
          </svg>
          <span className="absolute inset-y-0 border-l border-ink-3/60" style={{ left: chart.x(index) * 100 + '%' }}>
            {point.percent != null && <span className="absolute size-2 -translate-x-1/2 -translate-y-1/2 rounded-full bg-accent" style={{ top: chart.y(point.percent) + '%' }} />}
          </span>
        </div>
        <div className="flex justify-between"><span>{formatBeijingTimestamp(rows[0].time).slice(0,10)}</span><span>{formatBeijingTimestamp(rows[last].time).slice(0,10)}</span></div>
      </div>
    </div>
  </section>
}
