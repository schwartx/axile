import { Plus, Trash2 } from 'lucide-react'
import { Row, TEXT } from '@/features/account/editUi'
import { emptyTier, type SignalDraft } from './signalData'

const fields = [
  ['symbol', '合约'],
  ['cap', '名义价值上限'],
  ['percent', '维持保证金率 (%)'],
  ['leverage', '最高杠杆 (倍)'],
] as const

export function SignalMarginTiers({ value, onChange }: {
  value: SignalDraft
  onChange: (patch: Partial<SignalDraft>) => void
}) {
  const rows = value.tiers
  function update(tiers: SignalDraft['tiers']) {
    const symbols = new Set(tiers.map(row => row.symbol.trim()))
    onChange({ tiers, overrides: Object.fromEntries(Object.entries(value.overrides).filter(([symbol]) => symbols.has(symbol))) })
  }
  return <>
    <Row label="默认手续费" hint="开仓和平仓均收取">
      <label className="flex items-center gap-2 text-sm text-ink-2">
        <input className={TEXT + ' max-w-28 text-right'} aria-label="模拟手续费" inputMode="decimal"
          value={value.followFeeBps} onChange={e => onChange({ followFeeBps: e.target.value })} />bp
      </label>
    </Row>
    {Object.entries(value.overrides).map(([symbol, rule]) => <Row key={symbol} label={symbol}
      hint={`${rule.isolated ? '逐仓' : '全仓'} · ${rule.leverage}× · ${rule.fee_bps} bp`}>
      <button type="button" className="text-sm text-accent" onClick={() => {
        const overrides = { ...value.overrides }
        delete overrides[symbol]
        onChange({ overrides })
      }}>改用默认值</button>
    </Row>)}
    <div className="@container grid min-w-0 gap-2 border-b border-line py-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h3 className="text-sm font-medium">维持保证金档位</h3>
        <button type="button" className="inline-flex items-center gap-1 rounded-md border border-line px-2 py-1 text-sm hover:bg-fill"
          onClick={() => onChange({ tiers: [...rows, { ...emptyTier, symbol: rows.at(-1)!.symbol }] })}>
          <Plus size={14} aria-hidden />添加档位
        </button>
      </div>
      <p className="text-xs text-ink-2">按合约计价币种填写上限，从低到高排列。* 适用于所有未单独配置的合约。模拟强平按所填档位计算。</p>
      {rows.map((row, i) => <div key={i} className="grid min-w-0 grid-cols-[1fr_auto] items-end gap-2">
        <div className="grid min-w-0 grid-cols-2 gap-2 @min-[36rem]:grid-cols-4">
          {fields.map(([key, label]) => <label key={key} className="grid min-w-0 gap-1 text-xs text-ink-2">
            <span className={i ? '@min-[36rem]:sr-only' : ''}>{label}</span>
            <input className={TEXT + ' min-w-0 text-ink-1'} aria-label={`第${i + 1}行${label}`}
              inputMode={key === 'symbol' ? 'text' : 'decimal'} value={row[key]} autoComplete="off"
              onChange={e => update(rows.map((item, index) => index === i ? { ...row, [key]: e.target.value } : item))} />
          </label>)}
        </div>
        <button type="button" aria-label={`删除第${i + 1}行档位`} disabled={rows.length === 1}
          className="grid size-10 place-items-center rounded-md text-ink-2 hover:bg-fill disabled:opacity-40"
          onClick={() => update(rows.filter((_, index) => index !== i))}>
          <Trash2 size={15} aria-hidden />
        </button>
      </div>)}
    </div>
  </>
}
