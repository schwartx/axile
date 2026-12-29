import { useSecurityNames } from '@/features/instrumentCatalog/useSecurityNames'
import { holdingPnl, holdingWeightPercent, type Estimate, type EstimatedPosition } from '@/features/account/equityStream'
import { EstimatePnl } from '@/features/account/EstimatedHoldings'
import { AmountColumnLabel } from '@/features/account/AmountColumnLabel'
import { columnAmount } from '@/features/account/recordNumbers'
import { EdgeScrollHints } from '@/components/ui/EdgeScrollHint'
import { OverflowText } from '@/components/ui/OverflowText'
import { ResizeHandle } from '@/components/ui/ResizeHandle'
import { Skeleton } from '@/components/ui/Skeleton'
import { formatHoldingQuantity } from '@/features/account/holdingPreview'
import type { HoldingPreviewRow } from '@/features/account/holdingDetailModel'
import { quantityText, targetQuantityText } from '@/features/account/sizingEvidenceModel'
import { targetDirectionClass } from '@/features/portfolio/portfolioCardSummary'
import { withCurrency } from '@/lib/format'
import { formatBeijingTimestamp } from '@/lib/scheduleTime'
import { matchesControl, type SymbolControls } from '@/lib/holdingComparison'
import { useLayoutEffect, useMemo, useRef, useState } from 'react'

/**
 * 账户详情「持仓 vs 目标」右栏的当前持仓快照。
 *
 * 默认按内容排版。手动调整后锁定数字列，品种列随容器伸缩。
 */
const SYMBOL_MIN_WIDTH = '7rem'
const SYMBOL_CELL = 'pr-2 text-left'
const PREVIEW_NUMBER = 'whitespace-nowrap pl-3 pr-2 text-right'

function textWidth(range: Range, element: Element) {
  range.selectNodeContents(element)
  return range.getBoundingClientRect().width
}

function horizontalPadding(style: CSSStyleDeclaration) {
  return parseFloat(style.paddingLeft) + parseFloat(style.paddingRight)
}

