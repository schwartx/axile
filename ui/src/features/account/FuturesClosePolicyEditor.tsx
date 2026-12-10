import { useId, useRef, useState } from 'react'
import { CircleHelp, Settings } from 'lucide-react'
import { EdgeScrollHints } from '@/components/ui/EdgeScrollHint'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { Segmented } from '@/components/ui/Segmented'
import { InkRewrite } from '@/components/ui/InkRewrite'
import { InputHint } from '@/components/ui/InputHint'
import { Tooltip } from '@/components/ui/Tooltip'
import { Toggle } from '@/features/account/editUi'
import { closePolicySummary, closePriorityLabel } from '@/features/account/futuresClosePolicy'
import type { ClosePriority, FuturesClosePolicy, FuturesCloseCapability } from '@/types/api'

const priorities: { value: ClosePriority; label: string }[] = [
  { value: 'yesterday_first', label: '先昨后今' },
  { value: 'today_first', label: '先今后昨' },
]

function FeeDetails({ fee, shared = false }: { fee: string | null | undefined; shared?: boolean }) {
  if (!fee) return <span className="text-ink-3">—</span>
  return <div className={shared ? 'grid grid-cols-2 gap-x-5 gap-y-2' : 'space-y-2'}>{fee.split('；').map((entry, index) => {
    const match = entry.match(/^([^（）]+)（([^（）]+)）$/)
    return <div key={index} className="min-w-0 space-y-0.5">
      <p className="font-medium text-ink-2">{match ? match[1] : entry}</p>
      {match && <p className="text-xs leading-snug text-ink-3">{match[2]}</p>}
    </div>
  })}</div>
}

