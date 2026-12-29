import { useLayoutEffect, useRef, useState } from 'react'
import { Chip } from '@/components/ui/Card'
import { EdgeScrollHint } from '@/components/ui/EdgeScrollHint'
import { useScrollEdges } from '@/hooks/useScrollEdges'
import {
  formatTargetWeight,
  targetDirectionClass,
  type PortfolioTargetEntry,
} from '@/features/portfolio/portfolioCardSummary'

// 按 flex-wrap 的排列顺序计数，折叠提示仅占最后一行。
function fitCount(widths: number[], available: number, maxRows: number, reserve: number) {
  let line = 1
  let used = 0
  for (let i = 0; i < widths.length; i++) {
    const width = widths[i]!
    const next = used ? used + CHIP_GAP + width : width
    if (next <= available - (line === maxRows ? reserve : 0)) {
      used = next
      continue
    }
    line++
    if (line > maxRows || width > available - (line === maxRows ? reserve : 0)) return i
    used = width
  }
  return widths.length
}

/** chip 行间距，与 Tailwind 的 gap-1.5 保持一致。 */
const CHIP_GAP = 6
/** chip 行最多占用的行数；超过才折叠进「另有 N 个」。 */
const MAX_ROWS = 3

/**
 * 组合卡片的品种 chip 行：按容器实际宽度最多铺 3 行，摆不下的折叠进「另有 N 个」。
 * compact 用于向导，单行展示、无分隔线，溢出数量显示为 +N。
 * 可见数量是布局决策，不写死在数据层；测量在 useLayoutEffect 内完成，首帧即收敛，无入场跳变。
 */
export function TargetChips({ entries, compact = false, expandable = false, quantityUnit = '' }: {
  entries: PortfolioTargetEntry[]; compact?: boolean; expandable?: boolean; quantityUnit?: string
}) {
  const maxRows = compact ? 1 : MAX_ROWS
  const moreLabel = (count: number) => expandable ? `展开其余 ${count} 个` : compact ? `+${count}` : `另有 ${count} 个`
  const [expanded, setExpanded] = useState(false)
  const toggleClass = 'relative z-2 shrink-0 cursor-pointer whitespace-nowrap rounded-chip px-2 py-[3px] text-xs tabular-nums text-ink-2 hover:bg-fill focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-accent'
  const rowRef = useRef<HTMLDivElement>(null)
  const measureRef = useRef<HTMLDivElement>(null)
  const [visibleCount, setVisibleCount] = useState<number | null>(null)
  // 普通卡片每个品种单占一行也放得下时，跳过隐藏副本和同步宽度测量。
  const needsMeasure = compact || expandable || entries.length > maxRows
  // 只量开头一批。已放不下时后续品种不会改变折叠位置，宽屏整批能放下时再扩大量取范围。
  const [measureLimit, setMeasureLimit] = useState(compact ? 8 : 12)
  const candidates = needsMeasure ? entries.slice(0, measureLimit) : []
  const signature = candidates.map((entry) => `${entry.symbol}:${entry.mode}:${entry.weight}`).join('|')

  useLayoutEffect(() => {
    const row = rowRef.current
    const measure = measureRef.current
    if (!row || !measure) return
    const measured = Array.from(measure.children) as HTMLElement[]
    if (measured.length < 2) return
    let lastWidth = 0
    const fit = () => {
      const availableWidth = row.clientWidth
      if (!availableWidth || availableWidth === lastWidth) return
      lastWidth = availableWidth
      // 末位是按「只剩 1 个可见」预留的最宽折叠占位，实际渲染的「另有 N 个」只会更窄。
      const widths = measured.slice(0, -1).map((element) => element.offsetWidth)
      const reserve = measured[measured.length - 1].offsetWidth
      const all = fitCount(widths, availableWidth, maxRows, 0)
      if (all === widths.length && all < entries.length) {
        setMeasureLimit(Math.min(entries.length, all * 2))
        return
      }
      setVisibleCount(all === entries.length ? all : fitCount(widths, availableWidth, maxRows, reserve + CHIP_GAP))
    }

    // 不对浏览器已跳过的屏外卡片强制布局；进入渲染范围时由 ResizeObserver 补测。
    if (row.checkVisibility?.({ contentVisibilityAuto: true }) !== false) fit()
    const observer = new ResizeObserver(fit)
    observer.observe(measure)
    return () => observer.disconnect()
  }, [signature, entries.length, maxRows, expandable, quantityUnit])

  // 未量宽的屏外卡片先按三行留位，避免滚入视口后才增加一整行。
  const pending = needsMeasure && !compact && !expandable && visibleCount == null
  const count = needsMeasure ? Math.min(visibleCount ?? maxRows, entries.length) : entries.length
  const hiddenCount = entries.length - count
  const showAll = expandable && expanded && hiddenCount > 0
  const layout = expandable
    ? `min-w-0 flex-1 items-center overflow-hidden ${showAll ? 'flex-wrap' : ''}`
    : compact ? 'h-6 min-w-0 flex-1 items-center overflow-hidden'
    : pending ? 'invisible mt-3 flex-col items-start' : 'mt-3 flex-wrap items-center'
  return (
    <div ref={rowRef} className={`target-chips relative flex gap-1.5 ${layout}`}>
      {/* 测量层：保持布局但不显示，读到的即各 chip 的固有宽度。 */}
      {needsMeasure && <div ref={measureRef} className="invisible absolute inset-x-0 top-0 flex items-center gap-1.5 overflow-hidden" aria-hidden="true">
        {candidates.map((entry) => (
          <TargetChip key={entry.symbol} entry={entry} quantityUnit={quantityUnit} />
        ))}
        {expandable ? <span className={toggleClass}>{moreLabel(entries.length)}</span> : (entries.length > 1 || compact) && <Chip className="flex-none whitespace-nowrap text-ink-3">{moreLabel(entries.length)}</Chip>}
      </div>}
      {entries.slice(0, count).map((entry) => (
        <TargetChip key={entry.symbol} entry={entry} quantityUnit={quantityUnit} />
      ))}
      {!pending && hiddenCount > 0 && (expandable ? <button type="button" className={toggleClass} aria-expanded={showAll} onClick={() => setExpanded(!showAll)}>
        {/* 保留原按钮的宽度和位置，连续点击时不能落到卡片下方的组合选择区。 */}
        <span aria-hidden={showAll} className={showAll ? 'invisible' : undefined}>{moreLabel(hiddenCount)}</span>
        {showAll && <span className="absolute inset-0 grid place-items-center">收起</span>}
      </button> : <Chip className="flex-none whitespace-nowrap text-ink-3">{moreLabel(hiddenCount)}</Chip>)}
      {showAll && <RemainingTargets entries={entries.slice(count)} quantityUnit={quantityUnit} />}
    </div>
  )
}

