import { useId } from 'react'
import { InkRewrite } from '@/components/ui/InkRewrite'
import { LeverageInput } from '@/features/account/LeverageInput'
import { leverageError, type LeverageLimits } from '@/features/account/leverage'
import type { BrokerCapability } from '@/types/api'

export function SignalLeverageFields({ limits, ui, value, onChange }: {
  limits: LeverageLimits
  ui: Pick<BrokerCapability['ui'], 'show_short_leverage' | 'long_leverage_label' | 'short_leverage_label'>
  value: { long: string; short: string }
  onChange: (value: { long: string; short: string }) => void
}) {
  const id = useId()
  const showShort = ui.show_short_leverage

  function field(side: 'long' | 'short') {
    const inputId = `${id}-${side}`
    const error = side === 'short' && !showShort ? null : leverageError(value[side], limits)
    // 两个 14rem 控件和间距能并排时，做空栏保持展开后的宽度，避免收放时挤压按钮。
    return <div className={`grid min-w-0 content-start gap-1 ${side === 'short' ? '@min-[29rem]:w-[calc(50cqw-0.5rem)]' : ''}`}>
      <label htmlFor={inputId} className="flex min-w-0 text-[14px] text-ink-2">
        <InkRewrite text={side === 'long' ? ui.long_leverage_label : ui.short_leverage_label} />
      </label>
      <LeverageInput id={inputId} limits={limits} value={value[side]}
        invalid={Boolean(error)} describedBy={error ? `${inputId}-error` : `${id}-help`}
        onChange={(next) => onChange({ ...value, [side]: next })} />
      {error && <p id={`${inputId}-error`} className="text-[13px] text-warn">{error}</p>}
    </div>
  }

  const layout = showShort
    ? 'grid-rows-[max-content_1fr] gap-y-2 @min-[29rem]:grid-cols-[1fr_1fr] @min-[29rem]:gap-x-4'
    : 'grid-rows-[max-content_0fr] gap-0 @min-[29rem]:grid-cols-[2fr_0fr]'
  return <div className="@container grid gap-2">
    <div className={`grid @min-[29rem]:grid-rows-none transition-[grid-template-columns,grid-template-rows,gap] duration-[280ms] ease-[cubic-bezier(.4,0,.2,1)] motion-reduce:transition-none ${layout}`}>
      {field('long')}
      <div inert={!showShort}
        className={`min-h-0 min-w-0 overflow-clip transition-opacity duration-[180ms] motion-reduce:transition-none ${showShort ? 'delay-[80ms] opacity-100' : 'opacity-0'}`}>
        {field('short')}
      </div>
    </div>
    <p id={`${id}-help`} className="text-[13px] text-ink-3">供组合函数读取，目标数量由函数决定。</p>
  </div>
}
