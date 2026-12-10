import { useState, type ReactNode } from 'react'

import { AccountConfigDialog } from '@/features/account/AccountConfigDialog'
import { LeverageInput } from '@/features/account/LeverageInput'
import { WeightPrecisionInput } from '@/features/account/WeightPrecisionInput'
import { leverageError } from '@/features/account/leverage'
import { leverageSettingsPatch } from '@/features/account/leverageSettings'
import { weightPrecisionError, weightPrecisionPercent } from '@/features/account/weightPrecision'
import type { Account, ChannelCapability } from '@/types/api'

function StepperRow({ id, label, hint, error, children }: {
  id: string
  label: string
  hint?: string
  error: string | null
  children: ReactNode
}) {
  return <div className="grid items-center gap-x-5 gap-y-2 py-3 first:pt-0 last:pb-0 @min-[23rem]:grid-cols-[minmax(0,1fr)_auto]">
    <div className="space-y-1">
      <label htmlFor={id} className="block text-sm text-ink-1">{label}</label>
      {(error || hint) && <p id={`${id}-help`} className={`text-xs ${error ? 'text-warn' : 'text-ink-3'}`}>{error ?? hint}</p>}
    </div>
    {children}
  </div>
}

export function AccountLeverageDialog({ accountId, account, channel, onClose, onSaved }: {
  accountId: number
  account: Account
  channel: ChannelCapability
  onClose: () => void
  onSaved: (updated: Account) => void
}) {
  const [baseline] = useState(account)
  const [long, setLong] = useState(String(baseline.long_leverage ?? ''))
  const [short, setShort] = useState(String(baseline.short_leverage ?? ''))
  const [precision, setPrecision] = useState(String(baseline.weight_precision))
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
      accountId={accountId}
      accountName={account.name}
      title="杠杆设置"
      patch={longError || shortError || precisionError ? null : patch}
      onClose={onClose}
      onSaved={onSaved}
    >
      <div className="@container divide-y divide-line">
        <StepperRow id="account-settings-long" label={channel.ui.long_leverage_label} error={longError}>
          <div className="w-56 max-w-full">
            <LeverageInput id="account-settings-long" value={long} onChange={setLong} limits={channel.leverage}
              invalid={!!longError} describedBy={longError ? 'account-settings-long-help' : undefined} />
          </div>
        </StepperRow>
        {showShort && <StepperRow id="account-settings-short" label={channel.ui.short_leverage_label} hint="0 = 不做空" error={shortError}>
          <div className="w-56 max-w-full">
            <LeverageInput id="account-settings-short" value={short} onChange={setShort} limits={channel.leverage}
              invalid={!!shortError} describedBy="account-settings-short-help" />
          </div>
        </StepperRow>}
        <StepperRow id="account-settings-precision" label="权重精度" error={precisionError}
          hint={precisionError ? undefined : `权重最小变化 ${weightPrecisionPercent(precision)}`}>
          <WeightPrecisionInput id="account-settings-precision" value={precision} onChange={setPrecision}
            invalid={!!precisionError} describedBy="account-settings-precision-help" />
        </StepperRow>
      </div>
    </AccountConfigDialog>
  )
}
