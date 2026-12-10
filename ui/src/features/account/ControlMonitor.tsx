import { useAccountSettingsLink } from '@/features/account/useAccountSettingsLink'
import { useRef, useState } from 'react'
import { X } from 'lucide-react'
import { Segmented } from '@/components/ui/Segmented'
import { OverflowText } from '@/components/ui/OverflowText'
import { Tooltip } from '@/components/ui/Tooltip'
import type { AccountControlPolicyEditorModel } from '@/types/api'
import { Link } from '@/components/ui/nav'
import {
  OPERATIONS, CONTROL_WINDOWS, operationName, metricLabel, controlCandidates, searchControlCandidates, canAddMetric,
  readControlPreferences,
  saveControlPreferences,
} from '@/features/account/controlPreferences'
import { useLiveControl, type ControlFrame, type ControlRule } from '@/stores/liveControl'
import { useControlQuotaWarnings } from '@/features/account/useControlQuotaWarnings'
import { quotaOperationName, quotaStageName } from '@/features/account/controlWarnings'
import { InkRewrite } from '@/components/ui/InkRewrite'
import { NumberTicker } from '@/components/ui/NumberTicker'

function metricRules(frame: ControlFrame | undefined): ControlRule[] {
  return frame?.rules ?? []
}
function controlValue(rule: ControlRule | undefined, live: boolean) {
  if (!rule || rule.value == null) return '未知'
  return <>{live ? <NumberTicker value={rule.value} /> : rule.value}{rule.limit === 0 ? '/0（禁用）'
    : rule.limit == null ? '（无限制）' : `/${rule.limit}`}</>
}

