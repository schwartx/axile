import { useState } from 'react'
import { TradeCheck } from '@/features/history/SettlementRepair'
import { signedAmount } from '@/features/history/performanceAmounts'
import { applyStatementFlows, type StatementFlow } from './accountToolsApi'
import { StatementRange } from './StatementRange'

export function StatementFlows({ accountId, busy, save }: {
  accountId: number; busy: boolean; save: (operation: () => Promise<void>) => void
}) {
  const [items, setItems] = useState<StatementFlow[]>([])
  const [selection, setSelection] = useState<StatementFlow[]>([])
  return <section aria-label="结算单出入金" className="border-y border-line py-2 text-xs">
    <StatementRange accountId={accountId} disabled={busy} onReview={rows => { setItems(rows); setSelection([]) }} />
    {items.length > 0 && <>
      <FlowReview rows={items} checked={selection} busy={busy} onChange={setSelection} />
      <div className="mt-2 flex justify-end">
        <button type="button" disabled={busy || !selection.length} className="rounded-md bg-neutral-solid px-3 py-2 text-on-neutral disabled:opacity-45"
          onClick={() => save(async () => { await applyStatementFlows(accountId, selection); setItems([]); setSelection([]) })}>
          计入 {selection.length} 天并重算
        </button>
      </div>
    </>}
  </section>
}

export function FlowReview<T extends StatementFlow>({ rows, checked, busy, onChange }: {
  rows: T[]; checked: T[]; busy: boolean; onChange: (next: T[]) => void
}) {
  const eligible = rows.filter(row => !row.conflict)
  const all = eligible.length > 0 && eligible.every(row => checked.includes(row))
  return <>
    <p className="py-2 text-xs text-ink-2">日净额按日终估算，计入账户流水后重算收益。已有流水不一致时，请先核对明细。</p>
    <div className="max-h-72 overflow-auto">
      <table className="w-full whitespace-nowrap text-left tabular-nums">
        <thead><tr className="text-ink-2">
          <th><TradeCheck label="全选可计入日期" disabled={busy || !eligible.length}
            checked={all || (checked.length ? 'mixed' : false)} toggle={() => onChange(all ? [] : eligible)} /></th>
          <th>交易日</th><th className="text-right">已有净额（元）</th><th className="text-right">结算单净额（元）</th><th className="pl-4">状态</th>
        </tr></thead>
        <tbody>{rows.map(row => <tr key={row.day} className="h-9 border-b border-line">
          <td><TradeCheck label={`采用 ${row.day} 净出入金`} disabled={busy || !!row.conflict}
            checked={checked.includes(row)} toggle={() => onChange(checked.includes(row) ? checked.filter(r => r !== row) : [...checked, row])} /></td>
          <td>{row.day}</td><td className="text-right">{signedAmount(row.previous)}</td><td className="text-right">{signedAmount(row.amount)}</td>
          <td className={`pl-4 ${row.conflict ? 'text-warn' : 'text-ink-2'}`}>{row.conflict ? '已有流水待核对' : '可计入'}</td>
        </tr>)}</tbody>
      </table>
    </div>
  </>
}
