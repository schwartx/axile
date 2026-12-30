import { useId, useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { SymbolTagInput } from '@/components/ui/SymbolTagInput'
import { catalogButton } from '@/features/instrumentCatalog/CatalogDownload'
import { command } from '@/lib/api/runtime'
import { shortErrorReason } from '@/lib/errorInfo'
import { SignalAccountPicker } from './SignalAccountPicker'
import { ContractList } from './ContractList'
import { preferredSignalAccount } from './signalAccountSources'
import type { ContractDraft, SignalDraft } from './signalData'

export function SignalRuleImport({ value, apply, close }: {
  value: SignalDraft
  apply: (rows: ContractDraft[]) => void
  close: () => void
}) {
  const id = useId()
  const [source, setSource] = useState<number | null>(() => preferredSignalAccount(value.quoteBroker))
  const [symbols, setSymbols] = useState(() => [...new Set([...value.contracts, ...value.positions]
    .map(row => row.symbol.trim().toUpperCase()).filter(s => s && s !== '*'))])
  const [preview, setPreview] = useState<ContractDraft[]>([])
  const [pending, setPending] = useState(false)
  const [error, setError] = useState('')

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
      setPreview(rows.map(row => ({
        symbol: row.symbol, override: { leverage: row.leverage, isolated: row.isolated, fee_bps: row.feeBps },
        tiers: row.tiers.map(({ cap, rate, leverage }) => ({ cap, rate, leverage })),
      })))
    } catch (cause) {
      setError(shortErrorReason(cause))
    } finally {
      setPending(false)
    }
  }
  const merged = new Map(value.contracts.map(row => [row.symbol, row]))
  for (const row of preview) merged.set(row.symbol, row)
  const replaced = value.contracts.length + preview.length - merged.size
  const footer = <div className="flex flex-wrap items-center justify-end gap-2 border-t border-line px-5 py-3 text-[13px]">
    {replaced > 0 && <span className="mr-auto text-warn">将替换 {replaced} 份同名合约参数</span>}
    <button type="button" className={catalogButton} onClick={close}>取消</button>
    <button type="button" className="min-h-9 rounded-[9px] bg-accent-solid px-4 font-medium text-on-accent disabled:opacity-45"
      disabled={pending || source == null || !symbols.length || symbols.length > 10}
      onClick={preview.length ? () => apply([...merged.values()]) : read}>
      {pending ? '读取中…' : preview.length ? '应用到草稿' : '预览参数'}
    </button>
  </div>
  return <CenteredModal open title="导入合约参数" widthClassName="w-[620px]" onClose={close} footer={footer}>
    <fieldset disabled={pending} className="grid min-w-0 gap-4 py-2">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span className="text-sm font-medium">来源账户</span>
        <SignalAccountPicker broker_type={value.quoteBroker} label="来源账户" accountId={source}
          onChange={next => { reset(); setSource(next) }} />
      </div>
      <div className="grid min-w-0 gap-1.5">
        <label htmlFor={id} className="flex justify-between text-sm font-medium">合约代码
          <span className={symbols.length > 10 ? 'text-warn' : 'text-ink-3'}>{symbols.length} / 10</span>
        </label>
        <SymbolTagInput id={id} value={symbols} compact fieldBackground invalid={symbols.length > 10} placeholder="输入合约代码，用空格或逗号分隔"
          onChange={next => { reset(); setSymbols([...new Set(next.map(s => s.toUpperCase()))]) }} />
      </div>
      {error && <p role="alert" className="text-sm text-warn">{error}</p>}
      {!!preview.length && <ContractList rows={preview} defaults={value} />}
      <p className="text-xs text-ink-2">预览时需连接来源账户。保存后使用本地参数，不自动同步。</p>
    </fieldset>
  </CenteredModal>
}
