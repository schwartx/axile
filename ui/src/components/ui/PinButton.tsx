import { Tooltip } from '@/components/ui/Tooltip'

export function PinButton({ label, name, pinned, onToggle }: {
  label: string
  name: string
  pinned: boolean
  onToggle: () => void
}) {
  return (
    <Tooltip content={pinned ? '取消置顶' : label}>
      <button type="button" aria-label={`${label} ${name}`} aria-pressed={pinned}
        className="inline-grid size-7 shrink-0 cursor-pointer place-items-center rounded-chip text-ink-2 hover:bg-fill dark:text-[#b9b9b9] dark:contrast:text-ink-2 focus-visible:outline-2 focus-visible:outline-accent"
        onClick={event => { event.stopPropagation(); onToggle() }}>
        <svg width="16" height="16" viewBox="0 0 24 24" aria-hidden="true"
          fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
          <path d="m15 2 7 7-1.5.5-5 5V18l-2 2-9-9 2-2H10l5-5.5Z" fill={pinned ? 'currentColor' : 'none'} />
          <path d="m9 15.5-6.5 7" />
        </svg>
      </button>
    </Tooltip>
  )
}
