import { ChevronRight, CircleHelp, Download, Plus } from 'lucide-react'
import { useState } from 'react'
import { Tooltip } from '@/components/ui/Tooltip'
import { catalogButton } from '@/features/instrumentCatalog/CatalogDownload'
import { useBrokerDescriptor } from '@/stores/brokers'
import { ContractList } from './ContractList'
import { MarginFields, SignalMarginTiers } from './SignalMarginTiers'
import { SignalRuleImport } from './SignalRuleImport'
import { marginError, type ContractDraft, type SignalDraft } from './signalData'

type Dialog = 'import' | 'add' | ContractDraft

export function SignalContracts({ value, onChange }: {
  value: SignalDraft
  onChange: (patch: Partial<SignalDraft>) => void
}) {
  const [dialog, setDialog] = useState<Dialog | null>(null)
  const canImport = useBrokerDescriptor(value.quoteBroker)?.simulation_import
  function apply(contracts: ContractDraft[], followHedge = value.followHedge) {
    onChange({ contracts, followHedge })
    setDialog(null)
  }
  return <>
    <details className="group shrink-0 border-b border-line">
      <summary className="flex min-h-11 cursor-pointer list-none flex-wrap items-center justify-between gap-2 py-2 text-sm font-medium focus-visible:outline-accent">
        默认参数
        <span className="flex items-center gap-2 text-[13px] font-normal text-ink-2">
          {marginError(value) ? <span className="text-warn">请检查默认参数</span>
            : `${value.followMarginMode === 'isolated' ? '逐仓' : '全仓'} · ${value.followLeverage}× · ${value.followFeeBps} bp`}
          <ChevronRight size={15} aria-hidden className="transition-transform duration-200 group-open:rotate-90 motion-reduce:transition-none" />
        </span>
      </summary>
      <p className="text-xs text-ink-3">仅用于未单独设置保证金模式、杠杆和手续费的合约。</p>
      <MarginFields defaults value={value} onChange={onChange} />
    </details>
    <div className="flex flex-wrap items-center justify-between gap-2 pb-2 pt-4">
      <div className="flex items-center gap-1">
        <h3 className="text-sm font-semibold">合约参数</h3>
        <Tooltip content="每个合约可单独设置保证金模式、杠杆和手续费。未单独配置的合约使用默认值和通用档位（*）。" arrow>
          <button type="button" aria-label="合约参数适用范围" className="grid size-6 place-items-center rounded text-ink-3 hover:text-ink-1">
            <CircleHelp size={14} aria-hidden />
          </button>
        </Tooltip>
      </div>
      <div className="flex gap-2">
        {canImport && <button type="button" className={catalogButton} onClick={() => setDialog('import')}>
          <Download size={14} aria-hidden />导入参数
        </button>}
        <button type="button" className={catalogButton} onClick={() => setDialog('add')}>
          <Plus size={14} aria-hidden />添加
        </button>
      </div>
    </div>
    {value.contracts.length
      ? <ContractList rows={value.contracts} defaults={value} edit={setDialog} />
      : <p className="border-y border-line py-6 text-center text-sm text-ink-3">暂无合约参数，可添加合约或通用档位（*）</p>}
    {dialog === 'import' ? <SignalRuleImport value={value} apply={apply} close={() => setDialog(null)} />
      : dialog && <SignalMarginTiers value={value} contract={dialog === 'add' ? undefined : dialog}
          apply={apply} close={() => setDialog(null)} />}
  </>
}
