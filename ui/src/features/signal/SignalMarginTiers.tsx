import { Plus, Trash2 } from 'lucide-react'
import { useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { Segmented } from '@/components/ui/Segmented'
import { StepperNumberInput } from '@/components/ui/StepperNumberInput'
import { Row, TEXT, Toggle } from '@/features/account/editUi'
import { catalogButton } from '@/features/instrumentCatalog/CatalogDownload'
import { amount, contractError, marginError, type ContractDraft, type MarginDraft, type SignalDraft } from './signalData'

export function MarginFields({ value, onChange, defaultFee }: {
  value: MarginDraft
  onChange: (patch: Partial<MarginDraft>) => void
  defaultFee?: string
}) {
  const leverage = Number(value.followLeverage)
  const valid = Number.isSafeInteger(leverage) && leverage >= 1
  const prefix = defaultFee == null ? '默认' : ''
  return <>
    <Row label={prefix + '保证金模式'}>
      <Segmented radio size="sm" ariaLabel="保证金模式" value={value.followMarginMode}
        options={[{ value: 'cross', label: '全仓' }, { value: 'isolated', label: '逐仓' }]}
        onChange={followMarginMode => onChange({ followMarginMode })} />
    </Row>
    <Row label={prefix + '合约杠杆'}>
      <StepperNumberInput ariaLabel="合约杠杆倍数" size="sm" unit="倍" step={1} min={1}
        value={value.followLeverage} invalid={!valid} displayValue={valid ? leverage : undefined} selectOnFocus
        onChange={followLeverage => onChange({ followLeverage })} />
    </Row>
    <Row label={prefix + '手续费'} hint={defaultFee == null ? '开仓和平仓均收取' : '留空使用默认手续费'}>
      <label className="flex items-center gap-2 text-sm text-ink-2">
        <input className={TEXT + ' max-w-28 text-right'} aria-label="模拟手续费" inputMode="decimal"
          placeholder={defaultFee} value={value.followFeeBps} onChange={e => onChange({ followFeeBps: e.target.value })} />bp
      </label>
    </Row>
  </>
}

const emptyTier = { cap: '', percent: '', leverage: '' }
const fields = [['cap', '名义价值上限'], ['percent', '维持保证金率 (%)'], ['leverage', '最高杠杆 (倍)']] as const

export function SignalMarginTiers({ value, contract, apply, close }: {
  value: SignalDraft
  contract?: ContractDraft
  apply: (rows: ContractDraft[]) => void
  close: () => void
}) {
  const initial = contract?.override
  const [code, setCode] = useState(contract?.symbol ?? '')
  const [custom, setCustom] = useState(!!initial)
  const [margin, setMargin] = useState<MarginDraft>(initial ? {
    followLeverage: String(initial.leverage), followFeeBps: String(initial.fee_bps ?? ''),
    followMarginMode: initial.isolated ? 'isolated' : 'cross',
  } : { ...value, followFeeBps: '' })
  const [rows, setRows] = useState(() => contract?.tiers.map(t => ({
    cap: String(t.cap), percent: String(Number((t.rate * 100).toPrecision(15))), leverage: String(t.leverage),
  })) ?? [emptyTier])
  const [submitted, setSubmitted] = useState(false)
  const symbol = code.trim()
  const own = custom && symbol !== '*'
  const fee = margin.followFeeBps.trim()
  const next: ContractDraft = {
    symbol,
    instrument: contract?.symbol === symbol ? contract.instrument : undefined,
    override: own ? { leverage: Number(margin.followLeverage), isolated: margin.followMarginMode === 'isolated', fee_bps: fee ? amount(fee) : undefined } : undefined,
    tiers: rows.map(t => ({ cap: amount(t.cap), rate: amount(t.percent) / 100, leverage: Number(t.leverage) })),
  }
  const issue = value.contracts.some(item => item !== contract && item.symbol === symbol)
    ? '该合约已有参数，请直接编辑'
    : (own && marginError({ ...margin, followFeeBps: fee || value.followFeeBps })) || contractError(next, Number(value.followLeverage))
  function submit() {
    setSubmitted(true)
    if (!issue) apply(contract ? value.contracts.map(item => item === contract ? next : item) : [...value.contracts, next])
  }
  const footer = <div className="flex flex-wrap items-center justify-end gap-2 border-t border-line px-5 py-3 text-[13px]">
    {submitted && issue && <p role="alert" className="w-full text-sm text-warn">{issue}</p>}
    {contract && <button type="button" className="mr-auto text-warn" onClick={() => apply(value.contracts.filter(item => item !== contract))}>移除参数</button>}
    <button type="button" className={catalogButton} onClick={close}>取消</button>
    <button type="button" className="min-h-9 rounded-[9px] bg-accent-solid px-4 font-medium text-on-accent" onClick={submit}>应用</button>
  </div>
  return <CenteredModal open title={contract ? '编辑合约参数' : '添加合约参数'} widthClassName="w-[620px]" onClose={close} footer={footer}>
    <Row label="合约代码">
      <input aria-label="合约代码" className={TEXT + ' max-w-44'} placeholder="合约代码或 *" value={code}
        onChange={e => setCode(e.target.value.toUpperCase())} />
    </Row>
    {symbol !== '*' && <Row label="使用默认值" hint="保证金模式、杠杆和手续费">
      <Toggle ariaLabel="使用默认值" on={!custom} onClick={() => setCustom(!custom)} />
    </Row>}
    {own && <MarginFields defaultFee={value.followFeeBps} value={margin} onChange={patch => setMargin({ ...margin, ...patch })} />}
    <div className="@container grid gap-2 py-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h3 className="text-sm font-medium">维持保证金档位</h3>
        <button type="button" className={catalogButton} onClick={() => setRows([...rows, emptyTier])}>
          <Plus size={14} aria-hidden />添加档位
        </button>
      </div>
      <p className="text-xs text-ink-2">按合约计价币种填写上限，从低到高排列。模拟强平按所填档位计算。</p>
      {rows.map((row, i) => <div key={i} className="grid min-w-0 grid-cols-[1fr_auto] items-end gap-1">
        <div className="grid min-w-0 gap-2 @min-[26rem]:grid-cols-3">
          {fields.map(([key, label]) => <label key={key} className="grid min-w-0 gap-1 text-xs text-ink-2">
            <span className={i ? '@min-[26rem]:sr-only' : ''}>{label}</span>
            <input className={TEXT + ' min-w-0 text-right text-ink-1'} aria-label={`第${i + 1}档${label}`}
              inputMode="decimal" value={row[key]} autoComplete="off"
              onChange={e => setRows(rows.map((item, index) => index === i ? { ...row, [key]: e.target.value } : item))} />
          </label>)}
        </div>
        <button type="button" aria-label={`删除第${i + 1}档`} disabled={rows.length === 1}
          className="grid size-10 place-items-center rounded-md text-ink-2 hover:bg-fill disabled:opacity-40"
          onClick={() => setRows(rows.filter((_, index) => index !== i))}>
          <Trash2 size={15} aria-hidden />
        </button>
      </div>)}
    </div>
  </CenteredModal>
}
