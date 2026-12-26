import { hasShortcutModifier } from '@/lib/keyboard'
import { useId, useRef, type ReactElement, type ReactNode } from 'react'
import { Check } from 'lucide-react'

export interface ChoiceOption<T extends string> {
  value: T
  label: string
  description?: ReactNode
  disabled?: boolean
  preview?: ReactNode
}

const GROUP_LAYOUT = {
  buttons: 'flex flex-wrap gap-2',
  cards: 'grid w-full gap-2 sm:grid-cols-3 sm:aria-[orientation=vertical]:grid-cols-1',
  pairedCards: 'grid w-full gap-3 sm:grid-cols-2',
  list: 'grid w-full gap-0.5',
  compact: 'inline-flex gap-0.5 rounded-[9px] bg-track p-0.5',
}

const ITEM_LAYOUT = {
  buttons: 'rounded-chip border border-line px-3 py-1.5 text-sm hover:bg-fill aria-checked:bg-selection contrast:border-border-strong',
  cards: 'choice-card px-3 py-2 text-sm',
  pairedCards: 'rounded-card bg-card hover:bg-card-hover aria-checked:bg-accent-soft border border-line px-4 py-3 text-sm aria-checked:border-accent focus-visible:-outline-offset-2',
  list: 'flex min-h-8 items-center gap-2 rounded-lg px-2.5 py-1 text-sm hover:bg-fill aria-checked:bg-selection',
  compact: 'min-h-7 whitespace-nowrap rounded-md px-2.5 text-sm aria-checked:bg-selection aria-checked:inset-ring aria-checked:inset-ring-line',
}

/** 参数单选组：紧凑按钮、带说明卡片或预览列表，共用 radio 键盘语义。 */
export function ChoiceGroup<T extends string>({
  value, options, onChange, className = '', ariaLabel, describedBy, disabled = false,
  invalid = false, variant = 'buttons', orientation,
}: {
  value: T
  options: ChoiceOption<T>[]
  onChange: (value: T) => void
  className?: string
  ariaLabel?: string
  describedBy?: string
  disabled?: boolean
  invalid?: boolean
  variant?: keyof typeof GROUP_LAYOUT
  orientation?: 'horizontal' | 'vertical'
}): ReactElement {
  const refs = useRef<(HTMLButtonElement | null)[]>([])
  const id = useId()
  const enabled = options.map((o, i) => !o.disabled ? i : -1).filter((i) => i >= 0)
  const selected = options.findIndex((o) => o.value === value && !o.disabled)
  const focusIndex = selected >= 0 ? selected : enabled[0]
  const compact = variant === 'compact'
  return (
    <div role="radiogroup" aria-label={ariaLabel} aria-describedby={describedBy} aria-orientation={orientation}
      aria-disabled={disabled || undefined} aria-invalid={invalid || undefined}
      className={`${GROUP_LAYOUT[variant]} ${className}`}>
      {options.map((option, index) => (
        <button key={option.value} ref={(node) => { refs.current[index] = node }} type="button" role="radio"
          aria-checked={option.value === value} disabled={disabled || option.disabled}
          aria-label={option.description ? option.label : undefined}
          aria-describedby={option.description ? `${id}-${index}` : undefined}
          tabIndex={index === focusIndex ? 0 : -1}
          className={`min-w-0 cursor-pointer text-left text-ink-2 hover:text-ink-1 aria-checked:text-ink-1 ${ITEM_LAYOUT[variant]} transition-colors duration-200 motion-reduce:transition-none focus-visible:outline-2 ${variant === 'pairedCards' ? '' : 'focus-visible:outline-offset-2'} focus-visible:outline-accent disabled:cursor-default disabled:opacity-40`}
          onClick={() => onChange(option.value)}
          onKeyDown={(event) => {
            if (hasShortcutModifier(event)) return
            const current = enabled.indexOf(index)
            let target: number | undefined
            if (event.key === 'Home') target = enabled[0]
            else if (event.key === 'End') target = enabled.at(-1)
            else if (event.key === 'ArrowRight' || event.key === 'ArrowDown') target = enabled[(current + 1) % enabled.length]
            else if (event.key === 'ArrowLeft' || event.key === 'ArrowUp') target = enabled[(current - 1 + enabled.length) % enabled.length]
            else return
            event.preventDefault()
            if (target === undefined || disabled) return
            onChange(options[target]!.value)
            refs.current[target]?.focus()
          }}>
          <span className={`flex items-center justify-between gap-2 ${variant === 'list' ? 'min-w-0 flex-1' : ''}`}>
            <span className={variant === 'pairedCards' ? 'font-semibold' : undefined}>{option.label}</span>
            {!compact && variant !== 'list' && <Check size={14} aria-hidden="true" className={`shrink-0 text-accent ${option.value === value ? '' : 'invisible'}`} />}
          </span>
          {option.description && <span id={`${id}-${index}`} className="mt-1 block text-xs leading-relaxed text-ink-3">{option.description}</span>}
          {option.preview && <span className={variant === 'list' ? 'block shrink-0' : 'mt-2 block'}>{option.preview}</span>}
          {variant === 'list' && <Check size={16} aria-hidden="true" className={`shrink-0 text-accent ${option.value === value ? '' : 'invisible'}`} />}
        </button>
      ))}
    </div>
  )
}
