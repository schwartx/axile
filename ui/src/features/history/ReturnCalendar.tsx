import { displayCurrencyUnit } from '@/lib/format'
import { amountPoints, signedAmount, type PerformanceUnit } from '@/features/history/performanceAmounts'
import { CalendarRange, ChevronLeft, ChevronRight, CircleHelp } from 'lucide-react'
import { useCallback, useMemo, useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { ContentSwap } from '@/components/ui/ContentSwap'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { Segmented } from '@/components/ui/Segmented'
import { Tooltip } from '@/components/ui/Tooltip'
import { monthDays, moveMonth } from '@/components/ui/datePickerModel'
import { amount, shanghaiDay } from '@/features/history/costs'
import { returnColor, returnText } from '@/features/history/performance'
import { performanceEntry, readChart } from '@/features/history/performanceCache'
import type { BacktestMode } from '@/features/history/viewState'
import type { AnalysisDisplay } from '@/lib/api/performance'
import { useRead } from '@/lib/hooks/useRead'
import type { AccountPerformance } from '@/types/api'

type Metric = 'account' | 'backtest' | 'gap'
type Returns = Record<Metric, number | null>
type Display = { unit: PerformanceUnit; currency?: string | null }
type Reading = Record<PerformanceUnit, Returns>
type Props = Display & { accountId: number; snapshot: AnalysisDisplay; mode: BacktestMode; trial: boolean }
type CalendarUnit = PerformanceUnit | 'equity'
const calendarUnits: { value: CalendarUnit; label: string }[] = [
  { value: 'rate', label: '收益率' }, { value: 'amount', label: '盈亏' }, { value: 'equity', label: '权益' },
]
const equityAmount = new Intl.NumberFormat('zh-CN', { minimumFractionDigits: 2, maximumFractionDigits: 2 })
const compactEquity = new Intl.NumberFormat('zh-CN', { notation: 'compact', maximumSignificantDigits: 3 })
const compactAmount = new Intl.NumberFormat('zh-CN', { notation: 'compact', maximumSignificantDigits: 3, signDisplay: 'exceptZero' })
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

function total(days: Returns[], key: 'account' | 'backtest') {
  if (!days.length || days.some(day => day[key] == null)) return null
  return days.reduce((sum, day) => sum + day[key]!, 0)
}

function Readings({ values, currency }: { values?: Reading } & Pick<Display, 'currency'>) {
  return <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1 sm:gap-x-5">
    {metrics.map(({ value, label }) => {
      const rate = returnText(values?.rate[value], value === 'gap' ? 'pp' : '%')
      const pnl = values?.amount[value]
      const money = pnl == null ? '—' : signedAmount(pnl) + ' ' + displayCurrencyUnit(currency)
      return <span key={value} className="inline-flex items-baseline gap-1 whitespace-nowrap">
        {label}<b className={`text-sm font-semibold sm:text-base ${value === 'account' ? returnColor(pnl) : 'text-ink-1'}`}>
          {money}
        </b>
        <span>{rate}</span>
      </span>
    })}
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

function CalendarData({ accountId, snapshot, mode, trial, ...display }: Props) {
  const { version } = snapshot
  const cached = snapshot.range === 'all' ? snapshot : performanceEntry(accountId, 'all').state.displayed
  const current = cached?.version === version ? cached : null
  const query = useRead(useCallback((signal: AbortSignal) => readChart(accountId, version, 'all', signal), [accountId, version]), {
    queryKey: `calendar:${accountId}:${version}`, enabled: !current,
  })
  const data = (current ?? query.data)?.result
  if (!data) return <div className="p-5 text-sm text-ink-2">
    {query.error ? <ErrorNotice intent="read" title="收益日历读取失败" error={query.error} onRetry={query.refresh} /> : '正在读取收益日历…'}
  </div>
  if (!data.points.length) return <p className="p-5 text-sm text-ink-2">暂无绩效观测</p>
  return <CalendarMonth {...display} data={data} mode={mode} trial={trial} />
}

function CalendarMonth({ data, mode, trial, unit: initialUnit, currency }: Display & { data: AccountPerformance; mode: BacktestMode; trial: boolean }) {
  const today = shanghaiDay(new Date().toISOString())
  const first = data.points[0].date.slice(0, 10)
  const last = data.points.at(-1)!.date.slice(0, 10)
  const through = last > today ? last : today
  const [month, setMonth] = useState(() => last.slice(0, 7))
  const [unit, setUnit] = useState<CalendarUnit>(initialUnit)
  const [metric, setMetric] = useState<Metric>('account')
  const [pinned, setPinned] = useState<string | null>(null)
  const [hover, setHover] = useState<string | null>(null)
  const daily = useMemo(() => {
    const map = new Map<string, Reading & { equity: Returns }>()
    const amounts = amountPoints(data)
    const base = data.points[0].account_equity
    const cumulative = mode === 'target' ? 'target_portfolio_return' : 'portfolio_return'
    const key = mode === 'target' ? 'target_portfolio_daily_return' : 'portfolio_daily_return'
    data.points.forEach((p, i) => {
      const pnl = amounts[i][cumulative]
      // 带时刻的起始基准不参与日收益统计。
      if (p.date.length === 10) map.set(p.date, {
        equity: returns(p.account_equity ?? null, base == null || pnl == null ? null : base + pnl),
        rate: returns(p.account_daily_return, p[key] ?? null),
        amount: returns(amounts[i].account_daily_return, amounts[i][key] ?? null),
      })
    })
    return map
  }, [data, mode])
  const grid = monthDays(month)
  const dates = grid.filter(day => day.startsWith(month))
  const observed = dates.filter(day => daily.has(day))
  const days = observed.map(day => daily.get(day)!)
  const rates = days.map(day => day.rate)
  const amounts = days.map(day => day.amount)
  const summary = {
    rate: returns(compound(rates, 'account'), compound(rates, 'backtest')),
    amount: returns(total(amounts, 'account'), total(amounts, 'backtest')),
  }
  const selected = pinned ?? hover ?? observed.at(-1)
  const selectedDay = selected ? daily.get(selected) : undefined
  const balance = unit === 'equity' && metric !== 'gap'
  const formatter = balance ? compactEquity : compactAmount
  const moneyUnit = displayCurrencyUnit(currency)
  const suffix = unit !== 'rate' ? moneyUnit : metric === 'gap' ? 'pp' : '%'
  const colorUnit = balance ? 'amount' : unit
  const peak = Math.max(...days.map(day => Math.abs(day[colorUnit][metric] ?? 0)))
  const changeMonth = (value: string) => {
    setPinned(null)
    setHover(null)
    setMonth(value.slice(0, 7))
  }
  // 到达边界时保留按钮的当前焦点。原生 disabled 会把下一次空格交给底层页面。
  const monthAction = (disabled: boolean, go: () => void) => ({
    'aria-disabled': disabled,
    tabIndex: disabled ? -1 : 0,
    onClick: disabled ? undefined : go,
  })
  const control = 'grid size-8 place-items-center rounded-lg hover:bg-fill aria-disabled:opacity-35 focus-visible:outline-accent'
  return <div className="px-2 py-3 text-xs text-ink-2 tabular-nums sm:px-5">
    <div className="flex flex-wrap items-center justify-between gap-2">
      <div className="flex items-center gap-1">
        <button type="button" className={control} aria-label="上个月" {...monthAction(month <= first.slice(0, 7), () => changeMonth(moveMonth(month + '-01', -1)))}><ChevronLeft size={16} /></button>
        <strong aria-live="polite" className="w-24 text-center text-sm font-semibold text-ink-1">{month.slice(0, 4)} 年 {Number(month.slice(5))} 月</strong>
        <button type="button" className={control} aria-label="下个月" {...monthAction(month >= through.slice(0, 7), () => changeMonth(moveMonth(month + '-01', 1)))}><ChevronRight size={16} /></button>
        <button type="button" className="h-7 rounded-md px-2 hover:bg-fill aria-disabled:opacity-50 focus-visible:outline-accent" {...monthAction(month === today.slice(0, 7), () => changeMonth(today))}>本月</button>
      </div>
      <Segmented size="sm" radio ariaLabel="日历显示单位" value={unit} options={calendarUnits} onChange={setUnit} />
      <fieldset className="flex items-center gap-2"><legend className="sr-only">日历指标</legend><Segmented size="sm" options={unit === 'equity' ? [...metrics.slice(0, 2), { value: 'gap', label: '权益差' }] : metrics} value={metric} onChange={setMetric} />
        {unit === 'rate' && <span className="sm:hidden">单位 {suffix}</span>}
      </fieldset>
    </div>
    <div className="my-3 flex flex-wrap items-center justify-between gap-2">
      <Readings currency={currency} values={summary} />
      <span>实盘盈利 {days.filter(d => (d.amount.account ?? 0) > 0).length} 天　亏损 {days.filter(d => (d.amount.account ?? 0) < 0).length} 天</span>
    </div>
    <div className="flex flex-wrap items-center gap-x-2 text-ink-3">
      <span>{observed.length ? `观测 ${observed[0].slice(5)} 至 ${observed.at(-1)!.slice(5)} · ${days.length} 天` : '本月暂无观测'}</span>
      {moneyUnit && <span>金额单位 {moneyUnit}</span>}
      <span>回测 · {mode === 'target' ? '目标权重' : '数量换算后'}{trial && ' · 使用已保存费率'}</span>
      <Tooltip content="月收益率按日复利，月盈亏按日加总，缺少数据时对应汇总留空。实盘和回测权益按当日盈亏着色。实盘盈亏为权益变化减净入金，回测金额按全历史期初权益折算。回测权益为期初权益加回测累计盈亏，不含实盘出入金。收益差和权益差均为回测减实盘。" arrow>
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
          const value = values?.[unit][metric] ?? null
          const closed = !values && data.calendar.closed_ranges.some(range => range.start <= day && day <= range.end)
          const empty = closed || day > through
          const text = empty ? '' : value == null ? '—' : unit === 'rate' ? returnText(value, '')
            : balance ? equityAmount.format(value) : signedAmount(value)
          const status = closed ? '休市' : day > through ? '' : day < first || day > last ? '超出观测范围' : value == null ? '暂无有效数据' : text + suffix
          const compact = unit !== 'rate' && value != null && !empty && text.length > 6
          const change = values?.[colorUnit][metric]
          const tint = change ? `color-mix(in srgb, currentColor ${4 + 12 * Math.abs(change) / peak}%, transparent)` : undefined
          return <div key={day} className={cell}>
            <button type="button" disabled={empty} title={status} aria-label={`${day} ${status}`} aria-pressed={pinned === day}
              onMouseEnter={() => setHover(day)} onFocus={() => setHover(day)} onBlur={() => setHover(null)}
              onClick={() => setPinned(pinned === day ? null : day)}
              style={{ backgroundColor: tint }}
              className={`flex size-full flex-col items-center justify-center gap-1 rounded-sm focus-visible:outline-accent enabled:hover:ring-1 enabled:hover:ring-inset enabled:hover:ring-accent ${returnColor(change)} ${pinned === day ? 'ring-2 ring-inset ring-accent' : ''}`}>
              <span className={day === today ? 'font-semibold text-accent' : empty ? 'text-ink-3' : 'text-ink-2'}>{Number(day.slice(-2))}</span>
              <span className="min-h-4 max-w-full truncate text-[clamp(10px,2.65vw,14px)] font-semibold leading-4">
                {compact ? <><span className="sm:hidden">{formatter.format(value)}</span><span className="hidden sm:inline">{text.length > 11 ? formatter.format(value) : text}</span></> : text}
                {unit === 'rate' && !empty && value != null && <span className="hidden sm:inline">{suffix}</span>}
              </span>
            </button>
          </div>
        })}
      </div>
    </ContentSwap>
    <div className="overflow-x-auto pt-2">
      <div className="flex w-max items-baseline gap-4 whitespace-nowrap">
        <span>{selected ?? '—'}</span>
        <span>日末权益 <b className="text-sm font-semibold text-ink-1">
          {selectedDay?.equity.account == null ? '—' : `${amount(selectedDay.equity.account)} ${moneyUnit}`}
        </b></span>
      </div>
      <div className="mt-1 w-max">
        <Readings currency={currency} values={selectedDay} />
      </div>
    </div>
  </div>
}
