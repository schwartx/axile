import { useState } from 'react'
import { Segmented } from '@/components/ui/Segmented'
import { Select } from '@/components/ui/Select'
import { getCommissionRates, getMarginRates } from '@/features/channels/ctp/accountToolsApi'
import { useDomainStore } from '@/stores/domain'
import type { SignalDraft } from './signalData'

export function SignalContractRules({ value, onChange, error, domestic }: {
  value: SignalDraft
  onChange: (patch: Partial<SignalDraft>) => void
  error?: string
  domestic: boolean
}) {
  const accounts = useDomainStore(state => state.accounts)
  const options = accounts?.filter(item => item.trade_channel === 'ctp')
    .map(item => ({ value: item.account_id, label: item.name })) ?? []
  const [source, setSource] = useState(0)
  const [symbol, setSymbol] = useState('')
  const [busy, setBusy] = useState(false)
  const [failure, setFailure] = useState('')
  const load = async () => {
    const code = symbol.trim()
    const { signal } = new AbortController()
    setBusy(true)
    setFailure('')
    try {
      const rules = JSON.parse(value.followContracts || '{}')
      const margin = await getMarginRates(source, code, signal)
      if (margin.is_relative) throw new Error('柜台提供的是相对保证金，请合并交易所基准后手动录入最终费率。')
      const fee = await getCommissionRates(source, code, signal)
      rules[code] = { ...rules[code], ...margin, ...fee }
      onChange({ followContracts: JSON.stringify(rules, null, 2) })
    } catch (cause) {
      setFailure(cause instanceof Error ? cause.message : '无法读取合约参数')
    } finally {
      setBusy(false)
    }
  }
  return <section aria-label="合约模拟" className="grid gap-3 border-t border-line pt-4">
    <div className="flex flex-wrap items-center justify-between gap-2">
      <h2 className="text-base font-semibold text-ink-1">合约模拟</h2>
      <Segmented ariaLabel="持仓模式" size="sm" value={value.followHedge ? 'hedge' : 'net'}
        options={[{ value: 'net', label: '单向' }, { value: 'hedge', label: '双向' }]}
        onChange={mode => onChange({ followHedge: mode === 'hedge' })} />
    </div>
    <p className="text-sm text-ink-2">{value.followHedge
      ? '组合目标分别使用 合约:LONG 和 合约:SHORT，数量及权重都填非负数。'
      : '组合目标用正数表示多仓，负数表示空头。'} 按对手盘逐档成交，未成交部分不挂单。</p>
    {domestic && options.length > 0 && <div className="flex flex-wrap items-center gap-2">
      <Select ariaLabel="读取参数的 CTP 账户" value={source} onChange={setSource} disabled={busy} options={options} placeholder="选择 CTP 账户" />
      <input aria-label="期货合约" className="w-28 rounded-md border border-line bg-field px-2 py-1.5 text-sm" placeholder="合约代码"
        value={symbol} disabled={busy} onChange={event => setSymbol(event.target.value)} />
      <button type="button" className="cursor-pointer text-sm text-accent disabled:opacity-50" disabled={busy || !source || !symbol.trim() || !!error}
        onClick={load}>{busy ? '读取中…' : '只读导入保证金和费率'}</button>
    </div>}
    {failure && <p role="alert" className="text-sm text-warn">{failure}</p>}
    <label className="grid gap-1.5 text-sm">合约参数（JSON）
      <textarea className="rounded-md border border-line bg-field p-2 font-mono text-xs focus-visible:outline-accent" rows={6}
        spellCheck={false} disabled={busy} value={value.followContracts} aria-invalid={!!error}
        onChange={event => onChange({ followContracts: event.target.value })}
        placeholder="按合约代码填写参数，或由自定义行情 extra.follow_rules 提供" />
    </label>
    {error && <p role="alert" className="text-sm text-warn">{error}</p>}
    <p className="text-[13px] leading-5 text-ink-3">{domestic
      ? '按交易日区分平今和平昨。默认先平昨，双向保证金相加。可按合约设置 today_first 和 single_side_margin。'
      : '按合约设置 isolated（逐仓为 true，全仓为 false）。使用渠道导出的杠杆、保证金档位及费率。'}
      缺少参数时停止本次模拟。只检查收到的行情和历史事件，未覆盖时段可能漏掉强平。请勿粘贴密钥。</p>
  </section>
}
