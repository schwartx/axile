import type { ReactNode } from 'react'

export function AdvancedSettingSection({ title, children }: { title: string; children: ReactNode }) {
  return <section data-setting={title}>
    <h2 className="mb-1 text-[15px] font-semibold leading-6 text-ink-1">{title}</h2>
    <div className="divide-y divide-line">{children}</div>
  </section>
}

export function AdvancedSettingRow({ label, description, children }: {
  label: string
  description?: ReactNode
  children: ReactNode
}) {
  return <div data-setting={label} className="grid min-w-0 gap-x-6 gap-y-2 py-3 @min-[36rem]:grid-cols-[minmax(0,1fr)_auto] @min-[36rem]:items-center">
    <div className="min-w-0">
      <div className="text-[14px] font-medium leading-5 text-ink-1">{label}</div>
      {description && <p className="mt-1 max-w-[65ch] text-[13px] leading-5 text-ink-3">{description}</p>}
    </div>
    <div className="min-w-0 max-w-full justify-self-start">{children}</div>
  </div>
}

export const advancedInput = 'h-9 min-w-0 rounded-[9px] border border-line bg-field px-2.5 text-[14px] text-ink-1 outline-none focus-visible:border-accent'
export const advancedButton = 'inline-flex h-9 shrink-0 cursor-pointer items-center justify-center gap-1.5 whitespace-nowrap rounded-[9px] border border-line bg-surface px-2.5 text-[14px] text-ink-2 hover:bg-fill hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent disabled:cursor-default disabled:opacity-45'
