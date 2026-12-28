import { useState } from 'react'
import { Segmented } from '@/components/ui/Segmented'
import type { IncomeItem } from '@/lib/api/performance'
import { quantityText, shanghaiLabel } from './costs'
import { TradeCheck } from './SettlementRepair'
import type { useSettlementRepair } from './useSettlementRepair'

const labels = { fee: '手续费', realized: '已实现盈亏', funding: '资金费', rebate: '返佣', flow: '出入金' }
const label = (item: IncomeItem) => item.entry_type === 'other' ? item.category : labels[item.entry_type]
type Filter = 'all' | 'selectable' | 'conflict' | 'undo'
const size = 80

function converted(item: IncomeItem) {
  if (!(item.selectable || item.undo)) return null
  if (item.currency === item.value_currency && !item.rate_source) return null
  const source = item.rate_source === 'spot_close' ? '现货分钟收盘价'
    : item.rate_source === 'trade' ? '同日成交汇率'
    : item.rate_source === 'fill' ? '成交冻结汇率' : '汇率来源未记录'
  const time = item.rate_at_us == null ? '' : shanghaiLabel(new Date(item.rate_at_us / 1000).toISOString())
  return <div className="text-xs font-normal text-ink-2" title={[source, time, item.rate].filter(Boolean).join(' · ')}>
    {item.undo && item.conflict && !item.local_only ? `本地记录 · ${source}` :
      <>{source} · {item.rate_source === 'fill' ? '折合 ' : '估算 '}{quantityText(item.amount * item.rate)} {item.value_currency}</>}
  </div>
}

export function IncomeReview({ repair, saving }: { repair: ReturnType<typeof useSettlementRepair>; saving: boolean }) {
  const [filter, setFilter] = useState<Filter>('all')
  const [search, setSearch] = useState('')
  const [page, setPage] = useState(0)
  const term = search.trim().toLowerCase()
  const rows = repair.progress.income.filter(i => (filter === 'all' || i[filter]) &&
    (!term || [label(i), i.symbol, i.trade_id, i.saved_trade_id, i.key, shanghaiLabel(i.occurred_at), i.currency].join(' ').toLowerCase().includes(term)))
  const eligible = rows.filter(i => i.selectable)
  const checked = new Set(repair.checked)
  const count = eligible.filter(i => checked.has(i.id)).length
  const pages = Math.ceil(rows.length / size)
  return <section aria-label="损益流水" className="flex min-w-0 flex-1 flex-col gap-3 px-5 py-4 text-xs text-ink-2 max-sm:p-2">
    <div className="flex flex-wrap items-center gap-2">
      <h3 className="text-base font-semibold text-ink-1">损益流水</h3>
      <span className="tabular-nums">{rows.length} 笔</span>
      <input type="search" className="ml-auto h-8 w-56 rounded-lg border border-line bg-field px-2 text-ink-1 focus-visible:outline-accent"
        aria-label="筛选损益流水" placeholder="搜索类型、日期、合约或编号" value={search} onChange={e => { setSearch(e.target.value); setPage(0) }} />
      <Segmented<Filter> size="sm" className="max-sm:[&_button]:px-1" ariaLabel="流水状态" value={filter} onChange={v => { setFilter(v); setPage(0) }}
        options={[{ value: 'all', label: '全部' }, { value: 'selectable', label: '可采用' }, { value: 'conflict', label: '需核对' }, { value: 'undo', label: '可撤销' }]} />
    </div>
    <p className="leading-5">仅出入金调整收益率。手续费、资金费和返佣用于盈亏归因，已实现盈亏只核对。支出为负数，收入为正数。</p>
    <div key={filter + search + page} className="quiet-scrollbar min-h-0 flex-1 overflow-auto border-t border-line">
      {!rows.length ? <p role="status" className="py-12 text-center">{!repair.available.length ? '当前绩效区间内没有可核对的日期' : repair.progress.done ? '没有匹配的流水' : repair.busy ? '正在核对流水…' : '选择左侧日期，点击「开始获取」核对损益流水'}</p> :
        <table aria-label="损益流水明细" className="w-full whitespace-nowrap text-left text-[13px] tabular-nums [&_td]:h-11 [&_td]:px-2 [&_th]:h-10 [&_th]:px-2 [&_th]:font-normal [&_tr]:border-b [&_tr]:border-line">
          <thead className="sticky top-0 bg-dialog text-xs"><tr>
            <th className="w-10">{filter !== 'undo' && <TradeCheck label="全选筛选后的可采用流水" disabled={saving || repair.busy || !eligible.length}
              checked={!count ? false : count === eligible.length ? true : 'mixed'} toggle={() => repair.toggle(eligible, count !== eligible.length)} />}</th>
            <th>时间（上海）</th><th>类型</th><th>合约 / 成交编号</th><th className="text-right">本地金额</th>
            <th className="text-right">流水金额</th><th>币种</th><th>状态</th>
          </tr></thead>
          <tbody>{rows.slice(page * size, (page + 1) * size).map(i =>
            <tr key={i.id} className="hover:bg-fill">
              <td>{(i.selectable || i.undo) && <TradeCheck label={`${i.undo ? '撤销' : '采用'}${label(i)} ${i.key}`} disabled={saving} checked={checked.has(i.id)} toggle={() => repair.toggle([i], !checked.has(i.id))} />}</td>
              <td>{shanghaiLabel(i.occurred_at)}</td><td title={i.key}>{label(i)}</td>
              <td>{i.symbol || '—'}{i.trade_id && <div className="text-xs text-ink-3">{i.trade_id}</div>}
                {i.saved_trade_id && <div className="text-xs text-warn">原关联 {i.saved_trade_id}</div>}</td>
              <td className="text-right">{quantityText(i.previous)}</td>
              <td className="text-right font-medium text-ink-1">{i.local_only ? '—' : quantityText(i.amount)}
                {converted(i)}
              </td>
              <td>{i.currency}</td><td className={i.conflict ? 'text-warn' : i.selectable ? 'text-accent' : ''}>{i.undo ? checked.has(i.id) ? '待撤销' : i.status + ' · 勾选撤销' : i.status}</td>
            </tr>)}</tbody>
        </table>}
    </div>
    {pages > 1 && <div className="flex items-center justify-end gap-3 tabular-nums">
      <button disabled={!page} className="min-h-7 disabled:opacity-45" onClick={() => setPage(page - 1)}>上一页</button>
      <span>{page + 1} / {pages}</span>
      <button disabled={page + 1 === pages} className="min-h-7 disabled:opacity-45" onClick={() => setPage(page + 1)}>下一页</button>
    </div>}
  </section>
}
