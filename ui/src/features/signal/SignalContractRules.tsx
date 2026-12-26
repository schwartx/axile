import { CircleHelp } from 'lucide-react'
import { useState } from 'react'
import { DurationInput } from '@/components/ui/DurationInput'
import { ProductRules } from './ProductRules'
import { Segmented } from '@/components/ui/Segmented'
import { StepperNumberInput } from '@/components/ui/StepperNumberInput'
import { Tooltip } from '@/components/ui/Tooltip'
import { Row } from '@/features/account/editUi'
import { SignalAccountPicker } from './SignalAccountPicker'
import { SignalMarginTiers } from './SignalMarginTiers'
import { parameterSource, type SignalDraft } from './signalData'

type Props = {
  value: SignalDraft
  onChange: (patch: Partial<SignalDraft>) => void
  error?: string
  domestic: boolean
}

function MarginSettings({ value, onChange }: Pick<Props, 'value' | 'onChange'>) {
  const [last, setLast] = useState(value.followLeverage ?? '1')
  const manual = value.independentParameters && value.followAccountId == null
  const custom = value.followLeverage !== null
  const leverage = Number(value.followLeverage)
  const valid = Number.isSafeInteger(leverage) && leverage >= 1
  return <>
    <Row label="保证金模式">
      <Segmented radio size="sm" ariaLabel="保证金模式" value={value.followMarginMode}
        options={[...(manual ? [] : [{ value: 'account' as const, label: '按合约' }]), { value: 'cross', label: '全仓' }, { value: 'isolated', label: '逐仓' }]}
        onChange={followMarginMode => onChange({ followMarginMode })} />
    </Row>
    <Row label="合约杠杆">
      <div className="flex flex-wrap items-center justify-end gap-2">
        {!manual && <Segmented radio size="sm" ariaLabel="合约杠杆" value={custom ? 'custom' : 'account'}
          options={[{ value: 'account', label: '按合约' }, { value: 'custom', label: '统一设置' }]}
          onChange={mode => onChange({ followLeverage: mode === 'custom' ? last : null })} />}
        {custom && <StepperNumberInput ariaLabel="合约杠杆倍数" size="sm" unit="倍" step={1} min={1}
          value={value.followLeverage!} invalid={!valid} displayValue={valid ? leverage : undefined} selectOnFocus
          onChange={next => { setLast(next); onChange({ followLeverage: next }) }} />}
      </div>
    </Row>
    {manual && <SignalMarginTiers value={value} onChange={onChange} />}
  </>
}

function FuturesSettings({ value, onChange }: Pick<Props, 'value' | 'onChange'>) {
  return <>
    <Row label="执行超时">
      <DurationInput ariaLabel="执行超时" value={value.executionTimeout} min={1} step={30} size="sm"
        onChange={executionTimeout => onChange({ executionTimeout })} />
    </Row>
    <Row label="平仓顺序">
      <Segmented radio size="sm" ariaLabel="平仓顺序"
        value={value.followTodayFirst ? 'today' : 'previous'}
        options={[{ value: 'previous', label: '先平昨' }, { value: 'today', label: '先平今' }]}
        onChange={mode => onChange({ followTodayFirst: mode === 'today' })} />
    </Row>
    {value.followHedge && <Row label="双向保证金">
      <Segmented radio size="sm" ariaLabel="双向保证金"
        value={value.followSingleMargin ? 'single' : 'both'}
        options={[{ value: 'both', label: '双向相加' }, { value: 'single', label: '取较大一侧' }]}
        onChange={mode => onChange({ followSingleMargin: mode === 'single' })} />
    </Row>}
  </>
}

export function SignalParameterFields({ value, onChange, domestic }: Omit<Props, 'error'>) {
  const local = value.followAccountId == null
  return <>
    <Row label="合约参数来源" hint={local && (domestic || value.independentParameters) ? '本地模拟' : '只读查询'} top>
      <SignalAccountPicker label="合约参数来源" broker_type={value.quoteBroker}
        alternative={domestic || value.independentParameters ? '独立配置' : undefined}
        accountId={value.followAccountId} showConnection
        onChange={id => { if (id !== value.followAccountId) onChange(parameterSource(id, value.independentParameters)) }} />
    </Row>
    {domestic && local && <Row label="品种参数" hint="模拟时读取本地规则"><ProductRules /></Row>}
    {!domestic && <MarginSettings value={value} onChange={onChange} />}
  </>
}

export function SignalContractRules({ value, onChange, error, domestic }: Props) {
  const help = domestic
    ? '独立配置时，同品种各月份合约共用本地参数。选择来源账户时，按实际合约查询来源账户的保证金和手续费。'
    : '独立配置使用手填档位。选择来源账户时可沿用账户设置。合约杠杆决定模拟保证金，组合杠杆决定目标仓位。设置只影响模拟，持仓期间请保持保证金模式不变。'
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
    <SignalParameterFields value={value} onChange={onChange} domestic={domestic} />
    <Row label="持仓模式">
      <Segmented radio size="sm" ariaLabel="持仓模式" value={value.followHedge ? 'hedge' : 'net'}
        options={[{ value: 'net', label: '单向' }, { value: 'hedge', label: '双向' }]}
        onChange={mode => onChange({ followHedge: mode === 'hedge' })} />
    </Row>
    {domestic && <FuturesSettings value={value} onChange={onChange} />}
    {error && <p role="alert" className="mt-2 text-sm text-warn">{error}</p>}
    <p className="mt-2 text-[13px] text-ink-2">{value.followHedge
      ? '组合目标用 合约:LONG 和 合约:SHORT，数量均填正数。'
      : '组合目标用正数表示多仓，负数表示空头。'}</p>
  </section>
}
