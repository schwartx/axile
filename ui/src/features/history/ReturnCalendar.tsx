import { CalendarRange, ChevronLeft, ChevronRight, CircleHelp } from 'lucide-react'
import { useCallback, useMemo, useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { ContentSwap } from '@/components/ui/ContentSwap'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { Segmented } from '@/components/ui/Segmented'
import { Tooltip } from '@/components/ui/Tooltip'
import { monthDays, moveMonth } from '@/components/ui/datePickerModel'
import { shanghaiDay } from '@/features/history/costs'
import { returnColor, returnText } from '@/features/history/performance'
import { performanceEntry, readChart } from '@/features/history/performanceCache'
import type { BacktestMode } from '@/features/history/viewState'
import type { AnalysisDisplay } from '@/lib/api/performance'
import { usePolling } from '@/lib/hooks/usePolling'
import type { AccountPerformance } from '@/types/api'

type Metric = 'account' | 'backtest' | 'gap'
type Returns = Record<Metric, number | null>
type Props = { accountId: number; snapshot: AnalysisDisplay; mode: BacktestMode; trial: boolean }
const metrics: { value: Metric; label: string }[] = [
  { value: 'account', label: '实盘' }, { value: 'backtest', label: '回测' }, { value: 'gap', label: '收益差' },
]

function returns(account: number | null, backtest: number | null): Returns {
  return { account, backtest, gap: account == null || backtest == null ? null : backtest - account }
}

function compound(days: Returns[], key: 'account' | 'backtest') {
  if (!days.length || days.some(day => day[key] == null)) return null
  return days.reduce((factor, day) => factor * (1 + day[key]!), 1) - 1
}

function Readings({ values }: { values: Returns }) {
  return <div className="flex flex-wrap items-baseline gap-x-3 sm:gap-x-5">
    {metrics.map(({ value, label }) => <span key={value} className="inline-flex items-baseline gap-1">
      {label}<b className={`text-sm font-semibold sm:text-base ${value === 'account' ? returnColor(values[value]) : 'text-ink-1'}`}>
        {returnText(values[value], value === 'gap' ? 'pp' : '%')}
      </b>
    </span>)}
  </div>
}

export function ReturnCalendar(props: Props) {
  const [open, setOpen] = useState(false)
  return <>
    <Tooltip content="收益日历" arrow>
      <button type="button" aria-haspopup="dialog" aria-label="收益日历" onClick={() => setOpen(true)}
        className="grid size-8 cursor-pointer place-items-center rounded-lg hover:bg-fill focus-visible:outline-accent">
        <CalendarRange size={16} aria-hidden />
      </button>
    </Tooltip>
    <CenteredModal open={open} onClose={() => setOpen(false)} title="收益日历" widthClassName="w-[760px]" bodyPadding={false}>
      <CalendarData {...props} />
    </CenteredModal>
  </>
}

function CalendarData({ accountId, snapshot, mode, trial }: Props) {
  const { version } = snapshot
  const cached = snapshot.range === 'all' ? snapshot : performanceEntry(accountId, 'all').state.displayed
  const current = cached?.version === version ? cached : null
  const query = usePolling(useCallback((signal: AbortSignal) => readChart(accountId, version, 'all', signal), [accountId, version]), {
    queryKey: `calendar:${accountId}:${version}`, enabled: !current, intervalMs: 0,
  })
  const data = (current ?? query.data)?.result
  if (!data) return <div className="p-5 text-sm text-ink-2">
    {query.error ? <ErrorNotice intent="read" title="收益日历读取失败" error={query.error} onRetry={query.refresh} /> : '正在读取收益日历…'}
  </div>
  if (!data.points.length) return <p className="p-5 text-sm text-ink-2">暂无绩效观测</p>
  return <CalendarMonth data={data} mode={mode} trial={trial} />
}

function CalendarMonth({ data, mode, trial }: { data: AccountPerformance; mode: BacktestMode; trial: boolean }) {
  const today = shanghaiDay(new Date().toISOString())
  const first = data.points[0].date.slice(0, 10)
  const last = data.points.at(-1)!.date.slice(0, 10)
  const [month, setMonth] = useState(() => last.slice(0, 7))
  const [metric, setMetric] = useState<Metric>('account')
  const [pinned, setPinned] = useState<string | null>(null)
  const [hover, setHover] = useState<string | null>(null)
  const daily = useMemo(() => {
    const map = new Map<string, Returns>()
    for (const p of data.points) {
      // 带时刻的起始基准不参与日收益统计。
      if (p.date.length === 10) map.set(p.date, returns(p.account_daily_return, mode === 'target' ? p.target_portfolio_daily_return ?? null : p.portfolio_daily_return))
    }
    return map
  }, [data, mode])
  const grid = monthDays(month)
  const dates = grid.filter(day => day.startsWith(month))
  const observed = dates.filter(day => daily.has(day))
  const days = observed.map(day => daily.get(day)!)
  const summary = returns(compound(days, 'account'), compound(days, 'backtest'))
  const selected = pinned ?? hover ?? observed.at(-1)
  const unit = metric === 'gap' ? 'pp' : '%'
  const peak = Math.max(...days.map(day => Math.abs(day[metric] ?? 0)))
  const changeMonth = (value: string) => {
    setPinned(null)
    setHover(null)
    setMonth(value.slice(0, 7))
  }
  const control = 'grid size-8 place-items-center rounded-lg hover:bg-fill disabled:opacity-35 focus-visible:outline-accent'
  return <div className="px-2 py-3 text-xs text-ink-2 tabular-nums sm:px-5">
    <div className="flex flex-wrap items-center justify-between gap-2">
      <div className="flex items-center gap-1">
        <button type="button" className={control} aria-label="上个月" disabled={month <= first.slice(0, 7)} onClick={() => changeMonth(moveMonth(month + '-01', -1))}><ChevronLeft size={16} /></button>
        <strong className="w-24 text-center text-sm font-semibold text-ink-1">{month.slice(0, 4)} 年 {Number(month.slice(5))} 月</strong>
        <button type="button" className={control} aria-label="下个月" disabled={month >= today.slice(0, 7)} onClick={() => changeMonth(moveMonth(month + '-01', 1))}><ChevronRight size={16} /></button>
        <button type="button" className="h-7 rounded-md px-2 hover:bg-fill disabled:opacity-50" disabled={month === today.slice(0, 7)} onClick={() => changeMonth(today)}>本月</button>
      </div>
      <fieldset className="flex items-center gap-2"><legend className="sr-only">日历指标</legend><Segmented size="sm" options={metrics} value={metric} onChange={setMetric} />
        <span className="sm:hidden">单位 {unit}</span>
      </fieldset>
    </div>
    <div className="my-3 flex flex-wrap items-center justify-between gap-2">
      <Readings values={summary} />
      <span>实盘盈利 {days.filter(d => (d.account ?? 0) > 0).length} 天　亏损 {days.filter(d => (d.account ?? 0) < 0).length} 天</span>
    </div>
    <div className="flex flex-wrap items-center gap-x-2 text-ink-3">
      <span>{observed.length ? `观测 ${observed[0].slice(5)} 至 ${observed.at(-1)!.slice(5)} · ${days.length} 天` : '本月暂无观测'}</span>
      <span>回测 · {mode === 'target' ? '目标权重' : '数量换算后'}{trial && ' · 使用已保存费率'}</span>
      <Tooltip content="按月内观测日复利计算，缺少日收益时对应汇总留空。收益差为回测减实盘，单位为百分点（pp）。" arrow>
        <button type="button" aria-label="收益日历计算口径" className="grid size-6 place-items-center rounded hover:bg-fill"><CircleHelp size={14} /></button>
      </Tooltip>
    </div>
    <div className="grid grid-cols-7 py-2 text-center text-ink-3">{[...'一二三四五六日'].map(day => <span key={day}>{day}</span>)}</div>
    <ContentSwap identity={month} animateHeight={false}>
      <div className="grid grid-cols-7 gap-px border-y border-line bg-line" onMouseLeave={() => setHover(null)}>
        {grid.map(day => {
          const cell = 'h-[clamp(3rem,7.5dvh,4.5rem)] bg-dialog'
          if (!day.startsWith(month)) return <div key={day} className={cell} />
          const values = daily.get(day)
          const value = values?.[metric] ?? null
          const closed = !values && data.calendar.closed_ranges.some(range => range.start <= day && day <= range.end)
          const empty = closed || day > today
          const text = empty ? '' : returnText(value, '')
          const status = closed ? '休市' : day > today ? '' : day < first || day > last ? '超出观测范围' : value == null ? '暂无有效收益' : text + unit
          const tint = value ? `color-mix(in srgb, currentColor ${4 + 12 * Math.abs(value) / peak}%, transparent)` : undefined
          return <div key={day} className={cell}>
            <button type="button" disabled={empty} title={status} aria-label={`${day} ${status}`} aria-pressed={pinned === day}
              onMouseEnter={() => setHover(day)} onFocus={() => setHover(day)} onBlur={() => setHover(null)}
              onClick={() => setPinned(pinned === day ? null : day)}
              style={{ backgroundColor: tint }}
              className={`flex size-full flex-col items-center justify-center gap-1 rounded-sm focus-visible:outline-accent enabled:hover:ring-1 enabled:hover:ring-inset enabled:hover:ring-accent ${returnColor(value)} ${pinned === day ? 'ring-2 ring-inset ring-accent' : ''}`}>
              <span className={day === today ? 'font-semibold text-accent' : empty ? 'text-ink-3' : 'text-ink-2'}>{Number(day.slice(-2))}</span>
              <span className="min-h-4 text-[clamp(10px,2.65vw,14px)] font-semibold leading-4">{text}{!empty && value != null && <span className="hidden sm:inline">{unit}</span>}</span>
            </button>
          </div>
        })}
      </div>
    </ContentSwap>
    <div className="flex min-h-10 flex-wrap items-center gap-x-4 pt-2">
      <span>{selected ?? '—'}</span>
      <Readings values={(selected ? daily.get(selected) : null) ?? returns(null, null)} />
    </div>
  </div>
}
