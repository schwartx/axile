import { Hash } from 'lucide-react'

export function AmountColumnLabel({ label, compact, onToggle }: {
  label: string
  compact: boolean
  onToggle: () => void
}) {
  return (
    <span className="inline-flex items-center gap-1 whitespace-nowrap align-middle">
      <button type="button" aria-label={`简写${label}`} aria-pressed={compact}
        title={compact ? `显示完整${label}` : `简写${label}`}
        className="inline-flex size-6 shrink-0 items-center justify-center rounded text-ink-2 hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent aria-pressed:text-accent"
        onClick={onToggle}>
        <Hash size={15} aria-hidden />
      </button>
      {label}
    </span>
  )
}
