import { Info } from 'lucide-react'
import { Fragment, useEffect, useMemo, useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { StepperNumberInput } from '@/components/ui/StepperNumberInput'
import { Segmented } from '@/components/ui/Segmented'
import { Tooltip } from '@/components/ui/Tooltip'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { StatementItems, StatementToolbar, TradeCheck } from './SettlementRepair'
import { useAccountConnection } from '@/stores/liveConnection'
import { useConnectionOperation } from '@/stores/connectionOperations'
import { useSettlementRepair } from './useSettlementRepair'
import { tradeAction } from './externalTrades'
import { shanghaiLabel, quantityText } from '@/features/history/costs'
import type { ChartSelection } from '@/features/history/chartModel'
import { getPerformanceRepairs, queryTradeCandidates, type RepairTrade, savePerformanceRepairs, type AnalysisChart, type RepairRow } from '@/lib/api/performance'

type Filter = 'missing' | 'corrected' | 'all'
type Kind = 'quote' | 'asset' | 'fee' | 'trade'
const repairTypes = [
  { value: 'quote', label: '行情' },
  { value: 'asset', label: '账户资产' },
  { value: 'fee', label: '手续费' },
  { value: 'trade', label: '成交' },
] as const
const PAGE_SIZE = 80

function availableTypes(rows: RepairRow[], external: RepairTrade[] | null) {
  return repairTypes.filter(item => item.value === 'trade' ? external !== null : item.value !== 'fee' || external !== null || rows.some(row => row.fee_key))
}

function quoteTime(time: string) {
  const fraction = time.split('.')[1]?.replace(/Z$/, '').replace(/0+$/, '')
  return shanghaiLabel(time) + (fraction ? `.${fraction}` : '')
}

function selected(row: RepairRow, selection: ChartSelection) {
  if (!selection) return true
  if (selection.kind === 'execution') return row.record_id === selection.recordId
  if (selection.kind === 'day') return shanghaiLabel(row.time).startsWith(selection.day)
  const time = Date.parse(row.time)
  return time > selection.start && time <= selection.end
}

const kindOf = (row: RepairRow): Kind => row.fee_key ? 'fee' : row.symbol === null ? 'asset' : 'quote'
const key = (row: RepairRow) => `${kindOf(row)}:${row.record_id}:${row.fee_key ?? row.symbol ?? ''}`
const missing = (row: RepairRow) => row.original === null && row.corrected === null
const invalid = (row: RepairRow, value: number) => !Number.isFinite(value) || (kindOf(row) === 'quote' && value <= 0)

function initialFilter(rows: RepairRow[], kind: Kind): Filter {
  const scope = rows.filter(row => kindOf(row) === kind)
  if (scope.some(missing)) return 'missing'
  return scope.some(row => row.corrected !== null) ? 'corrected' : 'all'
}

export function ManualQuotePanel({ chart, accountId, accountName, symbol, selection, onSaved }: {
  chart: AnalysisChart; accountId: number; accountName?: string; symbol: string | null; selection: ChartSelection; onSaved: () => void
}) {
  const [request, setRequest] = useState<AbortController | null>(null)
  const [rows, setRows] = useState<RepairRow[] | null>(null)
  const [kind, setKind] = useState<Kind>('quote')
  const [filter, setFilter] = useState<Filter>('missing')
  const [search, setSearch] = useState('')
  const [page, setPage] = useState(0)
  const [draft, setDraft] = useState<Record<string, string | null>>({})
  const [saving, setSaving] = useState(false)
  const [saved, setSaved] = useState(false)
  const [error, setError] = useState<unknown>(null)
  const [external, setExternal] = useState<RepairTrade[] | null>(null)
  const [candidates, setCandidates] = useState<RepairTrade[] | null>(null)
  const [querying, setQuerying] = useState(false)
  const [add, setAdd] = useState<string[]>([])
  const allChecked = !add.length ? false : add.length === candidates?.length ? true : 'mixed'
  const [remove, setRemove] = useState<string[]>([])
  const connection = useAccountConnection(accountId)
  const operation = useConnectionOperation(accountId)
  const ready = connection.status === 'ready' && connection.worker_alive !== false && !operation.pending
  useEffect(() => () => request?.abort(), [request])
  const repair = useSettlementRepair(accountId, chart, request, ready)
  const [regular, setRegular] = useState(false)
  const items = repair.progress.items.filter(i => i.kind === kind)
  const query = async () => {
    if (!request) return
    setError(null)
    setQuerying(true)
    setCandidates(null)
    setAdd([])
    try {
      const result = await queryTradeCandidates(accountId, chart.version, chart.range, request.signal)
      if (request.signal.aborted) return
      setCandidates(result.trades)
      setAdd(result.trades.map(t => t.key))
    } catch (cause) { if (!request.signal.aborted) setError(cause) }
    finally { if (!request.signal.aborted) setQuerying(false) }
  }
  const assets = kind === 'asset'
  const fees = kind === 'fee'
  const field = fees ? '手续费' : assets ? '资产' : '价格'
  const tabKey = `axon.performance-repair-tab:${accountId}`
  const changeKind = (value: Kind) => {
    setRegular(false)
    setKind(value)
    setFilter(initialFilter(rows ?? [], value))
    setSearch('')
    setPage(0)
    try { localStorage.setItem(tabKey, value) } catch { /* 浏览器禁用存储时仍可切换 */ }
  }
  const open = async () => {
    const controller = new AbortController()
    setRequest(controller)
    setRows(null)
    setExternal(null)
    setCandidates(null)
    setAdd([])
    setRemove([])
    setQuerying(false)
    setError(null)
    setSearch('')
    setDraft({})
    setPage(0)
    try {
      const result = await getPerformanceRepairs(accountId, chart.version, chart.range, controller.signal)
      if (controller.signal.aborted) return
      const scope = result.rows.filter(row => (!row.symbol || !symbol || row.symbol === symbol) && selected(row, selection))
      let remembered: string | null = null
      try { remembered = localStorage.getItem(tabKey) } catch { /* 使用默认选项 */ }
      const tab = availableTypes(scope, result.trades).find(item => item.value === remembered)?.value
        ?? repairTypes.find(({ value }) => scope.some(row => kindOf(row) === value && missing(row)))?.value
        ?? repairTypes.find(({ value }) => scope.some(row => kindOf(row) === value))?.value ?? 'quote'
      repair.reset(result)
      setRegular(false)
      setKind(tab)
      setFilter(initialFilter(scope, tab))
      setExternal(result.trades)
      setRows(scope)
    } catch (cause) { if (!controller.signal.aborted) setError(cause) }
  }
  const visible = useMemo(() => {
    const query = search.trim().toLowerCase()
    return (rows ?? []).filter(row => kindOf(row) === kind &&
      (filter === 'all' || (filter === 'missing' ? missing(row) : row.corrected !== null)) &&
      (!query || `${row.symbol ?? ''} ${quoteTime(row.time)}`.toLowerCase().includes(query)))
  }, [rows, kind, filter, search])
  const edits = (rows ?? []).flatMap(row => {
    const raw = draft[key(row)]
    if (raw === undefined || (raw?.trim() === '' && row.corrected === null)) return []
    const value = raw === null ? null : raw.trim() ? Number(raw) : NaN
    return value === row.corrected ? [] : [{ row, value }]
  })
  const invalidEdit = edits.find(({ row, value }) => value !== null && invalid(row, value))
  const count = edits.length + add.length + remove.length + repair.checked.length
  const canSave = !saving && !querying && !repair.busy && count > 0 && !invalidEdit
  const save = async () => {
    if (!canSave) return
    setSaving(true)
    setError(null)
    try {
      await savePerformanceRepairs(accountId, chart.version, chart.range, edits, add, remove, repair.checked, repair.preview)
      setRequest(null)
      setSaved(true)
      onSaved()
    } catch (cause) { setError(cause) }
    finally { setSaving(false) }
  }
  const close = () => { request?.abort(); setRequest(null) }
  if (saved) return <p role="status" className="text-xs text-ink-2">已保存，正在重算绩效</p>
  const filters = <Segmented<Filter> size="sm" ariaLabel="数据状态" value={filter} options={[{ value: 'missing', label: '缺失' }, { value: 'corrected', label: '已修正' }, { value: 'all', label: '全部' }]}
          onChange={value => { setFilter(value); setPage(0) }} />
  const pages = Math.ceil(visible.length / PAGE_SIZE)
  const batch = visible.slice(page * PAGE_SIZE, (page + 1) * PAGE_SIZE)
  return <>
    <button className="min-h-7 text-sm text-warn hover:underline" onClick={() => void open()}>修复</button>
    <CenteredModal open={!!request} title="修复" subtitle={accountName}
      onClose={close} closeDisabled={saving} widthClassName="w-[660px] h-[min(720px,86dvh)]" scrollBody={false}
      footer={<div className="mx-[22px] flex flex-wrap items-center justify-end gap-2 border-t border-line py-3 text-sm">
        <span className="mr-auto text-xs text-ink-2">{invalidEdit ? <span className="text-warn">{invalidEdit.row.fee_key ? '请填写有效手续费' : invalidEdit.row.symbol ? '行情须为正数' : '请填写有效资产金额'}</span> : count ? `待保存 ${count} 条` : '仅修正历史绩效，保留原始记录'}</span>
        <button disabled={saving} onClick={close} className="rounded-lg border border-line px-4 py-2 text-ink-2 hover:bg-fill">取消</button>
        <button disabled={!canSave} onClick={() => void save()} className="rounded-lg bg-neutral-solid px-4 py-2 font-semibold text-on-neutral disabled:opacity-45">{saving ? '保存中…' : '保存并重算'}</button>
      </div>}>
      {!rows && !error && <p className="py-10 text-center text-sm text-ink-2">正在读取…</p>}
      {rows && <>
      {external !== null && <StatementToolbar accountId={accountId} repair={repair} disabled={saving || querying} />}
      <div className="flex flex-wrap items-center justify-between gap-2 pb-3">
        <Segmented<Kind> ariaLabel="修复数据类型" value={kind} options={availableTypes(rows, external).map(option => {
          const n = repair.progress.items.filter(i => i.kind === option.value).length
          return { ...option, badge: n ? <span className="ml-1 text-xs tabular-nums text-accent">{n}</span> : undefined }
        })}
          onChange={changeKind} />
        {items.length ? <Segmented ariaLabel="核对方式" size="sm" value={regular ? 'regular' : 'review'}
          options={[{ value: 'review', label: '待核对' }, { value: 'regular', label: kind === 'trade' ? '柜台成交' : '手工修正' }]}
          onChange={v => setRegular(v === 'regular')} /> : kind !== 'trade' && filters}
      </div>
      {!!items.length && !regular ? <StatementItems items={items} saving={saving} repair={repair} /> : kind === 'trade' ? <>
        <div className="flex items-center gap-1 pb-3 text-xs text-ink-2">
          <button className="min-h-8 rounded-lg border border-line px-3 text-accent hover:bg-fill disabled:opacity-45" disabled={!ready || saving || querying || repair.busy} onClick={() => void query()}>
            {querying ? '查询中…' : '查询柜台成交'}
          </button>
          <Tooltip arrow content={<div className="space-y-1 text-xs">
            <p>查询本账户当前交易日的成交。全选仅勾选未记录的成交。</p>
            <p>取消勾选已补录项可撤销补录。</p>
          </div>}>
            <button type="button" aria-label="成交补录说明" className="inline-flex size-7 items-center justify-center rounded-chip text-ink-2 hover:bg-fill focus-visible:outline-accent">
              <Info size={14} aria-hidden />
            </button>
          </Tooltip>
          {candidates?.length === 0 && !!external?.length && <span role="status">无新增成交</span>}
          {!!candidates?.length && <button type="button" role="checkbox" aria-checked={allChecked} disabled={saving || querying}
            className="ml-auto inline-flex min-h-8 items-center gap-2 rounded-chip px-2 text-ink-1 hover:bg-fill focus-visible:outline-accent"
            onClick={() => setAdd(allChecked === true ? [] : candidates.map(t => t.key))}>
            <TradeCheck checked={allChecked} />全选
          </button>}
        </div>
        <div className="quiet-scrollbar min-h-0 flex-1 overflow-auto border-t border-line">
          {!external?.length && !candidates?.length && <p className="py-10 text-center text-sm text-ink-2">{candidates ? '没有未记录的成交' : '暂无已补录成交'}</p>}
          {[...(candidates ?? []), ...(external ?? [])].map(t => {
            const saved = external?.includes(t)
            const checked = saved ? !remove.includes(t.key) : add.includes(t.key)
            return <button key={t.key} type="button" role="checkbox" aria-checked={checked} disabled={saving || querying}
              className="flex min-h-10 w-full cursor-pointer items-center gap-2 border-b border-line px-1 text-left text-xs tabular-nums hover:bg-fill focus-visible:-outline-offset-2 focus-visible:outline-accent"
              onClick={() => {
                const update = saved ? setRemove : setAdd
                update(keys => keys.includes(t.key) ? keys.filter(k => k !== t.key) : [...keys, t.key])
              }}>
              <TradeCheck checked={checked} />
              <span className="w-36 text-ink-2">{t.settlement_day ? t.settlement_day + ' · 仅日期' : shanghaiLabel(t.time)}</span>
              <span className="w-20 font-medium">{t.symbol}</span>
              <span>{tradeAction(t)}</span>
              <span className="flex-1 text-right">{t.volume} 手 × {t.price}</span>
              <span className="w-24 text-right text-ink-2">#{t.key.split(':').at(-1)}</span>
              <span className="w-14 text-right">{saved ? checked ? '已补录' : '待撤销' : checked ? '待补录' : '未选'}</span>
            </button>
          })}
        </div>
      </> : <>
      <div className="flex items-center gap-3 pb-2 text-xs text-ink-2">
        {!!items.length && filters}
        <input type="search" aria-label="搜索修复记录" placeholder={assets ? '搜索日期或时间' : '搜索合约、日期或时间'} value={search}
          onChange={event => { setSearch(event.target.value); setPage(0) }} className="h-8 min-w-0 flex-1 rounded-lg border border-line bg-field px-2 text-ink-1 focus-visible:outline-accent" />
        {rows && <span>{visible.length} 条</span>}
        {pages > 1 && <>
          <button disabled={!page} className="disabled:opacity-45" onClick={() => setPage(page - 1)}>上一页</button>
          <span>{page + 1} / {pages}</span>
          <button disabled={page + 1 === pages} className="disabled:opacity-45" onClick={() => setPage(page + 1)}>下一页</button>
        </>}
      </div>
      {fees && <p className="pb-2 text-xs text-ink-2">请按结算单核对同一次执行、同一合约和开平方向的手续费。多笔成交填写本行合计。</p>}
      <div key={`${kind}:${filter}:${page}:${search}`} className="quiet-scrollbar isolate min-h-0 flex-1 overflow-auto overscroll-contain border-t border-line">
        {!batch.length && !error && <p className="py-10 text-center text-sm text-ink-2">{filter === 'missing' && !search ? '当前范围没有缺失记录' : '没有匹配记录'}</p>}
        {!!batch.length && <table className="w-full text-left text-xs tabular-nums">
          <thead className="sticky top-0 z-10 bg-dialog text-ink-2">
            <tr className="h-8">
              {!assets && <th className="px-1 font-normal">合约</th>}
              <th className="px-1 font-normal">时间（上海）</th>
              <th className="px-2 text-right font-normal">{fees ? '核算手续费' : `原始${field}`}</th>
              <th className="w-[166px] px-2 text-center font-normal">修正{field}{fees && batch[0]?.currency && `（${batch[0].currency}）`}</th>
              <th className="w-12"><span className="sr-only">操作</span></th>
            </tr>
          </thead>
          <tbody>{batch.map((row, index) => {
            const id = key(row)
            const [day, time] = quoteTime(row.time).split(' ')
            const undo = draft[id] === null
            const raw = undo ? '' : draft[id] ?? String(row.corrected ?? '')
            const label = `${day} ${time} ${row.symbol ?? '账户资产'}${fees ? ` ${row.action} 手续费` : ''}`
            const change = (value: string | null) => setDraft(current => ({ ...current, [id]: value }))
            return <Fragment key={id}>
              {(!index || !quoteTime(batch[index - 1].time).startsWith(day)) && <tr className="sticky top-8 z-[1] bg-surface">
                <th colSpan={assets ? 4 : 5} className="px-1 py-1.5 font-medium">{day}</th>
              </tr>}
              <tr className="border-t border-line">
                {!assets && <td className="px-1 font-medium">{row.symbol}{fees && <span className="ml-1.5 font-normal text-ink-2">{row.action}{(row.count ?? 0) > 1 && ` · ${row.count} 笔`}</span>}</td>}
                <td className="whitespace-nowrap px-1 py-2 text-ink-2">{fees ? time.slice(0, 8) : time}{fees && <span className="ml-1.5 text-ink-3">#{row.record_id}</span>}</td>
                <td className="px-2 text-right">{row.original === null ? <span className="text-warn">缺失</span> :
                  fees ? <>{quantityText(row.original)}<span className="ml-1 text-ink-3">{row.source === 'settlement' ? '结算单' : row.source === 'account' ? '资金' : '持仓'}</span></> : row.original}</td>
                <td className="px-2 py-1.5">
                  {undo ? <span className="block text-center text-ink-2">待撤销</span> :
                    <StepperNumberInput size="sm" decimal step={0.01} min={kind === 'quote' ? 0 : undefined} exclusiveMin={kind === 'quote'} selectOnFocus stepButtonTabIndex={-1} disabled={saving}
                      ariaLabel={label} value={raw} invalid={raw.trim() ? invalid(row, Number(raw)) : row.corrected !== null} onChange={change} />}
                </td>
                <td>{row.corrected !== null && <button disabled={saving} className="whitespace-nowrap text-accent hover:underline" aria-label={`${undo ? '保留' : '撤销'} ${label}`}
                  onClick={() => change(undo ? String(row.corrected) : null)}>{undo ? '保留' : '撤销'}</button>}</td>
              </tr>
            </Fragment>
          })}</tbody>
        </table>}
      </div>
      </>}
      </>}
      {error != null && <ErrorNotice title={rows ? '修复失败' : '读取失败'} intent={rows ? 'mutation' : 'read'} error={error} />}
    </CenteredModal>
  </>
}
