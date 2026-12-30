import { ChevronRight } from 'lucide-react'
import { useEffect, useId, useRef, useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { Segmented } from '@/components/ui/Segmented'
import { StatementProgress } from '@/components/ui/StatementProgress'
import { catalogButton } from '@/features/instrumentCatalog/CatalogDownload'
import { command, RuntimeError } from '@/lib/api/runtime'
import type { SimulationFailure, SimulationRules } from '@/lib/api/runtime/account_pb'
import { shortErrorReason } from '@/lib/errorInfo'
import { SignalAccountPicker } from './SignalAccountPicker'
import { ContractList } from './ContractList'
import { preferredSignalAccount } from './signalAccountSources'
import { contractError, type ContractDraft, type SignalDraft } from './signalData'

type ImportProgress = {
  rules: SimulationRules
  preview: ContractDraft[]
  failed: Pick<SimulationFailure, 'symbol' | 'reason' | 'action'>[]
  done: number
  elapsedMs: number
}

function remainingTime({ done, elapsedMs, rules }: ImportProgress) {
  if (done < 5) return
  const seconds = Math.ceil(elapsedMs / done * (rules.rows.length - done) / 1000)
  return seconds < 60 ? `${seconds} 秒` : `${Math.floor(seconds / 60)} 分 ${seconds % 60} 秒`
}

function ImportSummary({ progress }: { progress: ImportProgress }) {
  const [expanded, setExpanded] = useState(false)
  const id = useId()
  const { failed, preview, rules } = progress
  const total = rules.rows.length + rules.failures.length
  if (!total) return <p role="status" className="text-xs text-ink-2">没有需要导入的合约</p>
  return <div className="min-w-0 text-xs text-ink-2">
    <div className="flex items-center justify-between gap-2">
      <span role="status">已读取 {preview.length + failed.length} / {total}</span>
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
        const failed = rules.failures.filter(row => include(row.symbol))
        batch = {
          rules: { ...rules, rows: rules.rows.filter(row => include(row.symbol)), failures: failed },
          preview: [], failed, done: 0, elapsedMs: 0,
        }
        setProgress(batch)
      }
      const { rows, instanceId } = batch.rules
      while (batch.done < rows.length) {
        const { symbol, leverage, isolated, tiers } = rows[batch.done]
        const start = performance.now()
        const { feeBps, failure } = await command(source, 'getSimulationFee', { symbol, instanceId }, options)
        const next: ImportProgress = {
          ...batch, done: batch.done + 1, elapsedMs: batch.elapsedMs + (performance.now() - start),
        }
        const row = { symbol, tiers: tiers.map(({ cap, rate, leverage }) => ({ cap, rate, leverage })) }
        const issue = leverage > 0 ? contractError(row, leverage) : '合约杠杆必须为正整数'
        if (failure) {
          next.failed = [...batch.failed, failure]
        } else if (issue || feeBps == null || !(feeBps >= 0 && feeBps <= 10000)) {
          next.failed = [...batch.failed, {
            symbol, reason: issue ?? '未取得 0 到 10000 bp 范围内的手续费',
            action: '请核对来源账户的合约参数，或手动填写。',
          }]
        } else {
          next.preview = [...batch.preview, { ...row, override: { leverage, isolated, fee_bps: feeBps } }]
        }
        batch = next
        setProgress(batch)
      }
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

  const { preview = [], failed = [], rules } = progress ?? {}
  const total = rules ? rules.rows.length + rules.failures.length : 0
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
        {progress && <ImportSummary progress={progress} />}
      </div>}
      {error && <p role="alert" className="text-warn">{symbol ? `${symbol} 手续费读取中断，` : '合约列表读取中断，'}{error}</p>}
      {complete && <>
        {!!replaced && <p className="text-warn">将覆盖 {replaced} 份同名合约参数，包括手动修改。</p>}
        {!!preview.length && hedge !== value.followHedge && <p className="text-warn">持仓模式将改为{hedge ? '双向' : '单向'}，请核对组合目标和已有持仓。</p>}
        {!!preview.length && <div className="flex max-h-64 min-w-0 flex-col"><ContractList rows={preview} defaults={value} /></div>}
      </>}
    </div>
  </CenteredModal>
}
