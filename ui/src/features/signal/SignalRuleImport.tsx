import { useId, useState } from 'react'
import { SymbolTagInput } from '@/components/ui/SymbolTagInput'
import { Row } from '@/features/account/editUi'
import { command } from '@/lib/api/runtime'
import type { SimulationRule } from '@/lib/api/runtime/account_pb'
import { shortErrorReason } from '@/lib/errorInfo'
import { useBrokerDescriptor } from '@/stores/brokers'
import { SignalAccountPicker } from './SignalAccountPicker'
import { preferredSignalAccount } from './signalAccountSources'
import { tierDrafts, type SignalDraft } from './signalData'

export function SignalRuleImport({ value, onChange }: {
  value: SignalDraft
  onChange: (patch: Partial<SignalDraft>) => void
}) {
  const broker = useBrokerDescriptor(value.quoteBroker)
  const id = useId()
  const [source, setSource] = useState<number | null>(() => preferredSignalAccount(value.quoteBroker))
  const [symbols, setSymbols] = useState(() => [...new Set([...value.tiers, ...value.positions]
    .map(row => row.symbol.trim().toUpperCase()).filter(s => s && s !== '*'))])
  const [preview, setPreview] = useState<SimulationRule[]>([])
  const [pending, setPending] = useState(false)
  const [error, setError] = useState('')
  if (!broker?.simulation_import) return null

  function reset() {
    setPreview([])
    setError('')
  }
  async function read() {
    if (source == null) return
    reset()
    setPending(true)
    try {
      const { rows } = await command(source, 'getSimulationRules', { symbols }, { timeoutMs: 60000 })
      setPreview(rows)
    } catch (cause) {
      setError(shortErrorReason(cause))
    } finally {
      setPending(false)
    }
  }
  function apply() {
    const overrides = { ...value.overrides }
    const tiers = value.tiers.filter(row => !symbols.includes(row.symbol.trim())
      && !(row.symbol === '*' && !row.cap && !row.percent && !row.leverage))
    for (const row of preview) {
      overrides[row.symbol] = { leverage: row.leverage, isolated: row.isolated, fee_bps: row.feeBps }
      tiers.push(...tierDrafts(row.symbol, row.tiers))
    }
    onChange({ tiers, overrides })
    reset()
  }
  const button = 'rounded-md border border-line px-3 py-1.5 text-sm hover:bg-fill disabled:opacity-40'
  return <details className="border-b border-line py-3">
    <summary className="cursor-pointer text-sm font-medium">从真实账户导入参数（可选）</summary>
    <fieldset disabled={pending} className="grid min-w-0 gap-2">
      <Row label="导入来源" hint="仅在预览时读取，请先连接账户" top>
        <SignalAccountPicker broker_type={value.quoteBroker} label="导入来源" accountId={source}
          onChange={next => { reset(); setSource(next) }} />
      </Row>
      <label htmlFor={id} className="text-sm">合约代码（每次最多 10 个）</label>
      <SymbolTagInput id={id} value={symbols} compact invalid={symbols.length > 10} placeholder="输入合约代码，用空格或逗号分隔"
        onChange={next => { reset(); setSymbols([...new Set(next.map(s => s.toUpperCase()))]) }} />
      {error && <p role="alert" className="text-sm text-warn">{error}</p>}
      {preview.map(row => <p key={row.symbol} className="text-sm">
        {row.symbol} · {row.isolated ? '逐仓' : '全仓'} · {row.leverage}× · {row.feeBps} bp · {row.tiers.length} 档
      </p>)}
      <p className="text-xs text-ink-2">应用会替换同名合约的参数和档位。保存后仅使用本地副本，不自动同步。</p>
      <div className="flex justify-end gap-2">
        <button type="button" className={button} disabled={source == null || !symbols.length || symbols.length > 10}
          onClick={read}>{pending ? '读取中…' : '预览参数'}</button>
        {!!preview.length && <button type="button" className={button} onClick={apply}>应用到表单</button>}
      </div>
    </fieldset>
  </details>
}
