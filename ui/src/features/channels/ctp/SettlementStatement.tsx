import { ChevronDown, ChevronLeft, ChevronRight, CircleHelp } from 'lucide-react'
import { useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from 'react'

import { DatePicker } from '@/components/ui/DatePicker'
import { formatDay, parseDay } from '@/components/ui/datePickerModel'
import { Segmented } from '@/components/ui/Segmented'
import { Tooltip } from '@/components/ui/Tooltip'
import { getPreviousTradingDay, getSettlementStatement, getStatementDays, removeStatement, type SettlementDocument } from '@/features/channels/ctp/accountToolsApi'
import { nextStatementSort, settlementDetails, settlementOverview, statementOrder, statementTotal, type DetailTable, type StatementSort } from '@/features/channels/ctp/settlementDetails'
import { animateStatementSort } from '@/features/channels/ctp/statementSortMotion'
import type { AccountToolProps } from '@/features/tools/ToolsButton'
import { formatMoney } from '@/lib/derive'
import { StatementRange } from './StatementRange'

const stepButton = 'grid size-8 shrink-0 cursor-pointer place-items-center rounded-md text-ink-2 hover:bg-fill hover:text-ink-1 focus-visible:outline-accent disabled:cursor-default disabled:opacity-30 disabled:hover:bg-transparent motion-safe:transition-colors'

function statementDay(doc: SettlementDocument) {
  return doc.trading_day.replace(/^(\d{4})(\d{2})(\d{2})$/, '$1-$2-$3')
}

export function SettlementStatement({ accountId, open }: AccountToolProps) {
  const batchId = useId()
  const today = formatDay(Date.now() + 8 * 3600000)
  const [local, setLocal] = useState<string[]>([])
  const [batch, setBatch] = useState(false)
  const [confirm, setConfirm] = useState(false)
  const [day, setDay] = useState('')
  const [previousDay, setPreviousDay] = useState('')
  const [documents, setDocuments] = useState<SettlementDocument[] | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const request = useRef<AbortController | null>(null)
  useEffect(() => () => request.current?.abort(), [])

  useEffect(() => {
    const controller = new AbortController()
    if (!open) return
    void getStatementDays(accountId, controller.signal).then(result => setLocal(result.local))
      .catch(cause => { if (!controller.signal.aborted) setError(cause.message) })
    void getPreviousTradingDay(today, controller.signal)
      .then(date => setPreviousDay(date ?? ''))
      .catch(() => { if (!controller.signal.aborted) setPreviousDay('') })
    return () => controller.abort()
  }, [today, accountId, open])

  const days = useMemo(() => [...local].sort().reverse(), [local])
  const valid = parseDay(day) != null
  const previous = !day ? days[0] : valid ? days.find(date => date < day) : undefined
  const next = valid ? days.findLast(date => date > day) : undefined

  async function query(refresh = false, selected = day) {
    const day = selected
    if (request.current) return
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
    // 切换期间保留上一份及其日期，避免工具窗先缩回再展开。
    setError('')
    setBusy(true)
    setConfirm(false)
    try {
      const result = await getSettlementStatement(accountId, day, controller.signal, refresh)
      if (!controller.signal.aborted) {
        const doc = result.documents[0]
        setDay(doc ? statementDay(doc) : day)
        setDocuments(result.documents)
        if (doc?.downloaded_at_us) {
          const saved = statementDay(doc)
          setLocal(prev => [...new Set([saved, ...prev])])
        }
      }
    } catch (cause) {
      if (!controller.signal.aborted) setError(cause instanceof Error ? cause.message : '结算单查询失败')
    } finally {
      request.current = null
      if (!controller.signal.aborted) setBusy(false)
    }
  }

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
    <form onSubmit={event => { event.preventDefault(); void query() }}
      className={`ml-auto flex max-w-full flex-row-reverse flex-wrap items-center justify-between gap-x-5 gap-y-1 text-sm ${documents?.length ? 'w-full' : 'w-fit'}`}>
      <div className="flex max-w-full flex-wrap items-center justify-end gap-2">
        <span className="flex items-center gap-1 text-ink-2">交易日
          <Tooltip arrow content="日期留空时查询柜台最近一份。左右箭头切换本地结算单，日历中加粗的日期已下载。">
            <button type="button" aria-label="交易日查询说明" className="grid size-5 cursor-help place-items-center text-ink-3 hover:text-ink-1"><CircleHelp size={14} /></button>
          </Tooltip>
        </span>
        <div className="flex min-w-0 items-center gap-1">
          <button type="button" className={stepButton} aria-label="上一份本地结算单" title={previous ? `上一份 · ${previous}` : '没有更早的本地结算单'}
            disabled={busy || !previous} onClick={() => void query(false, previous)}>
            <ChevronLeft size={17} aria-hidden />
          </button>
          <DatePicker ariaLabel="交易日" markedDays={local} value={day} max={today} disabled={busy} className="h-8 w-40"
            shortcut={{ label: '上一交易日', day: previousDay }}
            onChange={value => { setDay(value); setConfirm(false); setDocuments(null); setError('') }} />
          <button type="button" className={stepButton} aria-label="下一份本地结算单" title={next ? `下一份 · ${next}` : '没有更新的本地结算单'}
            disabled={busy || !next} onClick={() => void query(false, next)}>
            <ChevronRight size={17} aria-hidden />
          </button>
        </div>
        <button type="submit" disabled={busy}
          className="h-8 min-w-24 cursor-pointer rounded-md border border-line px-2.5 hover:bg-fill disabled:cursor-not-allowed disabled:opacity-45">
          {busy ? '查询中…' : '查询结算单'}
        </button>
      </div>
      <div className="flex flex-wrap items-center gap-3 text-xs text-ink-2">
        <span>本地 {days.length} 天</span>
        {days.length > 0 && <button type="button" disabled={busy} className="min-h-8 cursor-pointer text-accent disabled:opacity-45" onClick={() => void query(false, days[0])}>本地最近一份</button>}
        <button type="button" aria-expanded={batch} aria-controls={batchId} onClick={() => setBatch(!batch)}
          className="inline-flex min-h-8 cursor-pointer items-center gap-1 rounded-sm text-accent outline-none hover:underline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent">
          批量下载
          <ChevronDown aria-hidden size={14} className={`transition-transform duration-200 motion-reduce:transition-none ${batch ? 'rotate-180' : ''}`} />
        </button>
        {local.includes(day) && <>
          <button type="button" disabled={busy} className="min-h-8 cursor-pointer hover:text-ink-1" onClick={() => void query(true)}>重新下载</button>
          {version != null && <button type="button" disabled={busy} className="min-h-8 cursor-pointer hover:text-ink-1" onClick={() => setConfirm(!confirm)}>{confirm ? '取消清除' : '清除原文'}</button>}
        </>}
      </div>
    </form>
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
      <section key={`${document.trading_day}-${document.settlement_id}-${document.currency}-${index}`} className="tool-enter mt-3 w-[min(54rem,100vw-3rem)] max-w-full text-xs tabular-nums">
        {(documents.length > 1 || (document.currency && document.currency !== 'CNY')) && (
          <h3 className="text-sm font-medium">{statementDay(document)} · {document.currency || `结算单 ${index + 1}`}</h3>
        )}
        <SettlementDetails content={document.content} />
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
const unsortable = new Set(['成交日期', '交易所', '投资单元', '交易编码', '品种', '合约', '买/卖'])

function SortArrow({ descending }: { descending?: boolean }) {
  const arrow = useRef<SVGSVGElement>(null)
  const previous = useRef(descending)
  useLayoutEffect(() => {
    const from = previous.current
    previous.current = descending
    // 取消排序时保留当前箭头朝向，只补回另一端。仅在反向排序时旋转。
    if (descending == null) return
    const icon = arrow.current!
    icon.style.rotate = descending ? '0deg' : '180deg'
    if (from == null || from === descending || window.matchMedia('(prefers-reduced-motion: reduce)').matches) return
    const turn = icon.animate([{ transform: 'rotate(-180deg)' }, { transform: 'rotate(0)' }],
      { duration: 200, easing: 'cubic-bezier(.32,.72,0,1)' })
    return () => turn.cancel()
  }, [descending])
  return <svg ref={arrow} aria-hidden viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.25" strokeLinecap="round" strokeLinejoin="round"
    className={`size-3 shrink-0 transition-colors duration-150 motion-reduce:transition-none ${
      descending == null ? 'text-ink-3 group-hover:text-ink-1 group-focus-visible:text-ink-1' : 'text-accent'
    }`}>
    <path d="M6 1.5v9 M2.75 7.25 6 10.5l3.25-3.25" />
    <path d="M2.75 4.75 6 1.5l3.25 3.25" className={`transition-opacity duration-150 motion-reduce:transition-none ${descending == null ? '' : 'opacity-0'}`} />
  </svg>
}

function offsetTone(text: string) {
  if (text === '开' || text === '开仓') return 'bg-position-increase/10 text-position-increase'
  if (['平', '平仓', '平今', '平昨'].includes(text)) return 'bg-position-reduce/10 text-position-reduce'
  return 'bg-fill text-ink-2'
}

function statementCell(column: string, text: string) {
  if (column === '买/卖' || column === '方向') {
    const tone = text === '买' ? 'bg-up/15 text-up' : text === '卖' ? 'bg-down/15 text-down' : ''
    return <span className={`rounded-chip px-1.5 py-0.5 ${tone}`}>{text}</span>
  }
  if (column === '开平' && text) return <span className={`rounded-chip px-1.5 py-0.5 ${offsetTone(text)}`}>{text}</span>
  if (column === '合约') return <strong className="font-semibold">{text}</strong>
  if (column === '品种') return <span className="text-ink-2">{text}</span>
  if (/盈亏|手续费|金额|成交额|权利金|保证金/.test(column) && /^[+-]?[\d,]+(\.\d+)?$/.test(text)) {
    const value = Number(text.replaceAll(',', ''))
    return <span className={column.includes('盈亏') ? pnlTone(value) : column.includes('手续费') ? 'text-ink-2' : ''}>{formatMoney(value, 2)}</span>
  }
  return text
}

function StatementTables({ tables }: { tables: DetailTable[] }) {
  const panelId = useId()
  const [index, setIndex] = useState('0')
  const [expanded, setExpanded] = useState(false)
  const [sorts, setSorts] = useState<Record<string, StatementSort | undefined>>({})
  const panel = useRef<HTMLDivElement>(null)
  const stopMotion = useRef<(() => void) | undefined>(undefined)
  useLayoutEffect(() => () => stopMotion.current?.(), [index, expanded])
  const options = tables.map(({ title, rows }, i) => ({
    value: String(i), label: title || `明细 ${i + 1}`,
    badge: <span className="text-ink-2">{rows.filter(row => !statementTotal.test(row[0])).length}</span>,
  }))
  const { columns, rows } = tables[Number(index)]
  const visible = columns.map((label, i) => ({ label, i })).filter(({ label }) => expanded || !secondary.test(label))
  const sort = sorts[index]
  const order = useMemo(() => statementOrder(rows, sort), [rows, sort])
  function toggleColumns() {
    if (expanded) {
      const retained = { ...sorts }
      for (const [key, active] of Object.entries(sorts)) {
        if (active && secondary.test(tables[Number(key)].columns[active.column])) delete retained[key]
      }
      setSorts(retained)
    }
    setExpanded(!expanded)
  }
  function sortBy(column: number) {
    stopMotion.current?.()
    const next = nextStatementSort(sort, column, columns[column])
    stopMotion.current = animateStatementSort(panel.current!, () => setSorts({ ...sorts, [index]: next }))
  }
  function renderRow(r: number, summary: boolean) {
    const row = rows[r]
    return <tr key={r} className={`border-t border-line ${summary ? 'bg-fill font-semibold' : 'hover:bg-fill'}`}>
      {visible.map(({ label, i }, j) => <td key={i} className="px-1.5 py-2">
        {summary && !j ? row[0] : statementCell(label, row[i] ?? '')}
      </td>)}
    </tr>
  }
  return <div className="mt-3 border-t border-line pt-2">
    <div className="flex flex-wrap items-center justify-between gap-2">
      <div className="overflow-x-auto whitespace-nowrap">
        <Segmented size="sm" highlight="accent" ariaLabel="结算明细" options={options} value={index} onChange={setIndex} panelId={panelId} />
      </div>
      {columns.some(label => secondary.test(label)) && <button type="button" className="cursor-pointer text-ink-2 hover:text-ink-1"
        aria-expanded={expanded} onClick={toggleColumns}>{expanded ? '精简列' : '全部列'}</button>}
    </div>
    <div ref={panel} key={index} role="tabpanel" id={panelId} aria-labelledby={`${panelId}-${index}`} className="relative mt-2 max-h-[42dvh] overflow-auto [overflow-anchor:none]">
      <table className="w-full whitespace-nowrap text-right text-xs">
        <thead className="sticky top-0 z-10 bg-popover text-ink-2"><tr>
          {visible.map(({ label, i }) => {
            if (unsortable.has(label)) return <th key={i} scope="col" className="px-1.5 py-1.5 font-normal">{label}</th>
            const descending = sort?.column === i ? sort.descending : undefined
            return <th key={i} scope="col" className="p-0 font-normal" aria-sort={descending == null ? undefined : descending ? 'descending' : 'ascending'}>
              <button type="button" onClick={() => sortBy(i)}
                className={`group flex w-full cursor-pointer items-center justify-end gap-1 px-1.5 py-1.5 transition-colors duration-150 hover:text-ink-1 focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-accent motion-reduce:transition-none ${descending == null ? '' : 'text-ink-1'}`}>
                <SortArrow descending={descending} />{label}
              </button>
            </th>
          })}
        </tr></thead>
        <tbody>{order.map(r => renderRow(r, false))}</tbody>
        <tfoot>{rows.map((row, r) => statementTotal.test(row[0]) ? renderRow(r, true) : null)}</tfoot>
      </table>
    </div>
  </div>
}
