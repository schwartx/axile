import { Check, Minus } from 'lucide-react'

export function Checkbox({ checked, label, showLabel, disabled, toggle, describedBy }: {
  checked: boolean | 'mixed'
  label: string
  showLabel?: boolean
  disabled?: boolean
  toggle: () => void
  describedBy?: string
}) {
  const Icon = checked === 'mixed' ? Minus : Check
  return <button type="button" role="checkbox" aria-checked={checked} aria-label={label} aria-describedby={describedBy}
    disabled={disabled} onClick={toggle}
    className={`group/check rounded-md focus-visible:outline-2 focus-visible:outline-accent disabled:cursor-default disabled:opacity-45 ${showLabel
      ? 'flex min-h-8 w-full items-center gap-2 text-left'
      : 'grid size-8 place-items-center enabled:hover:bg-fill'}`}>
    <span aria-hidden className={`grid size-4 shrink-0 place-items-center rounded-[3px] border text-accent transition-colors duration-150 motion-reduce:transition-none ${checked
      ? 'border-accent bg-accent-soft'
      : 'border-ink-3 group-[:enabled:hover]/check:border-ink-2'}`}>
      <Icon size={12} strokeWidth={2.5} className={`transition-[opacity,scale] duration-150 ease-out motion-reduce:transition-none ${checked ? 'scale-100 opacity-100' : 'scale-75 opacity-0'}`} />
    </span>
    {showLabel && label}
  </button>
}
