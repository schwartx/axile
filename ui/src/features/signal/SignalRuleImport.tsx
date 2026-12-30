import { ChevronRight } from 'lucide-react'
import { useEffect, useId, useRef, useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { Segmented } from '@/components/ui/Segmented'
import { StatementProgress } from '@/components/ui/StatementProgress'
import { catalogButton } from '@/features/instrumentCatalog/CatalogDownload'
import { Row, Toggle } from '@/features/account/editUi'
import { command, RuntimeError } from '@/lib/api/runtime'
import type { SimulationFailure } from '@/lib/api/runtime/account_pb'
import { shortErrorReason } from '@/lib/errorInfo'
import { SignalAccountPicker } from './SignalAccountPicker'
import { ContractList } from './ContractList'
import { preferredSignalAccount } from './signalAccountSources'
import { contractError, type ContractDraft, type SignalDraft } from './signalData'

type ImportResult = {
  hedge: boolean
  preview: ContractDraft[]
  failed: Pick<SimulationFailure, 'symbol' | 'reason' | 'action'>[]
}

function ImportSummary({ result }: { result: ImportResult }) {
  const [expanded, setExpanded] = useState(false)
  const id = useId()
  const { failed, preview } = result
  const total = preview.length + failed.length
  if (!total) return <p role="status" className="text-xs text-ink-2">没有需要导入的合约</p>
  return <div className="min-w-0 text-xs text-ink-2">
    <div className="flex items-center justify-between gap-2">
      <span role="status">已读取 {total} 个合约</span>
      <div className="flex items-center gap-2">
        <span>成功 {preview.length}</span>
        {failed.length ? <button type="button" aria-expanded={expanded} aria-controls={id}
          onClick={() => setExpanded(!expanded)}
          className="group inline-flex min-h-6 items-center gap-1 rounded px-1 text-warn hover:bg-warn-tint focus-visible:outline-accent">
          失败 {failed.length}
          <ChevronRight size={13} aria-hidden className="transition-transform duration-200 group-aria-expanded:rotate-90 motion-reduce:transition-none" />
        </button> : <span>失败 0</span>}
      </div>
    </div>
    <div id={id} inert={!expanded}
      className={`grid transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${expanded ? 'grid-rows-[1fr]' : 'grid-rows-[0fr]'}`}>
      <div className="min-h-0 overflow-hidden">
        <p className="py-2">以下合约未导入，保留原有设置。</p>
        <ul className="max-h-44 divide-y divide-line overflow-auto border-y border-line">
          {failed.map(({ symbol, reason, action }) => <li key={symbol} className="grid gap-1 py-2 pr-2">
            <div className="flex flex-wrap gap-x-2 text-ink-1"><strong className="break-all font-mono">{symbol}</strong>{reason}</div>
            <span>{action}</span>
          </li>)}
        </ul>
      </div>
    </div>
  </div>
}

export function SignalRuleImport({ value, apply, close }: {
  value: SignalDraft
  apply: (rows: ContractDraft[], hedge: boolean) => void
  close: () => void
}) {
  const [source, setSource] = useState<number | null>(() => preferredSignalAccount(value.quoteBroker))
  const existing = new Map(value.contracts.map(row => [row.symbol, row]))
  const configured = value.contracts.some(row => row.symbol !== '*')
  const [scope, setScope] = useState(configured ? 'missing' : 'all')
  const [result, setResult] = useState<ImportResult>()
  const [useDefaultFee, setUseDefaultFee] = useState(false)
  const [pending, setPending] = useState(false)
  const [error, setError] = useState('')
  const request = useRef<AbortController | null>(null)
  useEffect(() => () => request.current?.abort(), [])

  function reset() {
    setResult(undefined)
    setUseDefaultFee(false)
    setError('')
  }

  async function read() {
    if (source == null) return
    const controller = new AbortController()
    request.current = controller
    const options = { signal: controller.signal, timeoutMs: 60000 }
    setPending(true)
    setError('')
    try {
      const rules = await command(source, 'getSimulationRules', {}, options)
      const include = (symbol: string) => scope === 'all' || !existing.get(symbol)?.instrument
      const failed: ImportResult['failed'] = rules.failures.filter(row => include(row.symbol))
      const preview: ContractDraft[] = []
      for (const { symbol, leverage, isolated, tiers, instrument } of rules.rows) {
        if (!include(symbol)) continue
        const row = { symbol, tiers: tiers.map(({ cap, rate, leverage }) => ({ cap, rate, leverage })) }
        const issue = leverage > 0 ? contractError(row, leverage) : '合约杠杆必须为正整数'
        if (issue) {
          failed.push({ symbol, reason: issue, action: '请核对来源账户的合约参数，或手动填写。' })
        } else {
          if (!instrument) throw new Error('来源未提供合约交易规则')
          const { tick, step, minimum, maximum, notional, liquidation, bound } = instrument
          const saved = scope === 'missing' ? existing.get(symbol) : undefined
          preview.push({ ...(saved ?? { ...row, override: { leverage, isolated } }), instrument: { tick, step, minimum, maximum, notional, liquidation, bound } })
        }
      }
      setResult({ preview, failed, hedge: scope === 'all' ? rules.hedge : value.followHedge })
    } catch (cause) {
      if (!controller.signal.aborted) {
        setError(cause instanceof RuntimeError && cause.status === 9
          ? '来源账户未完成查询，请检查连接和流控状态后重试。'
          : shortErrorReason(cause))
      }
    } finally {
      setPending(false)
    }
  }

  const hedge = result?.hedge ?? value.followHedge
  const customFees = scope === 'missing' ? 0 : result?.preview.filter(row => existing.get(row.symbol)?.override?.fee_bps != null).length ?? 0
  const preview = (result?.preview ?? []).map(row => {
    const fee = existing.get(row.symbol)?.override?.fee_bps
    return useDefaultFee || fee == null || !row.override ? row : { ...row, override: { ...row.override, fee_bps: fee } }
  })
  const replaced = scope === 'missing' ? 0 : preview.filter(row => existing.has(row.symbol)).length
  function confirm() {
    for (const row of preview) existing.set(row.symbol, row)
    apply([...existing.values()], hedge)
  }
  const footer = <div className="flex flex-wrap items-center justify-end gap-2 border-t border-line px-5 py-3 text-[13px]">
    <button type="button" className={catalogButton} onClick={close}>取消</button>
    {result && <button type="button" className={catalogButton} onClick={reset}>重新选择</button>}
    <button type="button" className="min-h-9 rounded-[9px] bg-accent-solid px-4 font-medium text-on-accent disabled:opacity-45"
      disabled={source == null || pending || (!!result && !preview.length)} onClick={result ? confirm : read}>
      {result ? '应用到草稿' : pending ? '读取中…' : '读取参数'}
    </button>
  </div>
  return <CenteredModal open title="导入合约参数" widthClassName="w-[620px]" onClose={close} footer={footer}>
    <div className="grid min-w-0 gap-4 py-2 text-sm">
      <fieldset disabled={pending || !!result} className="grid min-w-0 gap-4">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <span className="font-medium">来源账户</span>
          <SignalAccountPicker broker_type={value.quoteBroker} label="来源账户" accountId={source}
            onChange={next => { reset(); setSource(next) }} />
        </div>
        {configured && <div className="flex flex-wrap items-center justify-between gap-2">
          <span className="font-medium">导入范围</span>
          <Segmented radio size="sm" ariaLabel="导入范围" value={scope} onChange={setScope}
            options={[{ value: 'missing', label: '补齐缺失' }, { value: 'all', label: '更新全部' }]} />
        </div>}
      </fieldset>
      <p className="text-xs text-ink-2">{scope === 'missing' ? '添加新合约，补齐已有合约缺失的交易规则。保留已有参数和持仓模式。'
        : '读取所有正在交易的合约，更新交易规则、保证金模式、杠杆、档位和持仓模式。'}新合约使用默认手续费（{value.followFeeBps} bp），保存后不自动同步。</p>
      {pending && <StatementProgress label="正在读取合约参数" />}
      {error && <p role="alert" className="text-warn">{error}</p>}
      {result && <>
        <ImportSummary result={result} />
        {!!replaced && <p className="text-warn">将覆盖 {replaced} 份同名合约的交易规则、保证金模式、杠杆和档位。</p>}
        {!!customFees && <Row label="改用默认手续费" hint={useDefaultFee ? `清除 ${customFees} 个合约的单独费率，包括手动设置` : `保留 ${customFees} 个合约的单独费率`}>
          <Toggle ariaLabel="改用默认手续费" on={useDefaultFee} onClick={() => setUseDefaultFee(!useDefaultFee)} />
        </Row>}
        {!!preview.length && hedge !== value.followHedge && <p className="text-warn">持仓模式将改为{hedge ? '双向' : '单向'}，请核对组合目标和已有持仓。</p>}
        {!!preview.length && <div className="flex max-h-64 min-w-0 flex-col"><ContractList rows={preview} defaults={value} /></div>}
      </>}
    </div>
  </CenteredModal>
}
