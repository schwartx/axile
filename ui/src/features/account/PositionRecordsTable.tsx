import { useSecurityNames } from '@/features/instrumentCatalog/useSecurityNames'
import { memo, useId } from 'react'
import { useRecordDetails } from '@/features/account/useRecordDetails'
import { ChevronDown } from 'lucide-react'
import { directionChip } from '@/components/ui/directionChip'
import { OverflowText } from '@/components/ui/OverflowText'
import { RECORD_DETAILS_CELL, RECORD_ROW, RecordTable, type RecordColumn } from '@/features/account/RecordTable'
import { referencePriceLabel, positionAttributes, positionEvidence, positionColumns, positionColumnText, positionCommonNumber, positionCurrencyUnit, positionDecimalText, positionDetails, positionDirection, positionNumber, positionText, positionValueLabel, recordObject } from '@/features/account/positionRecordsModel'
import type { PositionColumn, Position } from '@/features/account/positionRecordsModel'
import { isLivePosition } from '@/lib/derive'
import type { BrokerCapability } from '@/types/api'

interface Props {
  positions: Position[]
  broker_type?: string
  units?: BrokerCapability['units']
  currency?: string
  loading?: boolean
  emptyText: string
}

function positionPanelData(position: Position, broker_type?: string) {
  const extra = positionEvidence(position)
  const provenance = recordObject(extra.market_value_provenance)
  const nativeRows = Array.isArray(extra.native_positions) ? extra.native_positions.map(recordObject) : []
  const fields = positionDetails(position, broker_type)
  const detail = isLivePosition(position) ? position : {
    nativeSymbol: position.native_symbol, quoteAsset: position.quote_asset, combinationOrigin: position.combination_origin,
    lastPrice: position.last_price, volumeMultiple: position.volume_multiple, quoteUpdateTime: position.quote_update_time,
    valuationSource: position.valuation_source, valuationReason: position.valuation_reason,
  }
  const evidence = [
    ['原生品种代码', detail.nativeSymbol || extra.gm_symbol || extra.tq_symbol], ['计价币种', positionCurrencyUnit(detail.quoteAsset ?? extra.quote_asset)],
    ['组合持仓来源', detail.combinationOrigin ?? extra.combination_origin],
    ['估值价格', detail.lastPrice != null ? positionDecimalText(detail.lastPrice) : extra.valuation_status === 'priced' ? positionDecimalText(extra.last_price) : provenance.source === 'tq_last_price' ? positionDecimalText(provenance.price) : null], ['合约乘数', detail.volumeMultiple ?? extra.volume_multiple ?? provenance.multiplier],
    ['行情时间', detail.quoteUpdateTime ?? extra.quote_update_time ?? provenance.quote_time], ['估值来源', referencePriceLabel(detail.valuationSource ?? extra.valuation_source) ?? detail.valuationSource ?? extra.valuation_source ?? provenance.source],
    ['估值状态', extra.valuation_status], ['估值缺失原因', detail.valuationReason ?? extra.valuation_reason ?? provenance.reason],
  ].filter(([, value]) => value != null && value !== '')
  return fields.length || evidence.length || nativeRows.length ? { fields, evidence, nativeRows } : null
}

type PanelData = ReturnType<typeof positionPanelData>

function PositionPanel({ fields, evidence, nativeRows }: NonNullable<PanelData>) {
  return <div className="@container pb-4 text-xs text-ink-2">
    <dl className="grid grid-cols-1 gap-x-6 gap-y-2 @xl:grid-cols-2 @4xl:grid-cols-3">
      {[...fields.map(field => [field.label, field.text]), ...evidence].map(([label, text]) => <div key={String(label)} className="grid min-w-0 grid-cols-[140px_minmax(0,1fr)] gap-x-3"><dt className="text-ink-3">{String(label)}</dt><dd className="min-w-0 break-all">{String(text)}</dd></div>)}
    </dl>
    {nativeRows.length > 0 && <div className="mt-3 border-t border-line pt-3"><p className="mb-2 text-ink-3">柜台持仓分项</p>{nativeRows.map((row, index) => <p key={index} className="py-1">{({ '1': '投机', '2': '套利', '3': '套保', '5': '做市' } as Record<string, string>)[String(row.hedge_flag)] ?? '投机套保未记录'} · {row.position_date === '1' ? '今仓记录' : row.position_date === '2' ? '昨仓记录' : '持仓记录'} · 持仓 {positionText(row.volume)} · 今仓 {positionText(row.today_volume)} · 持仓盈亏 {positionDecimalText(row.position_profit)} · 占用保证金 {positionDecimalText(row.margin)}</p>)}</div>}
  </div>
}

interface RowProps extends Omit<Props, 'positions' | 'emptyText'> {
  position: Position
  label: string
  columns: PositionColumn[]
  showDetailsColumn: boolean
  details: PanelData
}

