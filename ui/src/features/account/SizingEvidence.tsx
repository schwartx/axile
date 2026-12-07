import { directionChip } from '@/components/ui/directionChip'
import { useId, useState } from 'react'
import { ChevronDown } from 'lucide-react'
import {
  quantityText,
  sizingFormulas,
  sizingReasonText,
  weightText,
} from '@/features/account/sizingEvidenceModel'
import type { TargetSizingRow } from '@/types/api'

export function SizingEvidence({
  row,
  quantityLabel = '',
  currency = '',
  defaultExpanded = false,
  compact = false,
}: {
  row: TargetSizingRow
  quantityLabel?: string
  currency?: string
  compact?: boolean
  defaultExpanded?: boolean
}) {
  const [open, setOpen] = useState(defaultExpanded)
  const detailId = useId()
  const reason = sizingReasonText(row, quantityLabel)
  const inputValue = row.sizing_mode === 'quantity' ? row.raw_quantity ?? row.account_weight : row.account_weight
  const input = row.sizing_mode === 'quantity' ? quantityText(inputValue, quantityLabel) : weightText(row.account_weight)
  const formulas = sizingFormulas(row, quantityLabel, currency)

  if (compact) {
    const direct = row.sizing_mode === 'quantity' && row.reason_code === 'COMMON.SIZING.EXACT'
      && row.target_quantity != null && inputValue === row.target_quantity
    return <>
      <button type="button" aria-expanded={open} aria-controls={detailId} onClick={() => setOpen(value => !value)}
        className="inline-flex min-h-6 items-center gap-1 whitespace-nowrap rounded-sm text-ink-2 hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent">
        <ChevronDown size={14} aria-hidden className={`text-ink-3 transition-transform duration-200 motion-reduce:transition-none ${open ? '' : '-rotate-90'}`} />
        换算依据
      </button>
      <div id={detailId} inert={!open}
        className={`grid basis-full transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${open ? 'grid-rows-[1fr]' : 'grid-rows-[0fr]'}`}>
        <div className="min-h-0 overflow-hidden">
          <div className="py-1 text-[12.5px] leading-5 text-ink-2">
            {direct ? <>策略直接指定{quantityLabel === '手' ? '手数' : '数量'}，账户可执行目标为 <span className={directionChip(row.target_quantity)}>{quantityText(row.target_quantity, quantityLabel)}</span>。</>
              : <>{row.target_quantity == null && <div>{reason}</div>}{formulas.map(formula => <div key={formula}>{formula}</div>)}</>}
          </div>
        </div>
      </div>
    </>
  }

  return (
    <div>
      <button
        type="button"
        className="group flex min-h-8 w-full items-center gap-2 text-left"
        aria-expanded={open}
        aria-controls={detailId}
        onClick={() => setOpen((value) => !value)}
      >
        <span className="num min-w-0 flex-1 text-[13.5px] text-ink-2"><span className={directionChip(input === '空仓' ? 0 : inputValue)}>{input}</span> → <span className={directionChip(row.target_quantity)}>{quantityText(row.target_quantity, quantityLabel)}</span> · {reason}</span>
        <ChevronDown
          size={15}
          aria-hidden
          className={`flex-none text-ink-3 transition-transform duration-200 motion-reduce:transition-none ${open ? 'rotate-180' : ''}`}
        />
      </button>
      <div
        inert={!open}
        className={`grid transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${open ? 'grid-rows-[1fr]' : 'grid-rows-[0fr]'}`}
      >
        <div id={detailId} className="min-h-0 overflow-hidden">
          <div className="num border-l border-line py-1.5 pl-3 text-[12.5px] leading-5 text-ink-3">
            {formulas.map((formula) => <div key={formula}>{formula}</div>)}
          </div>
        </div>
      </div>
    </div>
  )
}
