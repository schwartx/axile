import { useLayoutEffect, useRef, useState } from 'react'
import { Chip } from '@/components/ui/Card'
import {
  formatTargetWeight,
  targetDirectionClass,
  type PortfolioTargetEntry,
} from './portfolioCardSummary'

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
  const toggleClass = 'relative z-2 shrink-0 cursor-pointer whitespace-nowrap rounded-chip px-2 py-[3px] text-xs tabular-nums text-ink-2 hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent'
  const rowRef = useRef<HTMLDivElement>(null)
  const measureRef = useRef<HTMLDivElement>(null)
  // 先测每行少量标签。当前样本全能放下时再扩大范围，仍按实际宽度决定折叠数。
  const [measureCount, setMeasureCount] = useState(maxRows * 6)
  const total = entries.length
  const sample = entries.slice(0, measureCount)
  const [visibleCount, setVisibleCount] = useState(sample.length)
  const signature = sample.map((entry) => `${entry.symbol}:${entry.mode}:${entry.weight}`).join('|')

  useLayoutEffect(() => {
    const row = rowRef.current
    const measure = measureRef.current
    if (!row || !measure) return
    const measured = Array.from(measure.children) as HTMLElement[]
    if (measured.length < 2) {
      setVisibleCount(total)
      return
    }
    // 末位是按「只剩 1 个可见」预留的最宽折叠占位，实际渲染的「另有 N 个」只会更窄。
    const widths = measured.slice(0, -1).map((element) => element.offsetWidth)
    const reserve = measured[measured.length - 1].offsetWidth

    // 贪心模拟 flex-wrap：逐行从左往右摆，最后一行按需给折叠占位预留宽度。
    const greedy = (reserveLastRow: boolean): number => {
      const availableWidth = row.clientWidth
      const capacityOf = (rowIndex: number): number =>
        reserveLastRow && rowIndex === maxRows - 1 ? availableWidth - reserve - CHIP_GAP : availableWidth
      let used = 0
      let rowIndex = 0
      let count = 0
      for (let index = 0; index < widths.length; index += 1) {
        const width = widths[index]
        const next = used === 0 ? width : used + CHIP_GAP + width
        if (next <= capacityOf(rowIndex)) {
          used = next
          count = index + 1
          continue
        }
        if (rowIndex + 1 >= maxRows) return count
        rowIndex += 1
        used = 0
        if (width <= capacityOf(rowIndex)) {
          used = width
          count = index + 1
        } else {
          return count
        }
      }
      return count
    }

    const fit = () => {
      const all = greedy(false)
      if (all === widths.length && all < total) {
        setMeasureCount(Math.min(total, all * 2))
        return
      }
      // 全部能摆下就不留折叠占位；否则在最后一行预留宽度再算一遍，保证「另有 N 个」不溢到第 4 行。
      setVisibleCount(all >= total ? total : greedy(true))
    }

    fit()
    const observer = new ResizeObserver(fit)
    observer.observe(row)
    return () => observer.disconnect()
  }, [signature, total, maxRows, expandable, quantityUnit])

  const hiddenCount = total - Math.min(visibleCount, total)
  const showAll = expandable && expanded && hiddenCount > 0
  return (
    <div ref={rowRef} className={expandable ? `relative flex min-w-0 flex-1 items-center gap-1.5 overflow-hidden ${showAll ? 'flex-wrap' : ''}` : compact ? "relative flex h-6 min-w-0 flex-1 items-center gap-1.5 overflow-hidden" : "relative mt-3 flex flex-wrap items-center gap-1.5"}>
      {/* 测量层：保持布局但不显示，读到的即各 chip 的固有宽度。 */}
      <div ref={measureRef} className="invisible absolute left-0 top-0 flex max-w-full items-center gap-1.5 overflow-hidden" aria-hidden="true">
        {sample.map((entry) => (
          <TargetChip key={entry.symbol} entry={entry} quantityUnit={quantityUnit} />
        ))}
        {expandable ? <span className={toggleClass}>{moreLabel(entries.length)}</span> : (entries.length > 1 || compact) && <Chip className="flex-none whitespace-nowrap text-ink-3">{moreLabel(entries.length)}</Chip>}
      </div>
      {(showAll ? entries : entries.slice(0, visibleCount)).map((entry) => (
        <TargetChip key={entry.symbol} entry={entry} quantityUnit={quantityUnit} />
      ))}
      {hiddenCount > 0 && (expandable ? <button type="button" className={toggleClass} aria-expanded={showAll} onClick={() => setExpanded(!showAll)}>
        {showAll ? '收起' : moreLabel(hiddenCount)}
      </button> : <Chip className="flex-none whitespace-nowrap text-ink-3">{moreLabel(hiddenCount)}</Chip>)}
    </div>
  )
}

function TargetChip({ entry, quantityUnit }: { entry: PortfolioTargetEntry; quantityUnit: string }) {
  return (
    <Chip className="flex flex-none items-center gap-1.5 whitespace-nowrap">
      <span className="truncate" title={entry.symbol}>{entry.symbol}</span>
      <span className={`font-[550] tabular-nums ${targetDirectionClass(entry.weight)}`}>
        {entry.mode === 'quantity'
          ? `${entry.weight < 0 ? '空' : '多'} ${Math.abs(entry.weight).toLocaleString('en-US', { maximumSignificantDigits: 15, useGrouping: false })}${quantityUnit ? ` ${quantityUnit}` : ''}`
          : formatTargetWeight(entry.weight)}
      </span>
    </Chip>
  )
}