const PositionRow = memo(function PositionRow({ position, label, broker_type, units, currency, columns, showDetailsColumn, details }: RowProps) {
  const { expanded, mounted, toggle } = useRecordDetails()
  const panel = useId()
  const attrs = positionAttributes(position)
  const direction = positionDirection(position)
  const side = direction === '多头' ? 1 : direction === '空头' ? -1 : null
  const quantity = (key: 'volume' | 'available_volume') => {
    const value = positionText(positionCommonNumber(position, key, broker_type))
    return value !== '—' && units?.quantity_label ? `${value} ${units.quantity_label}` : value
  }
  const value = positionDecimalText(positionCommonNumber(position, 'market_value', broker_type))
  const currencyUnit = positionCurrencyUnit(currency)
  const source = referencePriceLabel(isLivePosition(position) ? position.valuationSource : position.valuation_source ?? positionEvidence(position).valuation_source)
  return <tbody className="border-b border-line" data-activity-record>
    <tr className={RECORD_ROW} data-activity-row>
      <td className="font-medium"><OverflowText text={label} className="w-full" /></td>
      <td><span className={directionChip(side)}>{direction}</span></td>
      <td className="num text-right" data-numeric><OverflowText text={quantity('volume')} /></td>
      <td className="num text-right" data-numeric><OverflowText text={quantity('available_volume')} /></td>
      <td className="num text-right" data-numeric><OverflowText text={value !== '—' && currencyUnit ? `${value} ${currencyUnit}` : value} />{source && <span className="block text-xs text-ink-3">{source}</span>}</td>
      {columns.map(column => {
        const pnl = column.pnl ? positionNumber(attrs[column.key]) : null
        return <td key={column.key} data-numeric className={`num text-right ${pnl == null || pnl === 0 ? '' : pnl > 0 ? 'text-up' : 'text-down'}`}><OverflowText text={positionColumnText(position, column, broker_type)} /></td>
      })}
      {showDetailsColumn && <td className={RECORD_DETAILS_CELL}>
        {details && <button type="button" aria-expanded={expanded} aria-controls={panel} aria-label={`${expanded ? '收起' : '展开'}持仓 ${position.symbol} ${direction}`}
          onClick={toggle} className="flex min-h-8 w-full cursor-pointer items-center justify-end text-ink-3 hover:text-ink-1"><ChevronDown size={15} aria-hidden className={`transition-transform duration-200 motion-reduce:transition-none ${expanded ? 'rotate-180' : ''}`} /></button>}
      </td>}
    </tr>
    {details && <tr><td colSpan={6 + columns.length} className="p-0"><div id={panel} aria-hidden={!expanded} inert={!expanded} className={`grid transition-[grid-template-rows,visibility] duration-200 motion-reduce:transition-none ${expanded ? 'visible grid-rows-[1fr]' : 'invisible grid-rows-[0fr]'}`}>
      <div className="sticky left-0 min-h-0 min-w-0 max-w-[calc(92vw-44px)] overflow-hidden">{mounted && <PositionPanel {...details} />}</div>
    </div></td></tr>}
  </tbody>
})

export function PositionRecordsTable(props: Props) {
  const securityLabel = useSecurityNames(props.positions.map(position => position.symbol))
  const nativeColumns = positionColumns(props.broker_type, props.positions)
  const panels = props.positions.map(position => positionPanelData(position, props.broker_type))
  const showDetailsColumn = panels.some(Boolean)
  const columns: RecordColumn[] = [
    { key: 'symbol', label: '品种', grow: 1, sample: 'MA2703', values: () => props.positions.map(position => securityLabel(position.symbol)), maxWidth: 180 },
    { key: 'direction', label: '方向', sample: '净持仓' },
    { key: 'volume', label: '持仓', grow: 1, numeric: true, sample: '99,999.99999999 手' },
    { key: 'available', label: '可用', grow: 1, numeric: true, sample: '99,999.99999999 手' },
    { key: 'market_value', label: positionValueLabel(props.broker_type, props.positions), grow: 1, numeric: true, sample: '999,999.99 瑞郎' },
    ...nativeColumns.map(column => ({ key: column.key, label: column.label, grow: 1, numeric: true, sample: column.key === 'today_yesterday' ? '999 / 999' : '99,999.99',
      values: () => props.positions.map(position => positionColumnText(position, column, props.broker_type)) })),
  ]
  if (showDetailsColumn) columns.push({ key: 'details', label: '详情' })
  return <RecordTable columns={columns} kind="position" loading={props.loading} empty={!props.positions.length} emptyText={props.emptyText}>
    {props.positions.map((position, index) => <PositionRow key={JSON.stringify([position.symbol, position.direction, index])} broker_type={props.broker_type} currency={props.currency} units={props.units} position={position} label={securityLabel(position.symbol)} columns={nativeColumns}
      showDetailsColumn={showDetailsColumn} details={panels[index]} />)}
  </RecordTable>
}
