import { useState, type ReactNode } from 'react'

import { AccountConfigDialog } from '@/features/account/AccountConfigDialog'
import { LeverageInput } from '@/features/account/LeverageInput'
import { WeightPrecisionInput } from '@/features/account/WeightPrecisionInput'
import { leverageError } from '@/features/account/leverage'
import { leverageSettingsPatch } from '@/features/account/leverageSettings'
import { weightPrecisionError, weightPrecisionPercent } from '@/features/account/weightPrecision'
import type { Account, ChannelCapability } from '@/types/api'

function StepperRow({ id, label, hint, error, stacked = false, children }: {
  id: string
  label: string
  hint?: string
  stacked?: boolean
  error: string | null
  children: ReactNode
}) {
  return <div data-setting={label} role="group" aria-labelledby={`${id}-label`} className={stacked ? "flex min-w-0 flex-col gap-2" : "grid items-center gap-x-6 gap-y-2 @min-[28rem]:grid-cols-[minmax(0,1fr)_auto]"}>
    <div className={stacked ? "contents" : "min-w-0 space-y-1"}>
      <label id={`${id}-label`} htmlFor={id} className="block text-[15px] font-medium leading-6 text-ink-1">{label}</label>
      {(error || hint) && <p id={`${id}-help`} className={`order-last text-[13px] leading-5 ${error ? 'text-warn' : 'text-ink-3'}`}>{error ?? hint}</p>}
    </div>
    <div className={stacked ? "w-56 max-w-full" : "justify-self-start @min-[28rem]:justify-self-end"}>{children}</div>
  </div>
}

export function AccountLeverageDialog({ accountId, account, channel, onSavingChange, onSaved }: {
  accountId: number
  account: Account
  channel: ChannelCapability
  onSavingChange?: (saving: boolean) => void
  onSaved: (updated: Account) => void
}) {
  const [baseline, setBaseline] = useState(account)
  const [long, setLong] = useState(String(baseline.long_leverage ?? ''))
  const [short, setShort] = useState(String(baseline.short_leverage ?? ''))
  const [precision, setPrecision] = useState(String(baseline.weight_precision))
  const reset = (value: Account) => {
    setLong(String(value.long_leverage ?? ''))
    setShort(String(value.short_leverage ?? ''))
    setPrecision(String(value.weight_precision))
  }
  const saved = (updated: Account) => {
    setBaseline(updated)
    reset(updated)
    onSaved(updated)
  }
  const showShort = channel.ui.show_short_leverage
  const longError = leverageError(long, { ...channel.leverage, allowEmpty: baseline.long_leverage == null })
  const shortError = showShort
    ? leverageError(short, { ...channel.leverage, allowEmpty: baseline.short_leverage == null })
    : null
  const precisionError = weightPrecisionError(precision)
  const patch = leverageSettingsPatch(baseline, {
    long_leverage: long.trim() ? Number(long) : null,
    short_leverage: showShort && short.trim() ? Number(short) : null,
    weight_precision: Number(precision),
  })

  return (
    <AccountConfigDialog
      revision={account.config_revision}
      accountId={accountId}
      title="杠杆和权重"
      hideActionsWhenClean
      dirty={Boolean(longError || shortError || precisionError) || Object.keys(patch).length > 0}
      patch={longError || shortError || precisionError ? null : patch}
      onSavingChange={onSavingChange} onReset={() => reset(baseline)}
      onSaved={saved}
    >
      <div className="@container space-y-6">
        <div className={showShort ? "grid items-start gap-5 @min-[30rem]:grid-cols-2" : undefined}>
          <StepperRow stacked={showShort} id="account-settings-long" label={channel.ui.long_leverage_label} error={longError}
            hint={`可设 ${channel.leverage.min}–${channel.leverage.max} 倍，每次微调 ${channel.leverage.step} 倍。`}>
            <div className={showShort ? undefined : "w-56 max-w-full"}>
              <LeverageInput id="account-settings-long" value={long} onChange={setLong} limits={channel.leverage}
                invalid={!!longError} describedBy="account-settings-long-help" />
            </div>
          </StepperRow>
          {showShort && <StepperRow stacked id="account-settings-short" label={channel.ui.short_leverage_label} hint={channel.leverage.min === 0 ? '设为 0 时不做空。' : undefined} error={shortError}>
            <LeverageInput id="account-settings-short" value={short} onChange={setShort} limits={channel.leverage}
                invalid={!!shortError} describedBy={shortError || channel.leverage.min === 0 ? 'account-settings-short-help' : undefined} />
          </StepperRow>}
        </div>
        <StepperRow stacked id="account-settings-precision" label="权重精度" error={precisionError}
          hint={precisionError ? undefined : `权重最小变化 ${weightPrecisionPercent(precision)}`}>
          <WeightPrecisionInput id="account-settings-precision" value={precision} onChange={setPrecision}
            invalid={!!precisionError} describedBy="account-settings-precision-help" />
        </StepperRow>
      </div>
    </AccountConfigDialog>
  )
}
