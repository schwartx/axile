import type { ReactNode } from 'react'
import { SignalManualAssets } from './SignalManualAssets'
import type { SignalAccountErrors, SignalDraft } from './signalData'

export function SignalAssetsSetup({ value, errors, showErrors, market, heading, footer, onChange }: {
  value: SignalDraft
  errors: SignalAccountErrors
  showErrors: boolean
  market: string
  heading: ReactNode
  footer: ReactNode
  onChange: (patch: Partial<SignalDraft>) => void
}) {
  return <div className="flex min-h-0 min-w-0 flex-1 flex-col gap-3">
    {heading}
    <div className="min-h-0 flex-1 overflow-y-auto [scrollbar-gutter:stable]">
      <SignalManualAssets value={value} stockFollow={market === 'cn_stock'} domestic={market === 'cn_futures'} errors={showErrors ? errors : undefined} onChange={onChange} />
    </div>
    {footer}
  </div>
}
