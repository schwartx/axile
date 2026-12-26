import { hasShortcutModifier } from '@/lib/keyboard'
import { useRef, useState, type HTMLAttributes, type PointerEvent } from 'react'

type Props = Omit<HTMLAttributes<HTMLDivElement>, 'onChange' | 'onReset'> & {
  orientation: 'horizontal' | 'vertical'
  value: number
  min: number
  max: number
  step: number
  disabled?: boolean
  showGrip?: boolean
  /** 分隔线中心的目标坐标。按相对位移换算尺寸时改用第二个参数。 */
  valueAt: (position: number, drag: { delta: number; initial: number }) => number
  keyboardValue?: () => number
  onChange: (value: number) => void
  onCommit: (value: number) => void
  onReset: () => void
  onResizeChange?: (resizing: boolean) => void
}

/** 只共享分割线交互；坐标换算、布局和持久化由调用方负责。 */
export function ResizeHandle({ orientation, value, min, max, step, disabled = false, showGrip = orientation === 'vertical', valueAt, keyboardValue,
  onChange, onCommit, onReset, onResizeChange, className = '', ...props }: Props) {
  const pointer = useRef<{ id: number; origin: number; center: number; initial: number; moved: boolean } | null>(null)
  const [dragging, setDragging] = useState(false)
  const horizontal = orientation === 'horizontal'
  const clamp = (next: number) => Math.min(max, Math.max(min, next))
  const position = (event: PointerEvent) => horizontal ? event.clientY : event.clientX
  const finish = (event: PointerEvent, cancel = false) => {
    const drag = pointer.current
    if (!drag || event.pointerId !== drag.id) return
    pointer.current = null
    const delta = position(event) - drag.origin
    if (!cancel && !disabled && delta !== 0) {
      onCommit(clamp(valueAt(drag.center + delta, { delta, initial: drag.initial })))
    } else if (drag.moved) {
      onChange(drag.initial)
    }
    if (drag.moved) {
      setDragging(false)
      onResizeChange?.(false)
    }
  }
  return <div {...props} role="separator" aria-orientation={orientation} aria-valuemin={min} aria-valuemax={max}
    aria-valuenow={value} aria-disabled={disabled || undefined} tabIndex={disabled ? -1 : 0} inert={disabled}
    className={`group touch-none outline-none ${horizontal ? 'relative z-10 cursor-row-resize' : 'cursor-col-resize'} ${className}`}
    data-dragging={dragging || undefined}
    onDoubleClick={() => { if (!disabled) onReset() }}
    onPointerDown={event => {
      if (disabled || !event.isPrimary || event.button !== 0 || pointer.current != null) return
      event.preventDefault()
      const rect = event.currentTarget.getBoundingClientRect()
      const center = horizontal ? rect.top + rect.height / 2 : rect.left + rect.width / 2
      event.currentTarget.focus({ preventScroll: true })
      event.currentTarget.setPointerCapture(event.pointerId)
      pointer.current = { id: event.pointerId, origin: position(event), center, initial: value, moved: false }
    }}
    onPointerMove={event => {
      const drag = pointer.current
      if (!drag || drag.id !== event.pointerId || disabled) return
      const delta = position(event) - drag.origin
      if (!drag.moved) {
        if (delta === 0) return
        drag.moved = true
        setDragging(true)
        onResizeChange?.(true)
      }
      onChange(clamp(valueAt(drag.center + delta, { delta, initial: drag.initial })))
    }}
    onPointerUp={event => finish(event)}
    onPointerCancel={event => finish(event, true)}
    onLostPointerCapture={event => finish(event, true)}
    onKeyDown={event => {
      if (disabled || hasShortcutModifier(event)) return
      let next = keyboardValue?.() ?? value
      if (event.key === (horizontal ? 'ArrowUp' : 'ArrowLeft')) next -= step
      else if (event.key === (horizontal ? 'ArrowDown' : 'ArrowRight')) next += step
      else if (event.key === 'Home') next = min
      else if (event.key === 'End') next = max
      else return
      event.preventDefault()
      onCommit(clamp(next))
    }}>
    <span aria-hidden className={`absolute ${horizontal ? 'inset-x-0 -inset-y-1' : 'inset-y-0 -inset-x-1'}`} />
    <span aria-hidden className={`pointer-events-none absolute transition-colors duration-130 motion-reduce:transition-none ${horizontal ? 'inset-x-0 top-1/2 h-px' : 'inset-y-0 left-1/2 w-px'} ${dragging ? 'bg-accent' : 'bg-line group-hover:bg-accent group-focus:bg-accent'}`} />
    {showGrip && <span aria-hidden className={`pointer-events-none absolute left-1/2 top-1/2 ${horizontal ? 'h-[3px] w-7' : 'h-7 w-[3px]'} -translate-x-1/2 -translate-y-1/2 rounded-full ring-2 ring-surface ${dragging ? 'bg-accent' : 'bg-ink-3 group-hover:bg-accent group-focus:bg-accent'}`} />}
  </div>
}
