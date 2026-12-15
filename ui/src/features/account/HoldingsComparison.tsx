import { useEffect, useRef, useState, type ComponentProps, type CSSProperties, type ReactNode } from 'react'
import { ResizeHandle } from '@/components/ui/ResizeHandle'
import { Skeleton, SkeletonGroup } from '@/components/ui/Skeleton'
import { HoldingsPreviewTable } from '@/features/account/HoldingsPreviewTable'

const HEIGHT_KEY = 'axon.holdings.tableHeight'
const ROW_HEIGHT = 32
const DEFAULT_HEIGHT = 6 * ROW_HEIGHT // 表头和五行持仓
const maxHeight = () => Math.max(DEFAULT_HEIGHT, Math.floor(window.innerHeight * 0.7 / ROW_HEIGHT) * ROW_HEIGHT)

const DEFAULT_SPLIT = 28
const SPLIT_KEY = 'axon.holdings.summarySplit'
const COLLAPSE_WIDTH = 100
const MAX_SPLIT = 50
const PANE_GRID = 'grid gap-4 @min-[40rem]/holdings:grid-cols-[minmax(0,var(--holdings-split))_minmax(0,1fr)] @min-[40rem]/holdings:gap-0'
const SUMMARY_PANE = 'min-w-0 border-t border-line pt-3'
const TABLE_PANE = 'min-w-0 @min-[40rem]/holdings:col-start-2 @min-[40rem]/holdings:pl-5'

type PreviewProps = Omit<ComponentProps<typeof HoldingsPreviewTable>, 'numericWidths' | 'onNumericWidthsChange'>

