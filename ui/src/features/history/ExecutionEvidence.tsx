import { useSecurityNames } from '@/features/instrumentCatalog/useSecurityNames'
import { fmtTradePrice } from '@/lib/format'
import { directionChip } from '@/components/ui/directionChip'
import { describeFailureText } from '@/features/account/failureReason'
import { useState, type ReactNode } from 'react'
import { JournalEvidenceTable, JournalLoadingRow } from '@/components/ui/JournalRecord'
import { Segmented } from '@/components/ui/Segmented'
import { amount, lossClass, quantityText } from '@/features/history/costs'
import { snapshotPositions, quantityUnit } from '@/features/history/executionEvidenceModel'
import { plannedPositionAction, type SymbolChain, type ExecutionDetailModel } from '@/features/account/executionDetail'
import type { BrokerCapability } from '@/types/api'

const actions = { open: '建仓', close: '平仓', increase: '加仓', reduce: '减仓', flip: '翻向', aligned: '持仓不变', skipped: '跳过', failed: '未完成', unknown: '持仓变化未知' }

const chip = 'inline-block rounded-chip px-2 py-0.5 text-xs'
const increase = 'bg-position-increase/10 text-position-increase'
const reduce = 'bg-position-reduce/10 text-position-reduce'
const neutral = 'bg-fill text-ink-2'
const actionTone = { open: increase, increase, close: reduce, reduce, aligned: neutral, flip: neutral, skipped: neutral, unknown: neutral }

export function ActionChip({ action, quantity }: { action: SymbolChain['action']; quantity?: string }) {
  return <span className={`${chip} ${action === 'failed' ? 'bg-warn-soft text-warn' : actionTone[action]}`}>{[actions[action], quantity].filter(Boolean).join(' ')}</span>
}

function PositionPlan({ before, target, directionReference, unit }: { before: number | null; target: number | null; directionReference: number | null; unit: string }) {
  const qty = (n: number) => [quantityText(Math.abs(n)), unit].filter(Boolean).join(' ')
  const plan = before != null && target != null ? plannedPositionAction(before, target) : null
  const plannedQty = before != null && target != null && plan !== 'aligned' && plan !== 'flip' ? qty(target - before) : ''
  const planPosition = (n: number | null) => {
    if (n == null) return '—'
    const showSide = n !== 0 && (plan === 'flip' || directionReference == null || Math.sign(n) !== Math.sign(directionReference))
    return showSide ? `${n > 0 ? '净多' : '净空'} ${qty(n)}` : qty(n)
  }
  return <>
      {plan && <span className="me-2"><ActionChip action={plan} quantity={plannedQty} /></span>}
      <span className="num text-ink-2">{planPosition(before)} → {planPosition(target)}</span>
  </>
}

function ActionRow({ row, label, unit, showSizing }: { row: SymbolChain; label: string; unit: string; showSizing: boolean }) {
  const { observedBefore: before, observedAfter: after, target, filled } = row
  const qty = (n: number) => [quantityText(Math.abs(n)), unit].filter(Boolean).join(' ')
  const direction = (n: number) => n > 0 ? '净多' : n < 0 ? '净空' : '净仓为零'
  const gap = target != null && after != null ? Math.abs(target - after) : null
  const incomplete = row.action === 'failed' || (row.reached === false && row.action !== 'skipped')
  const reason = describeFailureText(row.reason, gap != null ? '' : undefined).human
  const hasTrades = !!row.tca?.n_trades || row.orders.some(order => (order.filled_volume ?? 0) > 0 || order.trades?.length)
  const fills = filled ? `${filled > 0 ? '净买入' : '净卖出'} ${qty(filled)}` : hasTrades ? '净成交为零' : '未记录成交'
  const updated = row.orders.some(order => order.snapshot_filled_volume != null)
  const position = row.positionPending ? '执行后持仓待核对' : after == null ? '执行后持仓未知'
    : updated ? `执行结束时持仓 ${qty(after)}`
    : `${before === after ? '仍持' : '现持'} ${qty(after)}`
  const loss = row.tca?.slippage_bps == null ? null : -row.tca.slippage_bps
  const status = incomplete ? '未完成' : row.action === 'skipped' ? '跳过' : row.reached === true ? '已到位' : '到位状态未知'
  return <tr className="border-t border-line">
    <td>{label}<span className={`ms-2 ${directionChip(after)}`}>{after == null ? '方向未知' : direction(after)}</span></td>
    <td>
      <PositionPlan before={before} target={target} directionReference={after} unit={unit} />
      {showSizing && row.sizing?.reference_price != null && <div className="num text-xs text-ink-3">
        换算价 {quantityText(row.sizing.reference_price)}
      </div>}
    </td>
    <td className="whitespace-normal">
      <span className={incomplete ? `${chip} bg-warn-soft text-warn` : 'text-ink-2'}>{status}</span>
      <span className="ms-2">{filled !== 0 ? <span className={directionChip(filled)}>{fills}</span> : fills}，{position}{gap != null && gap > 0 && `，距目标 ${qty(gap)}`}</span>
      {updated && <div className="text-xs text-ink-2">成交量含后续确认的成交</div>}
      {row.positionPending && row.queriedAfter != null && <div className="text-xs text-ink-2">
        交易接口查询 {direction(row.queriedAfter)} {qty(row.queriedAfter)}
      </div>}
      {reason && <div className="text-xs text-ink-2">{reason}</div>}
    </td>
    <td className="num">{fmtTradePrice(row.tca?.arrival_mid)} → {fmtTradePrice(row.avgPrice)}
      {loss != null && <span className={`ms-2 ${lossClass(loss)}`}> {amount(loss)} BP</span>}
    </td>
  </tr>
}

