import { useEffect, useRef, useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { Segmented } from '@/components/ui/Segmented'
import { StatementProgress } from '@/components/ui/StatementProgress'
import { catalogButton } from '@/features/instrumentCatalog/CatalogDownload'
import { command } from '@/lib/api/runtime'
import type { SimulationRules } from '@/lib/api/runtime/account_pb'
import { shortErrorReason } from '@/lib/errorInfo'
import { SignalAccountPicker } from './SignalAccountPicker'
import { ContractList } from './ContractList'
import { preferredSignalAccount } from './signalAccountSources'
import { contractError, type ContractDraft, type SignalDraft } from './signalData'

type ImportProgress = {
  rules: SimulationRules
  preview: ContractDraft[]
  failed: string[]
  done: number
  elapsedMs: number
}

function remainingTime({ done, elapsedMs, rules }: ImportProgress) {
  if (done < 5) return
  const seconds = Math.ceil(elapsedMs / done * (rules.rows.length - done) / 1000)
  return seconds < 60 ? `${seconds} 秒` : `${Math.floor(seconds / 60)} 分 ${seconds % 60} 秒`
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
  const [progress, setProgress] = useState<ImportProgress>()
  const [pending, setPending] = useState(false)
  const [error, setError] = useState('')
  const request = useRef<AbortController | null>(null)
  useEffect(() => () => request.current?.abort(), [])

  function reset() {
    setProgress(undefined)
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
      let batch = progress
      if (!batch) {
        const rules = await command(source, 'getSimulationRules', {}, options)
        const include = (symbol: string) => scope === 'all' || !existing.has(symbol)
        const failed = rules.missing.filter(include)
        batch = {
          rules: { ...rules, rows: rules.rows.filter(row => include(row.symbol)), missing: failed },
          preview: [], failed, done: 0, elapsedMs: 0,
        }
        setProgress(batch)
      }
      const { rows, instanceId } = batch.rules
      while (batch.done < rows.length) {
        const { symbol, leverage, isolated, tiers } = rows[batch.done]
        const start = performance.now()
        const { feeBps } = await command(source, 'getSimulationFee', { symbol, instanceId }, options)
        const next: ImportProgress = {
          ...batch, done: batch.done + 1, elapsedMs: batch.elapsedMs + (performance.now() - start),
        }
        const row = { symbol, tiers: tiers.map(({ cap, rate, leverage }) => ({ cap, rate, leverage })) }
        if (feeBps != null && feeBps >= 0 && feeBps <= 10000 && leverage > 0 && !contractError(row, leverage)) {
          next.preview = [...batch.preview, { ...row, override: { leverage, isolated, fee_bps: feeBps } }]
        } else {
          next.failed = [...batch.failed, symbol]
        }
        batch = next
        setProgress(batch)
      }
    } catch (cause) {
      if (!controller.signal.aborted) setError(shortErrorReason(cause))
    } finally {
      setPending(false)
    }
  }

  const { preview = [], failed = [], rules } = progress ?? {}
  const total = rules ? rules.rows.length + rules.missing.length : 0
  const processed = preview.length + failed.length
  const complete = !!rules && processed === total
  const symbol = progress?.rules.rows[progress.done]?.symbol
  const remaining = pending && progress && symbol ? remainingTime(progress) : undefined
  const hedge = scope === 'all' && rules ? rules.hedge : value.followHedge
  const replaced = preview.filter(row => existing.has(row.symbol)).length
  function confirm() {
    for (const row of preview) existing.set(row.symbol, row)
    apply([...existing.values()], hedge)
  }
  const footer = <div className="flex flex-wrap items-center justify-end gap-2 border-t border-line px-5 py-3 text-[13px]">
    <button type="button" className={catalogButton} onClick={close}>取消</button>
    {pending ? <button type="button" className={catalogButton} onClick={() => request.current?.abort()}>暂停读取</button>
      : <>
        {progress && <button type="button" className={catalogButton} onClick={reset}>重新选择</button>}
        <button type="button" className="min-h-9 rounded-[9px] bg-accent-solid px-4 font-medium text-on-accent disabled:opacity-45"
          disabled={source == null || (complete && !preview.length)} onClick={complete ? confirm : read}>
          {complete ? '应用到草稿' : progress ? '继续读取' : '读取参数'}
        </button>
      </>}
  </div>
  return <CenteredModal open title="导入合约参数" widthClassName="w-[620px]" onClose={close} footer={footer}>
    <div className="grid min-w-0 gap-4 py-2 text-sm">
      <fieldset disabled={pending || !!progress} className="grid min-w-0 gap-4">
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
      <p className="text-xs text-ink-2">{scope === 'missing' ? '仅补齐正在交易且本地未配置的合约，保留已有参数和持仓模式。'
        : '读取所有正在交易的合约，更新同名合约参数和持仓模式。'}手续费逐个读取，保存后不自动同步。</p>
      {(pending || progress) && <div className="grid min-w-0 gap-2 tabular-nums">
        {!complete && <>
          <div className="flex min-w-0 items-center justify-between gap-2">
            <span className="truncate" title={symbol}>{!pending ? '读取已暂停' : symbol ? `正在读取 ${symbol}` : '正在读取合约列表…'}</span>
            {remaining && <span className="shrink-0 text-xs text-ink-2">预计剩余 {remaining}</span>}
          </div>
          <StatementProgress label="合约参数读取进度" done={processed} total={total} flowing={pending} />
        </>}
        {rules && <div role="status" className="flex justify-between gap-2 text-xs text-ink-2">
          <span>{total ? `已读取 ${processed} / ${total}` : '没有需要导入的合约'}</span>
          {total > 0 && <span>成功 {preview.length} · 失败 {failed.length}</span>}
        </div>}
      </div>}
      {error && <p role="alert" className="text-warn">{error}</p>}
      {complete && <>
        {!!failed.length && <p className="max-h-20 overflow-auto break-words text-xs text-warn">未取得有效参数，保留原设置：{failed.join('、')}</p>}
        {!!replaced && <p className="text-warn">将覆盖 {replaced} 份同名合约参数，包括手动修改。</p>}
        {!!preview.length && hedge !== value.followHedge && <p className="text-warn">持仓模式将改为{hedge ? '双向' : '单向'}，请核对组合目标和已有持仓。</p>}
        {!!preview.length && <div className="max-h-64 overflow-auto"><ContractList rows={preview} defaults={value} /></div>}
      </>}
    </div>
  </CenteredModal>
}
