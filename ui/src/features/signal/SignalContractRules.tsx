import { CircleHelp } from 'lucide-react'
import { useState } from 'react'
import { DurationInput } from '@/components/ui/DurationInput'
import { Segmented } from '@/components/ui/Segmented'
import { StepperNumberInput } from '@/components/ui/StepperNumberInput'
import { Tooltip } from '@/components/ui/Tooltip'
import { Row } from '@/features/account/editUi'
import { SignalAccountPicker } from './SignalAccountPicker'
import type { SignalDraft } from './signalData'

type Props = {
  value: SignalDraft
  onChange: (patch: Partial<SignalDraft>) => void
  error?: string
  domestic: boolean
}

function MarginSettings({ value, onChange }: Pick<Props, 'value' | 'onChange'>) {
  const [last, setLast] = useState(value.followLeverage ?? '1')
  const custom = value.followLeverage !== null
  const leverage = Number(value.followLeverage)
  const valid = Number.isSafeInteger(leverage) && leverage >= 1
  return <>
    <Row label="保证金模式">
      <Segmented radio size="sm" ariaLabel="保证金模式" value={value.followMarginMode}
        options={[{ value: 'account', label: '按合约' }, { value: 'cross', label: '全仓' }, { value: 'isolated', label: '逐仓' }]}
        onChange={followMarginMode => onChange({ followMarginMode })} />
    </Row>
    <Row label="合约杠杆">
      <div className="flex flex-wrap items-center justify-end gap-2">
        <Segmented radio size="sm" ariaLabel="合约杠杆" value={custom ? 'custom' : 'account'}
          options={[{ value: 'account', label: '按合约' }, { value: 'custom', label: '统一设置' }]}
          onChange={mode => onChange({ followLeverage: mode === 'custom' ? last : null })} />
        {custom && <StepperNumberInput ariaLabel="合约杠杆倍数" size="sm" unit="倍" step={1} min={1}
          value={value.followLeverage!} invalid={!valid} displayValue={valid ? leverage : undefined} selectOnFocus
          onChange={next => { setLast(next); onChange({ followLeverage: next }) }} />}
      </div>
    </Row>
  </>
}

function FuturesSettings({ value, onChange }: Pick<Props, 'value' | 'onChange'>) {
  const saved = !value.followAccountId && Object.keys(value.followContracts).length > 0
  const inherit = saved ? [{ value: 'saved' as const, label: '按合约' }] : []
  return <>
    {value.followAccountId != null && <Row label="取数与计算超时" hint="首次查询受柜台限频">
      <DurationInput ariaLabel="取数与计算超时" value={value.executionTimeout} min={1} step={30} size="sm"
        onChange={executionTimeout => onChange({ executionTimeout })} />
    </Row>}
    <Row label="平仓顺序">
      <Segmented radio size="sm" ariaLabel="平仓顺序"
        value={saved && value.followTodayFirst === null ? 'saved' : value.followTodayFirst ? 'today' : 'previous'}
        options={[...inherit, { value: 'previous', label: '先平昨' }, { value: 'today', label: '先平今' }]}
        onChange={mode => onChange({ followTodayFirst: mode === 'saved' ? null : mode === 'today' })} />
    </Row>
    {value.followHedge && <Row label="双向保证金">
      <Segmented radio size="sm" ariaLabel="双向保证金"
        value={saved && value.followSingleMargin === null ? 'saved' : value.followSingleMargin ? 'single' : 'both'}
        options={[...inherit, { value: 'both', label: '双向相加' }, { value: 'single', label: '取较大一侧' }]}
        onChange={mode => onChange({ followSingleMargin: mode === 'saved' ? null : mode === 'single' })} />
    </Row>}
  </>
}

export function SignalContractRules({ value, onChange, error, domestic }: Props) {
  const count = Object.keys(value.followContracts).length
  const alternative = count ? `已保存的参数（${count}）` : value.quoteKind === 'custom' ? '由行情函数提供' : undefined
  const help = domestic
    ? '计算时复用 CTP 账户，按持仓和目标自动查询保证金与手续费。已有合约资料直接复用，缺失时自动补查。主动断开的账户需手动重连。'
    : '按合约沿用参数账户的设置。合约杠杆决定模拟保证金，组合杠杆决定目标仓位。设置只影响模拟，持仓期间请保持保证金模式不变。'
  return <section aria-label="合约模拟" className="min-w-0 border-t border-line pt-4">
    <div className="flex items-center gap-1.5">
      <h2 className="text-base font-semibold text-ink-1">合约模拟</h2>
      <Tooltip content={help} arrow>
        <button type="button" aria-label="合约参数说明" onClick={event => event.currentTarget.focus()}
          className="inline-flex size-6 cursor-help items-center justify-center rounded text-ink-3 hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent">
          <CircleHelp size={14} aria-hidden />
        </button>
      </Tooltip>
    </div>
    <Row label="参数账户" hint="只读查询" top>
      <SignalAccountPicker label="合约参数账户" channel={domestic ? 'ctp' : value.quoteChannel}
        accountId={value.followAccountId} alternative={alternative} showConnection={domestic}
        onChange={followAccountId => onChange({ followAccountId })} />
    </Row>
    <Row label="持仓模式">
      <Segmented radio size="sm" ariaLabel="持仓模式" value={value.followHedge ? 'hedge' : 'net'}
        options={[{ value: 'net', label: '单向' }, { value: 'hedge', label: '双向' }]}
        onChange={mode => onChange({ followHedge: mode === 'hedge' })} />
    </Row>
    {domestic ? <FuturesSettings value={value} onChange={onChange} /> : <MarginSettings value={value} onChange={onChange} />}
    {error && <p role="alert" className="mt-2 text-sm text-warn">{error}</p>}
    <p className="mt-2 text-[13px] text-ink-2">{value.followHedge
      ? '组合目标用 合约:LONG 和 合约:SHORT，数量均填正数。'
      : '组合目标用正数表示多仓，负数表示空头。'}</p>
  </section>
}