export function ControlSummarySettings({ accountId, model, names, frame, search }: {
  search: string
  accountId: number
  model: AccountControlPolicyEditorModel
  names: Record<string, string>
  frame: ControlFrame | undefined
}) {
  const [selected, setSelected] = useState(() => readControlPreferences(accountId))
  const [draft, onDraftChange] = useState(selected)
  const [adding, setAdding] = useState(false)
  const [query, setQuery] = useState('')
  const [operation, setOperation] = useState<string | null>(null)
  const searchRef = useRef<HTMLInputElement>(null)
  const addRef = useRef<HTMLButtonElement>(null)
  const listRef = useRef<HTMLDivElement>(null)
  const rowsRef = useRef<HTMLDivElement>(null)
  const backRef = useRef<HTMLButtonElement>(null)
  const scroll = useRef(0)
  const candidates = searchControlCandidates(controlCandidates(model?.operations ?? [], Object.keys(model?.effective_policy.operations ?? {}), metricRules(frame)), query)
  const focusRow = (index: number) => requestAnimationFrame(() => rowsRef.current?.children[index]?.querySelector<HTMLButtonElement>('button[aria-pressed="true"]')?.focus())
  const add = (window: string) => {
    const id = `account:${operation}:${window}`
    if (!canAddMetric(draft, id)) return
    onDraftChange([...draft, id]); setAdding(false); setOperation(null); setQuery(''); focusRow(draft.length)
  }
  const visibleMetrics = draft.filter(id => (metricLabel(id, false, names) + ' ' + id).toLowerCase().includes(search))
  const dirty = JSON.stringify(draft) !== JSON.stringify(selected)
  return <section className="mt-4">
      <div className="rounded-card bg-card px-4 py-3">
        <h3 className="text-xs font-medium text-ink-3">账户摘要预览</h3>
        <div className="num mt-2 flex min-h-6 flex-wrap items-baseline gap-x-4 gap-y-1 text-sm">
          {draft.map(id => <span key={id}>{metricLabel(id, true, names)} <strong className="font-semibold">{controlValue(metricRules(frame).find(rule => rule.id === id), false)}</strong></span>)}
          {!draft.length && <span className="text-ink-3">请选择至少一项指标</span>}
        </div>
      </div>
      <h3 className="mb-1 mt-5 text-sm font-semibold">显示指标</h3>
        <div ref={rowsRef} className="divide-y divide-line">
          {draft.map((id, index) => {
            const [, key, window] = id.split(':')
            const name = operationName(key, names)
            // 窗口是行内可变值，不参与行身份，避免切换时重建滑块。
            return <div hidden={!visibleMetrics.includes(id)} key={`${key}:${index}`} className="flex items-center gap-3 py-2.5">
              <OverflowText text={name} className="min-w-0 flex-1 text-sm" />
              <div role="group" aria-label={`${name}时间窗口`}><Segmented size="sm" value={window} options={CONTROL_WINDOWS.map((item) => ({ ...item, disabled: item.value !== window && draft.includes(`account:${key}:${item.value}`), label: `${item.label}${item.value !== window && draft.includes(`account:${key}:${item.value}`) ? '（已添加）' : ''}` }))} onChange={(value) => {
                if (draft.includes(`account:${key}:${value}`)) return
                onDraftChange(draft.map((old, i) => i === index ? `account:${key}:${value}` : old)); focusRow(index)
              }} /></div>
              <button type="button" aria-label={`移除${name}${window === 'per_day' ? '今日' : '本分钟'}`} className="rounded-lg p-2 text-ink-3 hover:bg-fill hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent" onClick={() => {
                onDraftChange(draft.filter((old) => old !== id))
                if (draft.length > 1) focusRow(Math.min(index, draft.length - 2)); else requestAnimationFrame(() => addRef.current?.focus())
              }}><X size={14} aria-hidden /></button>
            </div>
          })}
        </div>
        {search && !visibleMetrics.length && <p className="py-3 text-sm text-ink-3">没有匹配的已选指标</p>}
        {draft.length < 3 ? <button ref={addRef} type="button" aria-expanded={adding} className="mt-2 rounded-lg bg-fill px-3 py-1.5 text-sm font-medium text-ink-1" onClick={() => {
          setAdding(!adding); setOperation(null)
          if (!adding) requestAnimationFrame(() => searchRef.current?.focus())
        }}>{adding ? '收起' : '＋ 添加指标'}</button> : <p className="py-2 text-xs text-ink-3">最多显示三项，移除一项后可添加</p>}
        <div inert={!adding || draft.length >= 3} className={`grid transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${adding && draft.length < 3 ? 'grid-rows-[1fr]' : 'grid-rows-[0fr]'}`}>
          <div className="min-h-0 overflow-hidden">
            <div hidden={operation !== null}>
              <input ref={searchRef} aria-label="搜索操作" placeholder="搜索操作…" value={query} onChange={(event) => { setQuery(event.target.value); if (listRef.current) listRef.current.scrollTop = 0 }} className="my-2 h-8 w-full rounded-[7px] border border-line bg-field px-2.5 text-[13px] text-ink-1 outline-none placeholder:text-ink-3 focus:border-accent" />
              <div ref={listRef} className="max-h-[min(240px,35vh)] overflow-y-auto overscroll-contain">
                {candidates.map((row, index) => <div key={row.key}>
                  {!query.trim() && row.category !== candidates[index - 1]?.category && <h4 className="py-1 text-xs text-ink-3">{row.category}</h4>}
                  <button type="button" aria-label={`添加${row.name}`} className="flex w-full items-center gap-2 border-b border-line py-2 text-left text-sm" onClick={() => {
                    scroll.current = listRef.current?.scrollTop ?? 0; setOperation(row.key); requestAnimationFrame(() => backRef.current?.focus())
                  }}><OverflowText text={row.name} className="min-w-0 flex-1" /><span className="text-xs text-ink-3">{CONTROL_WINDOWS.filter((window) => draft.includes(`account:${row.key}:${window.value}`)).map((window) => `${window.label}已添加`).join(' · ')}</span><span aria-hidden>›</span></button>
                </div>)}
                {!candidates.length && <p className="py-2 text-xs text-ink-3">暂无匹配操作</p>}
              </div>
            </div>
            <div hidden={operation === null} className="space-y-2 pb-2">
              <button ref={backRef} type="button" className="text-sm text-accent" onClick={() => { setOperation(null); requestAnimationFrame(() => { if (listRef.current) listRef.current.scrollTop = scroll.current; searchRef.current?.focus() }) }}>返回操作列表</button>
              <p className="text-sm">{operationName(operation ?? '', names)}</p>
              <div className="flex gap-2">{CONTROL_WINDOWS.map((window) => {
                const exists = draft.includes(`account:${operation}:${window.value}`)
                return <button key={window.value} type="button" disabled={exists || draft.length >= 3} aria-label={`添加${operationName(operation ?? '', names)}${window.label}`} className="rounded-lg border border-line px-3 py-2 text-sm disabled:text-ink-3" onClick={() => add(window.value)}>{window.label}{exists ? '（已添加）' : ' ＋'}</button>
              })}</div>
            </div>
          </div>
        </div>
        <div className="mt-3 flex items-center justify-between gap-3 border-t border-line pt-3">
          <p className="text-xs leading-5 text-ink-3">可显示 1～3 项。偏好保存在此浏览器，仅用于当前账户。</p>
          {dirty && <button type="button" disabled={!draft.length} className="shrink-0 rounded-lg bg-accent-solid px-3 py-2 text-sm font-medium text-on-accent disabled:opacity-45" onClick={() => {
            saveControlPreferences(accountId, draft)
            setSelected(draft)
          }}>保存摘要设置</button>}
        </div>
  </section>
}