/** 账户级平仓规则；完成只写页面草稿，页面保存后才用于后续执行。 */
export function FuturesClosePolicyEditor({ value, capability, onChange, compact = false }: {
  value: FuturesClosePolicy
  capability: FuturesCloseCapability
  onChange: (value: FuturesClosePolicy) => void
  compact?: boolean
}) {
  const rulesRef = useRef<HTMLDivElement>(null)
  const searchId = useId()
  const [open, setOpen] = useState(false)
  const [draft, setDraft] = useState(value)
  const [search, setSearch] = useState('')
  const [error, setError] = useState('')
  const lockable = capability.avoid_close_today_products ?? []
  const setAvoidCloseToday = (product: string) => setDraft((d) => {
    const enabled = d.avoid_close_today ?? lockable
    return { ...d, avoid_close_today: enabled.includes(product) ? enabled.filter((p) => p !== product) : [...enabled, product].sort() }
  })
  const begin = () => { setDraft(structuredClone(value)); setSearch(''); setError(''); setOpen(true) }
  const setPriority = (product: string, priority: ClosePriority) => setDraft((d) => ({ ...d, overrides: { ...d.overrides, [product]: priority } }))
  const restore = (product: string) => setDraft((d) => {
    const overrides = { ...d.overrides }
    delete overrides[product]
    const enabled = d.avoid_close_today ?? lockable
    return { ...d, overrides, avoid_close_today: lockable.includes(product) ? [...new Set([...enabled, product])].sort() : enabled }
  })
  const presets = new Map(capability.presets.map((p) => [p.product, p]))
  const products = [...new Set([...presets.keys(), ...Object.keys(draft.overrides)])].sort()
  const shown = products.filter((p) => `${p} ${presets.get(p)?.exchange ?? ''}`.toUpperCase().includes(search.trim().toUpperCase()))
  const add = () => {
    const product = search.trim().toUpperCase()
    if (!/^[A-Z]+$/.test(product)) { setError('请输入字母品种代码，例如 AG，不填写月份'); return }
    setPriority(product, presets.get(product)?.priority ?? draft.fallback)
    setError('')
  }
  return <>
    <button type="button" onClick={begin} className="inline-flex cursor-pointer items-center gap-2 text-left text-[14px] text-ink-2 hover:text-accent" aria-label="设置平仓规则">
      <InkRewrite text={closePolicySummary(value, compact)} tone="label" />
      <Settings size={16} aria-hidden />
    </button>
    <CenteredModal open={open} title="平仓规则" onClose={() => setOpen(false)} widthClassName="w-[1040px]" scrollBody={false}
      footer={<div className="flex items-center gap-3 border-t border-line px-[22px] py-2">
        <div className="mr-auto flex min-w-0 items-center gap-1.5 text-xs text-ink-3">
          <span>预设 {capability.preset_version}</span>
          <Tooltip content={<>空白表示未知，实际费用以账户费率为准。{capability.notice}</>}>
            <button type="button" aria-label="预设手续费来源" className="shrink-0 cursor-help text-ink-3 hover:text-ink-2"><CircleHelp size={14} aria-hidden /></button>
          </Tooltip>
        </div>
        <button type="button" className="cursor-pointer text-sm text-ink-2" onClick={() => setOpen(false)}>取消</button>
        <button type="button" className="shrink-0 cursor-pointer rounded-lg bg-accent-solid px-3 py-1.5 text-sm text-on-accent" onClick={() => { onChange(draft); setOpen(false) }}>完成</button>
      </div>}>
      <div className="flex min-h-0 flex-1 flex-col gap-3">
        <div className="flex shrink-0 flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            {capability.modes.length > 1 ? <Segmented size="sm" value={draft.mode} options={capability.modes.map((mode) => ({ value: mode, label: mode === 'fee' ? '低手续费优先' : '按品种规则' }))} onChange={(mode) => setDraft((d) => ({ ...d, mode }))} /> : <p className="text-sm text-ink-1">按品种规则</p>}
            <Tooltip content={<>
              <p>{draft.mode === 'fee' ? '低手续费优先；同费或不可比较时：人工覆盖 → 预设 → 默认顺序。' : '人工覆盖 → 程序预设 → 默认顺序。'}</p>
              <p>平仓顺序由常规调仓与清仓共用。不支持选择平今平昨的交易所按交易所规则执行。</p>
              {lockable.length > 0 && <p>平今转锁仓用于 CTP/TQ 各算法的常规调仓：有今仓的方向保留，通过反向开仓达到净仓目标；下一交易日调仓时清理多余旧仓。锁仓占用资金，清仓与风险品种仍直接平仓。</p>}
            </>}>
              <button type="button" aria-label="平仓规则说明" className="shrink-0 cursor-help text-ink-3 hover:text-ink-2"><CircleHelp size={14} aria-hidden /></button>
            </Tooltip>
          </div>
          <div className="flex items-center gap-2">
            <span className="text-xs text-ink-3">默认顺序</span>
            <Segmented size="sm" value={draft.fallback} options={priorities} onChange={(fallback) => setDraft((d) => ({ ...d, fallback }))} />
          </div>
        </div>
        <div className="flex shrink-0 flex-wrap items-center gap-x-3 gap-y-2">
          <div className="relative min-w-0 flex-1 basis-[180px]">
            <input id={searchId} aria-label="搜索或添加品种" value={search} onChange={(e) => { setSearch(e.target.value); setError('') }} className="w-full rounded-lg border border-line bg-transparent px-3 py-1.5 text-sm" />
            <InputHint inputId={searchId} value={search} suggestion="AG" onFill={(value) => { setSearch(value); setError('') }} className="left-[13px] text-sm" />
          </div>
          <button type="button" className="shrink-0 cursor-pointer text-[13px] text-accent" onClick={add}>添加品种</button>
          <button type="button" className="shrink-0 cursor-pointer text-[13px] text-accent disabled:cursor-default disabled:text-ink-3" disabled={!Object.keys(draft.overrides).length && lockable.every((p) => (draft.avoid_close_today ?? lockable).includes(p))} onClick={() => setDraft((d) => ({ ...d, overrides: {}, avoid_close_today: [...lockable].sort() }))}>恢复全部预设</button>
        </div>
        {error && <p role="alert" className="shrink-0 text-xs text-warn">{error}</p>}
        <div className="relative flex min-h-0 min-w-0 max-h-[440px] flex-1 flex-col">
          <div ref={rulesRef} className="isolate min-h-0 flex-1 overflow-auto rounded-lg border border-line">
            <table className="w-full min-w-[620px] text-left text-[13px]">
              <thead className="sticky top-0 z-20 whitespace-nowrap bg-surface"><tr className="border-b border-line text-ink-3"><th className="p-3 font-normal">品种</th><th className="p-3 font-normal">平昨手续费</th><th className="p-3 font-normal">平今手续费</th><th className="p-3 font-normal" aria-live="polite"><InkRewrite text={draft.mode === 'fee' ? '兜底顺序' : '平仓顺序'} tone="label" /></th>{lockable.length > 0 && <th className="p-3 font-normal">平今转锁仓</th>}<th className="p-3 font-normal">来源</th></tr></thead>
              <tbody className="relative z-0">{shown.map((product) => {
                const preset = presets.get(product)
                const locked = (draft.avoid_close_today ?? lockable).includes(product)
                const modified = Object.hasOwn(draft.overrides, product) || (lockable.includes(product) && !locked)
                const priority = draft.overrides[product] ?? preset?.priority ?? draft.fallback
                const sameFee = Boolean(preset?.yesterday_fee) && preset?.yesterday_fee === preset?.today_fee
                return <tr key={product} className="border-b border-line last:border-0">
                  <td className="p-3"><span className="font-medium text-ink-1">{product}</span><span className="ml-2 text-[11px] text-ink-3">{preset?.exchange}</span></td>
                  {sameFee ? <td colSpan={2} className="p-3">
                    <p className="mb-1 text-[11px] text-ink-3">平今、平昨相同</p>
                    <FeeDetails fee={preset?.yesterday_fee} shared />
                  </td> : <>
                    <td className="p-3 align-top"><FeeDetails fee={preset?.yesterday_fee} /></td>
                    <td className="p-3 align-top"><FeeDetails fee={preset?.today_fee} /></td>
                  </>}
                  <td className="p-3">{preset?.can_choose === false ? <span className="text-ink-3">按交易所规则执行</span> : <div role="group" aria-label={`${product} 平仓顺序`} className="whitespace-nowrap"><Segmented size="sm" value={priority} options={priorities} onChange={(next) => setPriority(product, next)} /></div>}</td>
                  {lockable.length > 0 && <td className="p-3">{lockable.includes(product)
                    ? <Toggle on={locked} onClick={() => setAvoidCloseToday(product)} ariaLabel={`${product} 平今转锁仓`} />
                    : <span className="text-ink-3">—</span>}</td>}
                  <td className="p-3 whitespace-nowrap"><span className="inline-grid">
                    <span className={`col-start-1 row-start-1 text-ink-3 ${modified ? 'invisible' : ''}`} aria-hidden={Boolean(modified)}>{preset ? '预设' : `默认${closePriorityLabel(priority)}`}</span>
                    <span className={`col-start-1 row-start-1 ${modified ? '' : 'invisible'}`} aria-hidden={!modified}><span className="text-accent">已修改</span><button type="button" aria-label={`${product} 恢复预设`} className="ml-2 cursor-pointer text-ink-3 hover:text-accent" onClick={() => restore(product)}>恢复预设</button></span>
                  </span></td>
                </tr>
              })}</tbody>
            </table>
            {!shown.length && <p className="p-4 text-sm text-ink-3">没有匹配的品种，可输入字母代码添加。</p>}
          </div>
          <EdgeScrollHints target={rulesRef} label="平仓规则表" stickyHeader />
        </div>
      </div>
    </CenteredModal>
  </>
}