export function HoldingsPreviewTable({
  symbolControls,
  height,
  observed = false,
  holdings,
  estimate,
  estimateEnabled = false,
  currency = '',
  positionValueLabel,
  quantityMode = false,
  strategyQuantity = false,
  quantityLabel = '',
  showAvailableVolume = true,
  showWeight = false,
  onSelect,
  numericWidths = null,
  onNumericWidthsChange,
}: {
  symbolControls?: SymbolControls | null
  height: number
  observed?: boolean
  estimate?: Estimate | null
  estimateEnabled?: boolean
  /** `null` = 对照仍在加载，表结构在、单元格骨架占位。 */
  holdings: HoldingPreviewRow[] | null
  currency?: string
  positionValueLabel?: string
  quantityMode?: boolean
  strategyQuantity?: boolean
  quantityLabel?: string
  showAvailableVolume?: boolean
  showWeight?: boolean
  onSelect?: (symbol: string, keyboardOpened: boolean) => void
  numericWidths?: number[] | null
  onNumericWidthsChange?: (widths: number[]) => void
}) {
  const securityLabel = useSecurityNames(holdings?.map(row => row.symbol) ?? [])
  const viewport = useRef<HTMLDivElement>(null)
  const table = useRef<HTMLTableElement>(null)
  const [compactValue, setCompactValue] = useState(true)
  const headerRow = useRef<HTMLTableRowElement>(null)
  const [guide, setGuide] = useState<{ left: number; top: number; height: number } | null>(null)
  const [columns, setColumns] = useState<{ width: number; min: number; fit: number }[]>([])
  const canResize = !!holdings?.length && !!onNumericWidthsChange
  const volumeLabel = showAvailableVolume ? '持仓/可用' : '持仓'
  const headers = ['品种', quantityMode ? volumeLabel : '仓位', quantityMode ? (strategyQuantity ? '策略目标' : '目标') : volumeLabel]
  const valueColumn = headers.length
  if (positionValueLabel) headers.push(positionValueLabel)
  if (showWeight) headers.push('仓位 %')
  if (estimateEnabled) headers.push(!estimate ? '持仓盈亏' : estimate.priceBasis ? '浮动盈亏' : '当日持仓盈亏')
  let widths = canResize && numericWidths?.length === headers.length - 1 ? numericWidths : null
  // 完整金额可能超过手动贴合的简写列宽，只临时撑开金额列。
  const valueFit = columns[valueColumn]?.fit
  if (widths && positionValueLabel && !compactValue && valueFit > widths[valueColumn - 1]) {
    widths = widths.with(valueColumn - 1, valueFit)
  }
  const numberTextClass = widths ? 'block truncate' : undefined

  useLayoutEffect(() => {
    const row = headerRow.current
    const body = table.current?.tBodies[0]
    if (!canResize || !row || !body) return

    const range = document.createRange()
    const fits = Array.from(row.cells, (cell, index) => {
      const style = getComputedStyle(cell)
      let width = textWidth(range, cell.firstElementChild!)
      for (const bodyRow of body.rows) {
        const bodyCell = bodyRow.cells[index]
        const content = index === 0 ? bodyCell.querySelector('.overflow-text-static')! : bodyCell.firstElementChild!
        width = Math.max(width, textWidth(range, content))
      }
      const fit = Math.ceil(width + horizontalPadding(style))
      return { fit, min: index === 0 ? parseFloat(style.minWidth) : fit }
    })
    const measure = () => {
      const next = Array.from(row.cells, (cell, index) => {
        const width = cell.getBoundingClientRect().width
        const { fit, min } = fits[index]
        return { width, fit, min: Math.min(width, min) }
      })
      setColumns(current => current.length === next.length && next.every(({ width, min, fit }, index) =>
        current[index].width === width && current[index].min === min && current[index].fit === fit)
        ? current : next)
    }
    const observer = new ResizeObserver(measure)
    measure()
    for (const cell of row.cells) observer.observe(cell, { box: 'border-box' })
    return () => observer.disconnect()
  }, [canResize, currency, holdings, quantityMode, strategyQuantity, quantityLabel, volumeLabel, positionValueLabel, compactValue, showWeight, estimate, estimateEnabled])

  const moveBoundary = (index: number, width: number) => {
    if (width === columns[index].width) return
    const next = columns.slice(1).map(column => column.width)
    next[index] += columns[index].width - width
    if (index > 0) next[index - 1] = width
    onNumericWidthsChange?.(next)
  }

  const previewBoundary = (index: number, width: number) => {
    const scrollport = viewport.current!
    const cell = headerRow.current!.cells[index]
    setGuide({
      left: cell.getBoundingClientRect().left - scrollport.getBoundingClientRect().left + scrollport.scrollLeft + width,
      top: scrollport.scrollTop,
      height: scrollport.clientHeight,
    })
  }

  // 拖动辅助线、调整表高或列宽时复用表体。进入固定列宽模式后才需要为数值加省略和提示。
  const holdingRows = useMemo(() => {
    if (!holdings?.length) return null
    const positions = new Map<string, EstimatedPosition>()
    for (const pos of estimate?.positions ?? []) {
      positions.set(pos.symbol + ':' + (pos.direction === '多头' ? 'long' : 'short'), pos)
    }
    return holdings.map((holding) => {
      const position = positions.get(holding.key)
      const marketValue = estimate ? position?.marketValue : holding.value
      const percent = estimate ? holdingWeightPercent(position, estimate.equity) : holding.weight
      const dir = holding.direction === 'short' ? '空' : '多'
      const weight = holding.targetOnly ? (observed ? '空仓' : '未查询')
        : percent == null ? `${dir}—` : `${dir}${Math.abs(percent).toFixed(1)}%`
      const signedVolume = holding.direction === 'short' && holding.volume != null ? -holding.volume : holding.volume
      const volume = quantityMode ? quantityText(signedVolume) : formatHoldingQuantity(holding.volume)
      const availableVolume = quantityMode ? targetQuantityText(holding.availableVolume) : formatHoldingQuantity(holding.availableVolume)
      const forbidden = holding.quantityTarget?.action === 'forbidden' || matchesControl(holding.symbol, symbolControls, 'forbidden_symbols')
      const label = forbidden ? '禁投' : matchesControl(holding.symbol, symbolControls, 'risk_symbols') ? '风险' : null
      const needsAdjustment = !forbidden && quantityMode && !estimate?.projected && holding.quantityTarget?.aligned === false
      const quantities = showAvailableVolume ? `${volume}/${availableVolume}` : volume
      const positionTone = quantityMode && signedVolume ? targetDirectionClass(signedVolume) : undefined
      const quantitiesCell = <td className={`num h-8 ${PREVIEW_NUMBER} text-ink-2`}>
        <span className={numberTextClass} title={numberTextClass ? quantities : undefined}>
          {positionTone ? <span className={positionTone}>{volume}</span> : volume}
          {showAvailableVolume && `/${availableVolume}`}
        </span>
      </td>
      const weightValue = percent == null ? '—' : percent.toFixed(2)
      const value = marketValue == null ? '—' : withCurrency(columnAmount(Math.abs(marketValue), compactValue), currency)
      const targetQuantity = holding.quantityTarget?.target_quantity ?? holding.snapshotQuantity
      const keep = forbidden && quantityMode && !strategyQuantity
      const targetValue = keep ? '保留原仓' : quantityMode ? quantityText(targetQuantity, quantityLabel) : weight
      const referenceTime = holding.quantityTarget?.reference_quote_time
      const referenceLabel = referenceTime ? `参考价 ${formatBeijingTimestamp(referenceTime)}` : undefined
      const directionValue = quantityMode ? targetQuantity : percent
      const targetTone = !keep && directionValue ? targetDirectionClass(directionValue) : undefined
      return (
        <tr key={holding.key} onClick={onSelect ? () => onSelect(holding.symbol, false) : undefined}
          className={`border-t border-line text-[13.5px] first:border-t-0 ${onSelect ? 'cursor-pointer hover:bg-fill has-[:focus-visible]:bg-fill' : ''}`}>
          <td className={`h-8 max-w-0 ${SYMBOL_CELL} text-[14px] font-[560] text-ink-1`}>{onSelect ? <button type="button" aria-haspopup="dialog" aria-label={`查看 ${holding.symbol}${label ? `（${label}）` : ''} 持仓与目标`}
            onClick={event => { event.stopPropagation(); onSelect(holding.symbol, event.detail === 0) }}
            className="flex min-h-8 w-full cursor-pointer items-center gap-1.5 text-left focus-visible:rounded-sm focus-visible:outline-2 focus-visible:outline-accent">
            <OverflowText text={securityLabel(holding.symbol)} />
            {label && <span className={`shrink-0 rounded-sm px-1 text-[12px] ${forbidden ? 'bg-warn-tint text-warn' : 'bg-fill text-(--palette-wheat)'}`}>{label}</span>}
          </button> : <OverflowText text={securityLabel(holding.symbol)} className="block" />}</td>
          {quantityMode && quantitiesCell}
          <td className={`num h-8 ${PREVIEW_NUMBER} ${needsAdjustment ? 'font-semibold text-warn' : 'text-ink-2'}`}>
            <span className={targetTone ? `${numberTextClass ?? ''} ${targetTone}`.trim() : numberTextClass}
              title={referenceLabel ? `${targetValue} · ${referenceLabel}` : numberTextClass ? targetValue : undefined}>{targetValue}</span>
            {referenceLabel && <span className="sr-only"> · {referenceLabel}</span>}
            {needsAdjustment && <span className="sr-only"> · 待调整</span>}
          </td>
          {!quantityMode && quantitiesCell}
          {positionValueLabel && <td className={`num h-8 ${PREVIEW_NUMBER} font-medium text-ink-1`}>
            <span className={numberTextClass} title={numberTextClass ? value : undefined}>{value}</span>
          </td>}
          {showWeight && <td className={`num h-8 ${PREVIEW_NUMBER} text-ink-2`}>
            <span className={numberTextClass} title={numberTextClass ? weightValue : undefined}>{weightValue}</span>
          </td>}
          {estimateEnabled && <td className={`num h-8 ${PREVIEW_NUMBER}`}>
            <span className={numberTextClass}><EstimatePnl value={position && holdingPnl(position)} /></span>
          </td>}
        </tr>
      )
    })
  }, [holdings, securityLabel, symbolControls, estimate, observed, quantityMode, strategyQuantity, quantityLabel, showAvailableVolume, currency, positionValueLabel,
    compactValue, showWeight, estimateEnabled, numberTextClass, onSelect])

  return (
    <div className="relative min-w-0">
      <div
        ref={viewport}
        tabIndex={0}
        role="region"
        aria-label="持仓表"
        style={{ height }}
        className="quiet-scrollbar relative min-w-0 overflow-auto overscroll-contain scroll-pt-8 pr-1 [scrollbar-gutter:stable] focus-visible:outline focus-visible:outline-1 focus-visible:outline-offset-2 focus-visible:outline-line"
      >
        <table ref={table} aria-label={quantityMode ? '目标数量与持仓' : '当前持仓'}
          className={`${widths ? 'table-fixed' : 'w-full table-auto'} border-separate border-spacing-0`}
          style={widths ? { width: `max(100%, calc(${SYMBOL_MIN_WIDTH} + ${widths.reduce((total, width) => total + width, 0)}px))` } : undefined}>
          {widths && <colgroup><col />{widths.map((width, index) => <col key={index} style={{ width }} />)}</colgroup>}
          <thead className="sticky top-0 z-[1] bg-card">
            <tr ref={headerRow} className="text-[12px] font-medium text-ink-3">
              {headers.map((label, index) => {
                const resizeIndex = index - 1
                const resizeLabel = headers[resizeIndex]
                const column = columns[resizeIndex]
                const neighbor = columns[index]
                const currentWidth = column?.width ?? 0
                const min = column?.min ?? 0
                const max = currentWidth + (neighbor ? neighbor.width - neighbor.min : 0)
                const clamp = (width: number) => Math.min(max, Math.max(min, width))
                const cellClass = index === 0 ? SYMBOL_CELL : PREVIEW_NUMBER
                return <th key={label} scope="col"
                  style={index === 0 ? { minWidth: SYMBOL_MIN_WIDTH } : undefined}
                  className={`relative h-8 whitespace-nowrap border-b border-line align-middle font-medium ${cellClass}`}>
                  {positionValueLabel && index === valueColumn
                    ? <AmountColumnLabel label={label} compact={compactValue} onToggle={() => setCompactValue(value => !value)} />
                    : <span className={numberTextClass}>{label}</span>}
                  {canResize && index > 0 && <ResizeHandle
                    aria-label={`调整${resizeLabel}列宽`} orientation="vertical" showGrip={false}
                    value={currentWidth} min={min} max={max} step={8}
                    aria-valuetext={`${Math.round(currentWidth)} 像素`}
                    title={`拖动调整相邻两列宽度 · 双击贴合${resizeLabel}`}
                    className="absolute inset-y-2 left-0 w-2 -translate-x-1/2"
                    valueAt={(_, { initial, delta }) => initial + delta}
                    onResizeChange={dragging => { if (!dragging) setGuide(null) }}
                    onChange={next => previewBoundary(resizeIndex, next)}
                    onCommit={next => moveBoundary(resizeIndex, next)}
                    onReset={() => moveBoundary(resizeIndex, clamp(column.fit))}
                  />}
                </th>
              })}
            </tr>
          </thead>
          <tbody>
            {holdings == null ? (
              Array.from({ length: 5 }, (_, index) => (
                <tr key={index} className="border-t border-line first:border-t-0">
                  <td className={`h-8 max-w-0 ${SYMBOL_CELL}`}>
                    <Skeleton className="h-3 w-12" />
                  </td>
                  <td className={`h-8 ${PREVIEW_NUMBER}`}>
                    <Skeleton className="ml-auto h-3 w-9" />
                  </td>
                  <td className={`h-8 ${PREVIEW_NUMBER}`}>
                    <Skeleton className="ml-auto h-3 w-12" />
                  </td>
                  {headers.slice(3).map(label => <td key={label} className={`h-8 ${PREVIEW_NUMBER}`}>
                    <Skeleton className="ml-auto h-3 w-14" />
                  </td>)}
                </tr>
              ))
            ) : holdings.length === 0 ? (
              <tr>
                <td colSpan={headers.length} className="h-40 text-[14px] text-ink-3">
                  {observed ? '当前空仓' : '持仓尚未查询'}
                </td>
              </tr>
            ) : (
              holdingRows
            )}
          </tbody>
        </table>
        {/* 保持 table 的兄弟节点不变，避免拖动开始和结束时重新匹配整表的 :last-child 规则。 */}
        <div aria-hidden="true" hidden={!guide} className="pointer-events-none absolute z-[2] w-px bg-accent" style={guide ?? undefined} />
      </div>
      {!!holdings?.length && <EdgeScrollHints target={viewport} label="持仓表" stickyHeader />}
    </div>
  )
}

