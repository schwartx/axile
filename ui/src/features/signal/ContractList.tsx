import { ChevronRight, Search } from 'lucide-react'
import { useLayoutEffect, useMemo, useRef, useState } from 'react'
import { flushSync } from 'react-dom'
import { Select } from '@/components/ui/Select'
import { inputStyle } from '@/features/instrumentCatalog/ProductPicker'
import { amount, type ContractDraft, type SignalDraft } from './signalData'

const columns = [
  ['symbol', '合约'], ['mode', '保证金模式'], ['leverage', '杠杆'], ['fee', '手续费'], ['tiers', '档位'],
] as const
type Column = typeof columns[number][0]
type Sort = { key: Column; descending: boolean }
const modes = [
  { value: '', label: '全部保证金模式' }, { value: '全仓', label: '全仓' }, { value: '逐仓', label: '逐仓' },
]
const grid = 'grid w-full grid-cols-[minmax(0,2fr)_minmax(6rem,1fr)_minmax(4rem,1fr)_minmax(5rem,1fr)_minmax(4rem,1fr)_1rem] items-center gap-2 px-2 text-right'
const filterStyle = 'min-h-9 justify-between px-2.5 py-1.5 text-[13px]'

function contractRow(contract: ContractDraft, defaults: SignalDraft) {
  const { symbol, override } = contract
  const isolated = override?.isolated ?? (defaults.followMarginMode === 'isolated')
  return {
    contract, symbol, mode: isolated ? '逐仓' : '全仓',
    leverage: override?.leverage ?? Number(defaults.followLeverage),
    fee: override?.fee_bps ?? amount(defaults.followFeeBps), tiers: contract.tiers.length,
  }
}

type Edit = (row: ContractDraft) => void

export function ContractList({ rows, defaults, edit }: {
  rows: ContractDraft[]
  defaults: SignalDraft
  edit?: Edit
}) {
  const [search, setSearch] = useState('')
  const [mode, setMode] = useState('')
  const [leverage, setLeverage] = useState('')
  const [sort, setSort] = useState<Sort>()
  const entries = useMemo(() => rows.map(row => contractRow(row, defaults)), [rows, defaults])
  const multiples = new Set(entries.map(row => row.leverage).filter(Number.isFinite))
  if (leverage) multiples.add(Number(leverage))
  const query = search.trim().toUpperCase()
  const filtered = entries.filter(row => row.symbol.toUpperCase().includes(query)
    && (!mode || row.mode === mode) && (!leverage || row.leverage === Number(leverage)))
  if (sort) {
    const { key, descending } = sort
    filtered.sort((a, b) => {
      const order = key === 'symbol' || key === 'mode' ? a[key].localeCompare(b[key]) : a[key] - b[key]
      return descending ? -order : order
    })
  }
  return <>
    {edit && <div className="flex flex-wrap items-center gap-2 pb-3">
      <label className="relative min-w-0 flex-[2_1_12rem]">
        <Search size={15} aria-hidden className="pointer-events-none absolute left-3 top-1/2 -translate-y-1/2 text-ink-3" />
        <input type="search" aria-label="搜索合约代码" placeholder="搜索合约代码" value={search}
          className={inputStyle + ' w-full pl-9'} onChange={e => setSearch(e.target.value)} />
      </label>
      <div className="grid min-w-0 flex-[1_1_17rem] grid-cols-[1.2fr_1fr] gap-2">
        <Select ariaLabel="筛选保证金模式" className={filterStyle} value={mode} options={modes} onChange={setMode} />
        <Select ariaLabel="筛选杠杆" className={filterStyle} value={leverage} onChange={setLeverage}
          options={[{ value: '', label: '全部杠杆' }, ...[...multiples].sort((a, b) => a - b).map(n => ({ value: String(n), label: n + '×' }))]} />
      </div>
    </div>}
    <div className={`@container flex flex-1 flex-col border-y border-line ${edit ? 'min-h-36 max-h-[var(--contract-height,52vh)]' : 'min-h-0'}`}>
      <div className={grid + ' shrink-0 overflow-hidden border-b border-line text-xs text-ink-3 [scrollbar-gutter:stable] @max-[32rem]:grid-cols-5 @max-[32rem]:gap-0'}>
        {columns.map(([key, label]) => {
          const active = sort?.key === key
          return <button type="button" key={key} aria-label={label + (active ? sort.descending ? '，降序' : '，升序' : '，排序')}
            className={`flex h-9 items-center gap-1 whitespace-nowrap hover:text-ink-1 focus-visible:outline-accent ${key === 'symbol' ? '' : 'justify-end'} ${active ? 'text-accent' : ''}`}
            onClick={() => setSort({ key, descending: active && !sort.descending })}>
            <span className="@max-[32rem]:hidden">{label}</span>
            <span className="@min-[32rem]:hidden">{key === 'mode' ? '模式' : key === 'fee' ? '费率' : label}</span>
            <span aria-hidden>{active ? sort.descending ? '↓' : '↑' : '↕'}</span>
          </button>
        })}
      </div>
      {filtered.length
        ? <ContractRows key={JSON.stringify([query, mode, leverage, sort])} rows={filtered} edit={edit} />
        : <div className="py-8 text-center text-sm text-ink-3">没有匹配的合约
            <button type="button" className="ml-2 text-accent" onClick={() => { setSearch(''); setMode(''); setLeverage('') }}>清空筛选</button>
          </div>}
    </div>
    {edit && <p role="status" className="pt-2 text-xs tabular-nums text-ink-3">
      {query || mode || leverage ? `匹配 ${filtered.length} / ${rows.length} 条` : `共 ${rows.length} 条`}
    </p>}
  </>
}

