import { useState } from 'react'
import { previewRebalance } from '@/lib/api/accounts'
import type { RebalancePreview } from '@/types/api'

export function PlanRows({ plan }: { plan: RebalancePreview }) {
  if (plan.error) return <p role="alert" className="text-sm text-warn">调仓预览不可用：{plan.error}</p>
  if (!plan.rows.length) return <p className="text-sm text-ink-3">没有可规划的品种</p>
  return <div className="overflow-x-auto">
    <p className="mb-2 text-xs text-ink-3">目标净仓与当前净仓之差，不含挂单、拆单或开平明细。</p>
    <table className="num w-full whitespace-nowrap text-right text-sm">
      <thead className="text-ink-3"><tr><th className="text-left">品种</th><th>当前</th><th>目标</th><th>净调整</th></tr></thead>
      <tbody>{plan.rows.map(row => <tr key={row.symbol} className="border-t border-line">
        <th scope="row" className="py-1.5 pr-2 text-left font-medium">{row.symbol}</th>
        <td className="pl-2">{row.current_quantity ?? '—'}</td><td className="pl-2">{row.target_quantity ?? '—'}</td>
        <td className="pl-2">{row.delta == null ? row.error || row.reason_code : `${row.delta > 0 ? '+' : ''}${row.delta}`}</td>
      </tr>)}</tbody>
    </table>
  </div>
}

export function AccountPreview({ accountId, disabled }: { accountId: number; disabled: boolean }) {
  const [plan, setPlan] = useState<RebalancePreview | null>(null)
  const [busy, setBusy] = useState(false)
  async function preview() {
    setBusy(true)
    setPlan(null)
    try { setPlan(await previewRebalance(accountId)) }
    catch (error) { setPlan({ rows: [], error: error instanceof Error ? error.message : String(error) }) }
    finally { setBusy(false) }
  }
  return <section className="mt-3 border-b border-line pb-3" aria-busy={busy}>
    <div className="flex flex-wrap items-center gap-3 text-sm">
      <button type="button" disabled={disabled || busy} onClick={preview} className="cursor-pointer font-medium text-accent disabled:cursor-default disabled:opacity-40">
        {busy ? '正在计算…' : plan ? '重新预览' : '调仓预览'}
      </button>
      <span className="text-ink-3">按绑定组合试算，不下单、不更新目标快照</span>
      {plan && <button type="button" className="cursor-pointer text-ink-2" onClick={() => setPlan(null)}>收起</button>}
    </div>
    {plan && <div className="mt-2" aria-live="polite"><PlanRows plan={plan} /></div>}
  </section>
}