type ActionsTableProps = { model: ExecutionDetailModel | null; units?: BrokerCapability['units']; currency: string; hideNoop?: boolean; signalUnit?: string }

export function ExecutionActionsTable({ model, units, currency, hideNoop, signalUnit }: ActionsTableProps) {
  const involved = signalUnit != null ? model?.symbols : model?.symbols.filter(s =>
    s.action !== 'aligned' || s.filled !== 0 || s.broken || s.positionPending || s.reached === false || s.orders.length > 0)
  const securityLabel = useSecurityNames(involved?.map(row => row.symbol) ?? [])
  if (model && !involved?.length) {
    if (hideNoop && model.hasReconciliation) return null
    const emptyPositions = snapshotPositions(model.artifacts, 'account_snapshot')?.length === 0 && snapshotPositions(model.artifacts, 'account_snapshot_before')?.length === 0
    return <p className="py-3 text-ink-3">{model.hasReconciliation ? emptyPositions ? '空仓 · 本次无需交易' : '本次无调仓动作' : '历史记录无逐品种对账证据'}</p>
  }
  return <JournalEvidenceTable label="本次调仓"><thead className="text-ink-3"><tr><th>品种</th><th>调仓计划</th><th>执行结果</th><th>成交表现 <span className="text-xs font-normal">到达中间价 → 成交均价 · 滑点损耗</span></th></tr></thead>
        <tbody key={model ? 'data' : 'pending'} className={model ? 'motion-safe:animate-[panel-fade-in_150ms_ease-out]' : undefined}>
          {!model && <JournalLoadingRow columns={4} />}
          {involved?.map(row => <ActionRow key={row.symbol} label={securityLabel(row.symbol)} row={row} showSizing={signalUnit != null}
            unit={signalUnit ?? quantityUnit(units, row.symbol, currency)} />)}
        </tbody></JournalEvidenceTable>
}

export function ExecutionEvidence({ model, links, units, currency, view: controlledView, onViewChange }: { model: ExecutionDetailModel | null; links?: ReactNode; units?: BrokerCapability['units']; currency: string; view?: 'actions' | 'positions'; onViewChange?: (view: 'actions' | 'positions') => void }) {
  const [localView, setLocalView] = useState<'actions' | 'positions'>('actions')
  const view = controlledView ?? localView
  const setView = onViewChange ?? setLocalView
  const before = model && snapshotPositions(model.artifacts, 'account_snapshot_before')
  const after = model && snapshotPositions(model.artifacts, 'account_snapshot')
  const hasFill = model?.symbols.some(s => s.filled !== 0 || s.orders.some(o => (o.filled_volume ?? 0) > 0))
  const flat = after?.length === 0
  const state = !model ? '持仓变化' : flat ? hasFill ? '执行后空仓' : before?.length === 0 ? '持续空仓' : '执行后空仓' : after ? `执行后持仓 ${new Set(after.map(p => p.symbol)).size} 个品种` : '持仓状态未知'
  return <div data-testid="execution-evidence" className="pb-2" aria-busy={!model}>
    {model?.terminationWarning && (
      <p role="status" className="mb-2 rounded bg-warn-soft px-2.5 py-1.5 text-sm text-warn">{model.terminationWarning}</p>
    )}
    <div className="mb-2 grid grid-cols-[1fr_auto] items-center gap-x-4 gap-y-1 lg:grid-cols-[auto_1fr_auto]">
      <span className="text-sm">{state}</span>
      {links && <div className="col-span-2 row-start-2 lg:col-span-1 lg:col-start-2 lg:row-start-1">{links}</div>}
      <Segmented className="col-start-2 row-start-1 justify-self-end lg:col-start-3 [&_button]:min-h-6!" size="sm" value={view} options={[{ value: 'actions', label: '本次调仓' }, { value: 'positions', label: '全部持仓' }]} onChange={setView} />
    </div>
    <div className="overflow-x-auto">{view === 'positions' ? model && after == null ? <p className="py-3 text-ink-3">执行后持仓快照缺失或不可用</p> : after?.length === 0 ? <p className="py-3 text-ink-3">执行后空仓</p> : <JournalEvidenceTable><thead className="text-ink-3"><tr><th>品种</th><th>方向</th><th>执行后持仓</th></tr></thead><tbody key={model ? 'data' : 'pending'} className={model ? 'motion-safe:animate-[panel-fade-in_150ms_ease-out]' : undefined}>{!model && <JournalLoadingRow columns={3} />}{after?.map((p, i) => <tr key={`${p.symbol}:${i}`} className="border-t border-line"><td>{p.symbol}</td><td className={p.direction === '多头' ? 'text-up' : p.direction === '空头' ? 'text-down' : undefined}>{p.direction || '—'}</td><td>{quantityText(p.volume)} {quantityUnit(units, p.symbol, currency)}</td></tr>)}</tbody></JournalEvidenceTable>
      : <ExecutionActionsTable model={model} units={units} currency={currency} />}
    </div>
  </div>
}
