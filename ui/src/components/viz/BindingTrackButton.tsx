import { useRef, useState } from 'react'
import { Layers } from 'lucide-react'
import { Tooltip } from '@/components/ui/Tooltip'
import { timeLabel } from '@/features/history/chartModel'

interface Props {
  name: string
  start: number
  end: number
  last: boolean
  bound: boolean
  single: boolean
  left: number
  width: number
  active: boolean
  selected: boolean
  selectable: boolean
  onClick: () => void
}

function elapsedTime(ms: number) {
  if (ms < 60_000) return `${Math.floor(ms / 1000)} 秒`
  const minutes = Math.floor(ms / 60_000)
  if (minutes < 60) return `${minutes} 分钟`
  if (minutes < 1440) return `${Math.floor(minutes / 60)} 小时${minutes % 60 ? ` ${minutes % 60} 分钟` : ''}`
  const hours = Math.round(ms / 3_600_000)
  const prefix = ms % 3_600_000 ? '约 ' : ''
  return `${prefix}${Math.floor(hours / 24)} 天${hours % 24 ? ` ${hours % 24} 小时` : ''}`
}

export function BindingTrackButton({ name, start, end, last, bound, single, left, width, active, selected, selectable, onClick }: Props) {
  const label = useRef<HTMLSpanElement>(null)
  const [truncated, setTruncated] = useState(false)
  const measure = () => setTruncated(!!label.current && label.current.scrollWidth > label.current.clientWidth)
  const from = timeLabel(start), to = timeLabel(end)
  const sameYear = from.slice(0, 4) === to.slice(0, 4)
  const sameMinute = from.slice(0, 16) === to.slice(0, 16)
  function row(title: string, value: string) {
    const [year, month, day] = value.slice(0, 10).split('-')
    return <><span className="text-ink-3">{title}</span>
      <span className="text-right">{sameYear ? '' : year + '年'}{Number(month)}月{Number(day)}日</span>
      <span>{value.slice(11, sameMinute ? 19 : 16)}</span></>
  }
  const content = <>
    {truncated && <div className="mb-1 break-all font-medium">{name}</div>}
    <div className="mb-1 text-sm font-semibold tabular-nums">{last ? '已观测' : bound ? '绑定持续' : '未绑定持续'} {elapsedTime(end - start)}</div>
    <div className="grid grid-cols-[auto_auto_auto] gap-x-3 whitespace-nowrap text-sm tabular-nums">
      {row(bound ? '绑定开始' : '解绑开始', from)}
      {row(last ? '数据截至' : bound ? '绑定结束' : '解绑结束', to)}
    </div>
    {selectable && <div className="mt-1.5 text-xs text-ink-3">{selected ? '再次点击取消比较' : '点击轨道比较此区间'}</div>}
  </>
  return <Tooltip content={content} placement="down" delay={180} arrow track>
    <button type="button" aria-label={`组合绑定 · ${name}`} aria-disabled={!selectable} aria-pressed={selected}
      onMouseEnter={measure} onFocus={measure} onClick={onClick} style={{ left, width }}
      className={`absolute flex h-full items-center justify-center gap-1.5 overflow-hidden rounded-sm border-x border-bg text-xs transition-colors duration-[120ms] motion-reduce:transition-none focus-visible:outline-accent hover:bg-accent/10 hover:text-accent ${selectable ? 'cursor-pointer' : ''} ${selected || active ? 'bg-accent/10 text-accent' : 'bg-ink-2/8 text-ink-2'}`}>
      {width >= 130 && <Layers size={13} className="shrink-0" aria-hidden />}
      {width >= 200 && single && <span className="shrink-0 text-ink-2">组合绑定</span>}
      <span ref={label} className="truncate font-medium">{name}</span>
    </button>
  </Tooltip>
}
