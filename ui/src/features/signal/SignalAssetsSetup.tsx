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
  return <div className="@container flex min-h-0 min-w-0 flex-1 flex-col gap-3">
    <div className="quiet-scrollbar -mr-8 min-h-0 flex-1 overflow-y-auto">
      <div className="grid w-[100cqw] gap-3">
        {heading}
        <SignalManualAssets value={value} stockFollow={market === 'cn_stock'} domestic={market === 'cn_futures'} errors={showErrors ? errors : undefined} onChange={onChange} />
      </div>
    </div>
    {footer}
  </div>
}