function RemainingTargets({ entries, quantityUnit }: { entries: PortfolioTargetEntry[]; quantityUnit: string }) {
  const list = useRef<HTMLDivElement>(null)
  const edges = useScrollEdges(list)
  return <div className="relative z-2 min-w-0 basis-full">
    <div ref={list} role="region" aria-label="其余组合目标" tabIndex={edges.overflowing ? 0 : undefined}
      className="quiet-scrollbar max-h-[min(14rem,32dvh)] overflow-y-auto overscroll-contain rounded-lg focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-accent">
      <div className="flex flex-wrap gap-1.5">
        {entries.map((entry) => <TargetChip key={entry.symbol} entry={entry} quantityUnit={quantityUnit} />)}
      </div>
    </div>
    <EdgeScrollHint edge="up" visible={edges.up} target={list} label="组合目标" />
    <EdgeScrollHint edge="down" visible={edges.down} target={list} label="组合目标" />
  </div>
}

function TargetChip({ entry, quantityUnit }: { entry: PortfolioTargetEntry; quantityUnit: string }) {
  return (
    <Chip className="flex max-w-full flex-none items-center gap-1.5 whitespace-nowrap">
      <span className="truncate" title={entry.symbol}>{entry.symbol}</span>
      <span className={`font-[550] tabular-nums ${targetDirectionClass(entry.weight)}`}>
        {entry.mode === 'quantity'
          ? `${entry.weight < 0 ? '空' : '多'} ${Math.abs(entry.weight).toLocaleString('en-US', { maximumSignificantDigits: 15, useGrouping: false })}${quantityUnit ? ` ${quantityUnit}` : ''}`
          : formatTargetWeight(entry.weight)}
      </span>
    </Chip>
  )
}