function ContractRows({ rows, edit }: { rows: ReturnType<typeof contractRow>[]; edit?: Edit }) {
  const viewport = useRef<HTMLDivElement>(null)
  const [range, setRange] = useState({ start: 0, count: 32 })
  useLayoutEffect(() => {
    const list = viewport.current!
    const content = list.firstElementChild!
    let previous = 0
    function update(scrolling = false) {
      const height = content.getBoundingClientRect().height / rows.length
      if (!height) return
      const count = Math.ceil(list.clientHeight / height) + 12
      const start = Math.max(0, Math.min(rows.length - count, Math.floor(list.scrollTop / height) - 6))
      // 拖动滚动条跳出预渲染范围时，在本帧补齐新行。
      if (scrolling && Math.abs(start - previous) > 6) flushSync(() => setRange({ start, count }))
      else setRange(current => current.start === start && current.count === count ? current : { start, count })
      previous = start
    }
    const scroll = () => update(true)
    const observer = new ResizeObserver(() => update())
    observer.observe(list)
    observer.observe(content)
    list.addEventListener('scroll', scroll)
    update()
    return () => { observer.disconnect(); list.removeEventListener('scroll', scroll) }
  }, [rows.length])

  return <div ref={viewport} role="region" aria-label="合约参数列表" tabIndex={0}
    className="min-h-0 overflow-y-auto overscroll-contain [overflow-anchor:none] [scrollbar-gutter:stable] [--row:2.75rem] @max-[32rem]:[--row:4rem]">
    <div style={{ height: `calc(var(--row) * ${rows.length})`, paddingTop: `calc(var(--row) * ${range.start})` }}>
      {rows.slice(range.start, range.start + range.count).map(({ contract, symbol, mode, leverage, fee, tiers }) => {
        const body = <>
          <span className="truncate text-left font-medium @max-[32rem]:col-span-4" title={symbol}>
            {symbol === '*' ? '通用档位（*）' : symbol}
            {!contract.override && <span className="ml-2 text-xs font-normal text-ink-3">默认</span>}
          </span>
          <span className="@max-[32rem]:col-start-1">{mode}</span>
          <span>{Number.isFinite(leverage) ? leverage + '×' : '—'}</span>
          <span>{Number.isFinite(fee) ? fee + ' bp' : '—'}</span>
          <span>{tiers} 档</span>
          {edit && <ChevronRight size={15} aria-hidden className="text-ink-3 @max-[32rem]:col-start-5 @max-[32rem]:row-start-1" />}
        </>
        const style = grid + ' h-[var(--row)] border-b border-line text-[13px] tabular-nums @max-[32rem]:grid-cols-[1fr_1fr_1fr_1fr_1rem] @max-[32rem]:gap-y-0 @max-[32rem]:text-left'
        return edit ? <button key={symbol} type="button" className={style + ' cursor-pointer hover:bg-fill focus-visible:outline-accent'}
          onClick={() => edit(contract)}>{body}</button> : <div key={symbol} className={style}>{body}</div>
      })}
    </div>
  </div>
}
