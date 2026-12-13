import { ValueSlider } from '@/components/ui/ValueSlider'
import type { ComponentProps } from 'react'
import { Pause, Play, RotateCcw } from 'lucide-react'
import { InkRewrite } from '@/components/ui/InkRewrite'
import { Tooltip } from '@/components/ui/Tooltip'
import { AccessibilitySwitch } from '@/components/ui/AccessibilitySwitch'
import { Segmented } from '@/components/ui/Segmented'
import { NumberTicker } from '@/components/ui/NumberTicker'

export function StoryLink({ href, className = '', ...props }: ComponentProps<'a'>) {
  return <a href={href} className={'story-link ' + className} {...props} />
}

export function Playback({
  playing,
  toggle,
  reset,
  label,
  resetLabel = '回到起点',
}: {
  label: string
  resetLabel?: string
  playing: boolean
  toggle: () => void
  reset: () => void
}) {
  const Icon = playing ? Pause : Play
  return (
    <div className="actions">
      <button type="button" onClick={toggle} className="play">
        <Icon size={15} />
        <InkRewrite className="play-label" text={playing ? '暂停' : label} />
      </button>
      <Tooltip content={resetLabel}>
        <button type="button" onClick={reset} aria-label={resetLabel} className="reset">
          <RotateCcw size={16} />
        </button>
      </Tooltip>
    </div>
  )
}

function OrderSlider({ unit = '', ...props }: ComponentProps<typeof ValueSlider>) {
  return <ValueSlider {...props} unit={unit} formatValue={(v) => (Number.isInteger(v) ? v + unit : '')} />
}

const options = (labels: string[]) => labels.map((label) => ({ label, value: label }))
export function Choice({
  name,
  items,
  value,
  set,
}: {
  name: string
  items: string[]
  value: string
  set: (v: string) => void
}) {
  return <Segmented radio ariaLabel={name} options={options(items)} value={value} onChange={set} />
}

export function Dial({
  name,
  value,
  set,
  max,
  min = 0,
  unit = ' 手',
  disabled = false,
}: {
  name: string
  value: number
  set: (n: number) => void
  max: number
  min?: number
  unit?: string
  disabled?: boolean
}) {
  return (
    <div className="dial">
      <div>
        {name}
        <b>
          <NumberTicker value={value} scrub />
          {unit}
        </b>
      </div>
      <OrderSlider
        label={name}
        min={min}
        max={max}
        unit={unit}
        value={value}
        onChange={set}
        step={1}
        disabled={disabled}
      />
    </div>
  )
}

export function Switch({
  name,
  id,
  checked,
  set,
  description,
  disabled = false,
}: {
  name: string
  id: string
  checked: boolean
  set: (v: boolean) => void
  description: string
  disabled?: boolean
}) {
  return (
    <div className="flag">
      <span id={id}>{name}</span>
      <AccessibilitySwitch
        labelledBy={id}
        describedBy={description}
        checked={checked}
        onChange={set}
        disabled={disabled}
      />
    </div>
  )
}
