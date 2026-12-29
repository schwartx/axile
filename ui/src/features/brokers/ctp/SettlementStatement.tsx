import { ChevronDown, ChevronLeft, ChevronRight, CircleHelp } from 'lucide-react'
import { useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from 'react'

import { DatePicker } from '@/components/ui/DatePicker'
import { formatDay, parseDay } from '@/components/ui/datePickerModel'
import { Segmented } from '@/components/ui/Segmented'
import { Tooltip } from '@/components/ui/Tooltip'
import { getPreviousTradingDay, getSettlementStatement, getStatementDays, removeStatement, type SettlementDocument } from '@/features/brokers/ctp/accountToolsApi'
import { settlementDetails, settlementOverview, type DetailTable } from '@/features/brokers/ctp/settlementDetails'
import type { AccountToolProps } from '@/features/tools/ToolsButton'
import { formatMoney } from '@/lib/derive'
import { StatementRange } from '@/features/brokers/ctp/StatementRange'

export function SettlementStatement({ accountId, open }: AccountToolProps) {
  const batchId = useId()
  const dateHintId = useId()
  const today = formatDay(Date.now() + 8 * 3600000)
  const [local, setLocal] = useState<string[]>([])
  const [batch, setBatch] = useState(false)
  const [confirm, setConfirm] = useState(false)
  const [cached, setCached] = useState(false)
  const [day, setDay] = useState('')
  const [previousDay, setPreviousDay] = useState('')
  const [documents, setDocuments] = useState<SettlementDocument[] | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const request = useRef<AbortController | null>(null)
  const submitButton = useRef<HTMLButtonElement>(null)
  useEffect(() => () => request.current?.abort(), [])

  useEffect(() => {
    if (!open) {
      setConfirm(false)
      return
    }
    const controller = new AbortController()
    void getStatementDays(accountId, controller.signal).then(result => setLocal(result.local))
      .catch(cause => { if (!controller.signal.aborted) setError(cause.message) })
    void getPreviousTradingDay(today, controller.signal)
      .then(date => setPreviousDay(date ?? ''))
      .catch(() => { if (!controller.signal.aborted) setPreviousDay('') })
    return () => controller.abort()
  }, [today, accountId, open])

  async function query(refresh = false, selected = day) {
    if (busy || request.current) return
    const day = selected
    if (day && parseDay(day) == null) {
      setError('请输入有效的交易日，格式为 YYYY-MM-DD。')
      return
    }
    if (day > today) {
      setError('交易日不能晚于今天。')
      return
    }
    const controller = new AbortController()
    request.current = controller
    // 交易日输入框即将禁用，键盘提交时把焦点移到查询按钮；点击其他入口则保留原焦点。
    if (document.activeElement instanceof HTMLInputElement) submitButton.current?.focus()
    if (!local.includes(day)) setDocuments(null)
    setError('')
    setBusy(true)
    setConfirm(false)
    try {
      const result = await getSettlementStatement(accountId, day, controller.signal, refresh)
      if (!controller.signal.aborted) {
        setDay(day)
        setDocuments(result.documents)
        setCached(!!result.local)
        const doc = result.documents[0]
        if (doc?.downloaded_at_us) {
          const saved = doc.trading_day.replace(/^(\d{4})(\d{2})(\d{2})$/, '$1-$2-$3')
          setLocal(prev => [...new Set([saved, ...prev])].sort().reverse())
        }
      }
    } catch (cause) {
      if (!controller.signal.aborted) setError(cause instanceof Error ? cause.message : '结算单查询失败')
    } finally {
      request.current = null
      if (!controller.signal.aborted) setBusy(false)
    }
  }

  const dates = useMemo(() => local.toSorted(), [local])
  const earlier = day ? dates.findLast(d => d < day) : dates.at(-1)
  const later = day && dates.find(d => d > day)
  const stepStyle = "grid size-7 place-items-center rounded-md hover:bg-fill disabled:pointer-events-none disabled:opacity-30"
  const version = documents?.[0]?.downloaded_at_us
  async function remove(version: number) {
    setBusy(true)
    try {
      await removeStatement(accountId, day, version)
      setLocal(prev => prev.filter(d => d !== day))
      setDocuments(null)
      setError('')
    } catch (cause) { setError(cause instanceof Error ? cause.message : '清除失败') }
    finally { setBusy(false); setConfirm(false) }
  }

  return <>
    <form onSubmit={event => { event.preventDefault(); void query() }} className="ml-auto flex w-fit flex-wrap items-center gap-2 text-sm">
      <span className="text-ink-2">交易日</span>
      <button type="button" aria-label="上一份本地结算单" disabled={busy || !earlier} className={stepStyle}
        onClick={() => void query(false, earlier)}><ChevronLeft size={16} /></button>
      <DatePicker ariaLabel="交易日" markedDays={local} describedBy={dateHintId} value={day} max={today} disabled={busy} className="flex-[1_1_8.5rem]"
        shortcut={{ label: '上一交易日', day: previousDay }}
        onChange={value => { setDay(value); setConfirm(false); setDocuments(null); setError('') }} />
      <button type="button" aria-label="下一份本地结算单" disabled={busy || !later} className={stepStyle}
        onClick={() => void query(false, later)}><ChevronRight size={16} /></button>
      <button type="submit" ref={submitButton} aria-disabled={busy}
        className="cursor-pointer rounded-md border border-line px-2.5 py-1 hover:bg-fill aria-disabled:cursor-not-allowed aria-disabled:opacity-45">
        {busy ? '查询中…' : '查询结算单'}
      </button>
      <span id={dateHintId} className="order-first text-xs text-ink-2 max-sm:order-last max-sm:w-full">留空查询柜台最近一份</span>
    </form>
    <div className="mt-2 flex flex-wrap items-center justify-end gap-3 text-xs text-ink-2">
      <span>本地 {local.length} 天 · 日历加粗日期已下载</span>
      {local.length > 0 && <button type="button" aria-disabled={busy} className="text-accent aria-disabled:opacity-45" onClick={() => void query(false, local[0])}>本地最近一份</button>}
      <button type="button" aria-expanded={batch} aria-controls={batchId} onClick={() => setBatch(!batch)}
        className="inline-flex min-h-6 cursor-pointer items-center gap-1 rounded-sm text-accent outline-none hover:underline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent">
        批量下载
        <ChevronDown aria-hidden size={14} className={`transition-transform duration-200 motion-reduce:transition-none ${batch ? 'rotate-180' : ''}`} />
      </button>
      {local.includes(day) && <>
        <button type="button" aria-disabled={busy} className="aria-disabled:opacity-45" onClick={() => void query(true)}>重新下载</button>
        {version != null && <button type="button" data-tool-cancel={confirm ? '' : undefined} disabled={busy} onClick={() => setConfirm(!confirm)}>{confirm ? '取消清除' : '清除原文'}</button>}
      </>}
    </div>
    {confirm && version != null && <p className="mt-2 text-xs text-warn">同一 CTP 账号共用的 {day} 原文将被清除，已采用的流水和绩效修正保留。
      <button type="button" className="ml-2 underline" disabled={busy} onClick={() => void remove(version)}>确认清除</button></p>}
    {open && <div id={batchId} inert={!batch}
      className={`grid transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${batch ? 'grid-rows-[1fr]' : 'grid-rows-[0fr]'}`}>
      <div className="min-h-0 overflow-hidden">
        <div className="mt-2 border-t border-line">
          <StatementRange accountId={accountId} onLocal={setLocal} expanded={batch} />
        </div>
      </div>
    </div>}
    {error && <p role="alert" className="mt-3 break-words text-sm text-warn">{error}</p>}
    {documents?.length === 0 && <p role="status" className="mt-3 text-sm text-ink-2">柜台未返回结算单。</p>}
    {documents?.map((document, index) => (
      <section key={`${document.currency}-${index}`} className="tool-enter mt-3 w-[min(54rem,100vw-3rem)] max-w-full text-xs tabular-nums">
        <h3 className="text-sm font-medium">{document.trading_day.replace(/^(\d{4})(\d{2})(\d{2})$/, '$1-$2-$3')}{document.currency && ` · ${document.currency === 'CNY' ? '人民币' : document.currency}`} · {cached ? '本地' : document.downloaded_at_us ? '已下载' : '未归档'}</h3>
        <SettlementDetails key={`${document.trading_day}-${document.settlement_id}`} content={document.content} />
        <details className="mt-2"><summary className="cursor-pointer text-ink-2">查看原文</summary>
          <pre className="mt-2 overflow-auto">{document.content}</pre></details>
      </section>
    ))}
  </>
}

const groups = [
  ['结存与出入金', /结存|出入金|权益|市值/],
  ['盈亏与费用', /盈亏|手续费|权利金/],
  ['保证金与其他', /.*/],
] as const

function pnlTone(value: number) {
  return value > 0 ? 'text-up' : value < 0 ? 'text-down' : 'text-ink-2'
}

function SettlementDetails({ content }: { content: string }) {
  const { funds, tables } = useMemo(() => settlementDetails(content), [content])
  const [showAll, setShowAll] = useState(false)
  const overview = settlementOverview(funds)
  const details = [...funds].filter(([name]) => !overview.some(item => item.label === name))
  const zeros = details.filter(([, value]) => value === 0).length
  const visible = details.filter(([, value]) => showAll || value !== 0)
  if (!funds.size && !tables.length) return <p className="mt-2 text-ink-2">未能识别该结算单的格式。</p>
  return <>
    {funds.size > 0 && <>
      <dl className="sticky -top-3 z-10 grid grid-cols-2 gap-3 border-b border-line bg-popover py-3 sm:grid-cols-4">
        {overview.map(({ label, value, derived }) => (
          <div key={label}>
            <dt className="flex items-center gap-1 text-ink-2">{label}
              {derived && <Tooltip content="按期末结存减期初结存、再减净出入金计算，已含手续费。">
                <button type="button" aria-label="当日盈亏计算方式" className="cursor-help"><CircleHelp size={13} /></button>
              </Tooltip>}
            </dt>
            <dd className={`mt-1 text-base font-semibold sm:text-xl ${label === '当日盈亏' && value != null ? pnlTone(value) : ''}`}>
              {value == null ? '—' : formatMoney(value, 2) + (label === '风险度' ? '%' : '')}
            </dd>
            {label === '风险度' && value != null && <div className="mt-1 h-1 max-w-32 overflow-hidden rounded-full bg-fill">
              <div className="h-full rounded-full bg-accent" style={{ width: `${Math.min(100, Math.max(0, value))}%` }} />
            </div>}
          </div>
        ))}
      </dl>
      <div className="mt-3 flex items-center justify-between">
        <h4 className="text-sm font-medium">资金明细</h4>
        {zeros > 0 && <button type="button" aria-expanded={showAll} onClick={() => setShowAll(!showAll)}
          className="cursor-pointer text-ink-2 hover:text-ink-1">{showAll ? '隐藏零值' : `显示全部（含 ${zeros} 项零值）`}</button>}
      </div>
      <div className="mt-2 grid gap-3 sm:grid-cols-3 sm:gap-6">
        {groups.map(([title]) => {
          const rows = visible.filter(([name]) => groups.find(([, pattern]) => pattern.test(name))?.[0] === title)
          return rows.length > 0 && <div key={title}>
            <h5 className="mb-1 font-medium text-ink-1">{title}</h5>
            <dl>{rows.map(([name, value]) => (
              <div key={name} className="flex flex-wrap justify-between gap-x-1 py-1">
                <dt className="text-ink-2">{name}</dt>
                <dd className={name.includes('盈亏') ? pnlTone(value) : name.includes('手续费') || !value ? 'text-ink-2' : ''}>{formatMoney(value, 2)}</dd>
              </div>
            ))}</dl>
          </div>
        })}
      </div>
    </>}
    {tables.length > 0 && <StatementTables tables={tables} />}
    <p className="mt-2 text-ink-3">仅展示已识别的结算项。</p>
  </>
}

const secondary = /^(投资单元|交易编码|成交序号|资金账号|投\/保)$/
const total = /^(共\s*\d+\s*条|合计|总计)/

function statementCell(column: string, text: string) {
  if (column === '买/卖' || column === '方向') {
    const tone = text === '买' ? 'bg-up/15 text-up' : text === '卖' ? 'bg-down/15 text-down' : ''
    return <span className={`rounded-chip px-1.5 py-0.5 ${tone}`}>{text}</span>
  }
  if (column === '开平' && text) {
    const tone = /^开仓?$/.test(text) ? 'text-position-increase bg-position-increase/10'
      : /^平[仓今昨]?$/.test(text) ? 'text-position-reduce bg-position-reduce/10' : 'bg-fill text-ink-2'
    return <span className={'rounded-chip px-1.5 py-0.5 ' + tone}>{text}</span>
  }
  if (column === '合约') return <strong className="font-semibold">{text}</strong>
  if (column === '品种') return <span className="text-ink-2">{text}</span>
  if (/盈亏|手续费|金额|成交额|权利金|保证金/.test(column) && /^[+-]?[\d,]+(\.\d+)?$/.test(text)) {
    const value = Number(text.replaceAll(',', ''))
    return <span className={column.includes('盈亏') ? pnlTone(value) : column.includes('手续费') ? 'text-ink-2' : ''}>{formatMoney(value, 2)}</span>
  }
  return text
}

type Sort = { column: number; reverse: boolean }
const fixedColumns = new Set(['成交日期', '交易所', '投资单元', '交易编码', '品种', '合约', '买/卖'])
const numericOrder = new Intl.Collator('zh-CN', { numeric: true })

function orderedRows(rows: string[][], sort?: Sort) {
  if (!sort) return rows
  const items = rows.filter(row => !total.test(row[0])).map(row => {
    const text = row[sort.column]?.trim() ?? ''
    const value = Number(text.replaceAll(',', '').replace(/%$/, ''))
    return { row, text, missing: !text || /^[-—–]+$/.test(text), value }
  })
  items.sort((a, b) => {
    if (a.missing || b.missing) return Number(a.missing) - Number(b.missing)
    const delta = Math.max(Math.abs(a.value), Math.abs(b.value)) <= Number.MAX_SAFE_INTEGER
      ? a.value - b.value : numericOrder.compare(a.text, b.text)
    return sort.reverse ? -delta : delta
  })
  let i = 0
  return rows.map(row => total.test(row[0]) ? row : items[i++].row)
}

function StatementTables({ tables }: { tables: DetailTable[] }) {
  const panelId = useId()
  const [index, setIndex] = useState('0')
  const [expanded, setExpanded] = useState(false)
  const options = tables.map(({ title, rows }, i) => ({
    value: String(i), label: title || `明细 ${i + 1}`,
    badge: <span className="text-ink-2">{rows.filter(row => !total.test(row[0])).length}</span>,
  }))
  const { columns, rows } = tables[Number(index)]
  const [sorts, setSorts] = useState<Record<string, Sort | undefined>>({})
  const sort = sorts[index]
  const ordered = useMemo(() => orderedRows(rows, sort), [rows, sort])
  const keys = useMemo(() => new Map(rows.map((row, i) => [row, i])), [rows])
  const body = useRef<HTMLTableSectionElement>(null)
  const offsets = useRef(new Map<Element, number>())
  function sortColumn(column: number) {
    const descending = /价|额|盈亏|费|权利金|保证金|手数|数量|量|持仓|时间|日期|交易日|利息|市值|余额|汇率/.test(columns[column])
    const active = sort?.column === column
    if (body.current && !matchMedia('(prefers-reduced-motion: reduce)').matches) {
      for (const row of body.current.rows) offsets.current.set(row, row.getBoundingClientRect().top)
    }
    const next = active && sort.reverse !== descending ? undefined : { column, reverse: active ? !descending : descending }
    setSorts({ ...sorts, [index]: next })
  }
  useLayoutEffect(() => {
    offsets.current.forEach((top, row) => {
      row.getAnimations().forEach(a => a.cancel())
      const dy = top - row.getBoundingClientRect().top
      if (dy) row.animate([{ transform: 'translateY(' + dy + 'px)' }, { transform: 'none' }], { duration: 190, easing: 'ease-out' })
    })
    offsets.current.clear()
  }, [sort])
  const visible = columns.map((label, i) => ({ label, i })).filter(({ label }) => expanded || !secondary.test(label))
  return <div className="mt-3 border-t border-line pt-2">
    <div className="flex flex-wrap items-center justify-between gap-2">
      <div className="overflow-x-auto whitespace-nowrap">
        <Segmented size="sm" highlight="accent" ariaLabel="结算明细" options={options} value={index} onChange={setIndex} panelId={panelId} />
      </div>
      {columns.some(label => secondary.test(label)) && <button type="button" className="cursor-pointer text-ink-2 hover:text-ink-1"
        aria-expanded={expanded} onClick={() => {
          if (expanded && sort && secondary.test(columns[sort.column])) setSorts({ ...sorts, [index]: undefined })
          setExpanded(!expanded)
        }}>{expanded ? '精简列' : '全部列'}</button>}
    </div>
    <div key={index} role="tabpanel" id={panelId} aria-labelledby={`${panelId}-${index}`} className="mt-2 max-h-[42dvh] overflow-auto">
      <table className="w-full whitespace-nowrap text-right text-xs">
        <thead className="sticky top-0 z-1 bg-popover text-ink-2"><tr>
          {visible.map(({ label, i }) => {
            const active = sort?.column === i
            return <th key={i} scope="col" className="px-1.5 py-1.5 font-normal"
              aria-sort={active ? sort.reverse ? 'descending' : 'ascending' : undefined}>
              {fixedColumns.has(label) ? label : <button type="button" onClick={() => sortColumn(i)}
                className={active ? 'text-accent' : 'hover:text-ink-1'}>
                {label} <span aria-hidden>{active ? sort.reverse ? '↓' : '↑' : '↕'}</span>
              </button>}
            </th>
          })}
        </tr></thead>
        <tbody ref={body}>
          {ordered.map(row => {
            const summary = total.test(row[0])
            return <tr key={keys.get(row)} className={`border-t border-line ${summary ? 'bg-fill font-semibold' : 'hover:bg-fill'}`}>
              {visible.map(({ label, i }, j) => <td key={i} className="px-1.5 py-2">
                {summary && !j ? row[0] : statementCell(label, row[i] ?? '')}
              </td>)}
            </tr>
          })}
        </tbody>
      </table>
    </div>
  </div>
}