export function HoldingsComparison({ observation, actions, summary, table }: {
  observation?: ReactNode
  actions?: ReactNode
  summary?: ReactNode
  table?: PreviewProps
}) {
  const comparison = useRef<HTMLDivElement>(null)
  const [split, setSplit] = useState(() => {
    try {
      const value = Number(localStorage.getItem(SPLIT_KEY) ?? DEFAULT_SPLIT)
      return value >= 0 && value <= MAX_SPLIT ? value : DEFAULT_SPLIT
    } catch { return DEFAULT_SPLIT }
  })
  const [numericWidths, setNumericWidths] = useState<number[] | null>(null)
  const dragOrigin = useRef(0)
  const [limit, setLimit] = useState(maxHeight)
  const [preferredHeight, setPreferredHeight] = useState(() => {
    try { return Number(localStorage.getItem(HEIGHT_KEY)) || DEFAULT_HEIGHT } catch { return DEFAULT_HEIGHT }
  })
  const height = Math.min(limit, Math.max(DEFAULT_HEIGHT, preferredHeight))
  const summaryLayout = table && split === 0 ? '@min-[40rem]/holdings:hidden' : '@min-[40rem]/holdings:mr-5'
  const width = split === 0 ? '0px' : `max(${COLLAPSE_WIDTH}px, ${split}%)`
  const splitStyle = { '--holdings-split': width, '--holdings-height': `${height}px` } as CSSProperties

  useEffect(() => {
    const resize = () => setLimit(maxHeight())
    window.addEventListener('resize', resize)
    return () => window.removeEventListener('resize', resize)
  }, [])

  function minSplit() {
    return Math.ceil(COLLAPSE_WIDTH / comparison.current!.clientWidth * 100)
  }

  function saveSplit(value: number) {
    const next = value < minSplit() ? 0 : value
    setSplit(next)
    try { localStorage.setItem(SPLIT_KEY, String(next)) } catch { /* 当前页面仍可调整宽度。 */ }
  }

  function saveHeight(value: number) {
    const snapped = Math.round(value / ROW_HEIGHT) * ROW_HEIGHT
    setPreferredHeight(snapped)
    try { localStorage.setItem(HEIGHT_KEY, String(snapped)) } catch { /* 当前页面仍可调整高度。 */ }
  }

  return <div className="@container/holdings" style={splitStyle}>
    <div className="mb-3 flex min-h-8 min-w-0 flex-wrap items-center gap-x-3 gap-y-1.5">
      <div className="mr-auto flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1">
        <h3 className="flex-none text-[14px] font-semibold text-ink-2">持仓 vs 目标</h3>
        {observation}
      </div>
      <div className="flex flex-wrap items-center gap-x-5 gap-y-1.5">
        {!!table?.holdings?.length && numericWidths && <button type="button"
          className="inline-flex min-h-6 flex-none cursor-pointer items-center rounded-md px-1.5 text-xs whitespace-nowrap text-ink-3 hover:bg-fill hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent"
          onClick={event => {
            setNumericWidths(null)
            if (event.detail === 0) comparison.current?.querySelector<HTMLElement>('table [role="separator"]')?.focus({ preventScroll: true })
          }}>
          重置列宽
        </button>}
        {actions}
      </div>
    </div>
    {table?.holdings === null ? (
      <SkeletonGroup label="正在加载持仓与目标对照" className={`min-h-48 ${PANE_GRID}`}>
        <div className={`${SUMMARY_PANE} space-y-3 ${summaryLayout}`}>
          <Skeleton className="h-7 w-32" />
          <Skeleton className="h-4 w-44" />
          <Skeleton className="h-2 w-full" />
        </div>
        <div className={`${TABLE_PANE} @min-[40rem]/holdings:border-l @min-[40rem]/holdings:border-line`}>
          <HoldingsPreviewTable {...table} />
        </div>
      </SkeletonGroup>
    ) : (summary || table) && (
      <div ref={comparison} className={`relative min-h-48 ${table ? PANE_GRID : ''}`}>
        <div className={`${SUMMARY_PANE} ${table ? summaryLayout : ''}`}>{summary}</div>
        {table && <>
          <div className={TABLE_PANE}>
            <HoldingsPreviewTable {...table} numericWidths={numericWidths} onNumericWidthsChange={setNumericWidths} />
          </div>
          <ResizeHandle aria-label="调整持仓摘要与表格宽度" orientation="vertical"
            value={split} min={0} max={MAX_SPLIT} step={2}
            aria-valuetext={split === 0 ? '摘要已折叠' : `${split}%`}
            title={split === 0 ? '向右拖动展开摘要 · 双击恢复默认' : '向左拖到底折叠摘要 · 双击恢复默认'}
            keyboardValue={() => split === 0 ? minSplit() - 2 : Math.max(split, minSplit())}
            className="absolute inset-y-0 z-10 hidden w-[7px] -translate-x-1/2 @min-[40rem]/holdings:block"
            style={{ left: 'var(--holdings-split)' }}
            valueAt={x => {
              const bounds = comparison.current!.getBoundingClientRect()
              const percent = Math.round((x - bounds.left) / bounds.width * 100)
              return x - bounds.left < COLLAPSE_WIDTH ? 0 : Math.min(MAX_SPLIT, Math.max(minSplit(), percent))
            }}
            onChange={setSplit} onCommit={saveSplit} onReset={() => saveSplit(DEFAULT_SPLIT)} />
        </>}
      </div>
    )}
    {table && table.holdings !== null && <div className="h-0">
      <ResizeHandle orientation="horizontal" showGrip aria-label="调整持仓表高度"
        title="上下拖动调整持仓表高度 · 双击恢复默认"
        className="top-1 h-2 select-none"
        value={height} min={DEFAULT_HEIGHT} max={limit} step={ROW_HEIGHT}
        aria-valuetext={`显示 ${Math.round(height / ROW_HEIGHT) - 1} 行持仓`}
        onPointerDownCapture={event => { dragOrigin.current = event.clientY - height }}
        valueAt={y => Math.max(DEFAULT_HEIGHT, Math.min(limit, y - dragOrigin.current))}
        onChange={setPreferredHeight} onCommit={saveHeight} onReset={() => saveHeight(DEFAULT_HEIGHT)} />
    </div>}
  </div>
}