export function AccountControlSummary({ accountId }: { accountId: number }) {
  return <AccountControlSummaryContent key={accountId} accountId={accountId} />
}

function AccountControlSummaryContent({ accountId }: { accountId: number }) {
  const settingsLink = useAccountSettingsLink()
  const frame = useLiveControl((state) => state.frames[accountId])
  const warnings = useControlQuotaWarnings(frame)
  const submissionWarnings = frame?.submission_monitor?.metrics.filter(metric => metric.state === 'reached') ?? []
  const selected = readControlPreferences(accountId)
  const names = OPERATIONS
  const rules = metricRules(frame)
  const live = frame?.status === 'running' && !frame.stale && !frame.incomplete
  const stale = Boolean(frame?.stale && !frame.waiting_total && !frame.incomplete)
  const updatedAt = frame?.sampled_at_ms != null
    ? new Date(frame.sampled_at_ms).toLocaleTimeString('zh-CN', { timeZone: frame.timezone ?? 'Asia/Shanghai', hour12: false })
    : null
  const freshness = updatedAt
    ? `${stale ? '统计待更新 · 最后更新于' : '统计更新于'} ${updatedAt}`
    : stale ? '统计待更新 · 尚无更新时间' : '尚未收到流控统计'
  return <Tooltip content={freshness}><Link
      {...settingsLink(accountId, 'control')}
      onClick={event => event.stopPropagation()}
      className="group flex min-w-0 max-w-full flex-none cursor-pointer items-center gap-1.5 border-0 bg-transparent p-0 text-left text-[14px]"
    >
      <span className="flex flex-none items-center gap-1.5 text-ink-3">
        流控
        <span role={stale ? 'img' : undefined} aria-label={stale ? '统计待更新' : undefined} aria-hidden={!stale}
          className={`h-1.5 w-1.5 flex-none rounded-full ${stale ? 'bg-warn' : 'bg-transparent'}`} />
      </span>
      <span data-config-value className="num min-w-0 font-medium text-ink-1 group-hover:underline">
        {selected.map((id, index) => <span key={id}>{index > 0 && ' · '}{metricLabel(id, true, names)} {controlValue(rules.find((rule) => rule.id === id), live)}</span>)}
      </span>
      {warnings.length > 0 && <span className="min-w-0 text-warn"><InkRewrite overflow text={warnings.map(warning => `${quotaOperationName(warning.operation)}${quotaStageName(warning.stage)}${warning.stale ? '（待更新）' : ''}`).join(' · ')} /></span>}
      {submissionWarnings.length > 0 && <span className="min-w-0 text-warn"><InkRewrite overflow text={submissionWarnings.map(metric => `${metric.metric === 'order_calls' ? '报单调用' : '报撤合计'}已达阈值${frame?.stale ? '（待更新）' : ''}`).join(' · ')} /></span>}
      {frame?.waiting_total ? <span className="flex-none text-warn">等待</span>
        : frame?.incomplete ? <span className="flex-none text-warn">不完整</span>
        : !stale && frame?.records.some((record) => record.decision === 'blocked') ? <span className="flex-none text-warn">部分请求阻断</span> : null}
    </Link></Tooltip>
}
