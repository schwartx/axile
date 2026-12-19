import { updateAccount } from '@/features/account/updateAccount'
import '@/features/account/controlSettings.css'
import { ControlSummarySettings } from '@/features/account/ControlMonitor'
import { SubmissionMonitor } from '@/features/account/SubmissionMonitor'
/** 账户流控结构化编辑页。界面只展示中文业务语义，内部键仅用于数据索引。 */

import { Fragment, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import type { FocusEvent as ReactFocusEvent } from 'react'
import { ChevronDown, Pencil, Search } from 'lucide-react'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { useReadRecovery } from '@/lib/hooks/useReadRecovery'
import { Segmented } from '@/components/ui/Segmented'
import { Select } from '@/components/ui/Select'
import { StepperNumberInput } from '@/components/ui/StepperNumberInput'
import {
  EditError,
  EditLoading,
  EditSaveBar,
  Section,
} from '@/features/account/editUi'
import {
  countAccountControlOverrides,
  countOperationOverrides,
  normalizedAccountControlOverride,
  normalizedOperationOverride,
  resolveAccountControlPolicy,
  resolveAccountControlRule,
  resolveAccountControlScope,
  sameAccountControlOverride,
} from '@/features/account/accountControlPolicy'
import { ControlRecentRecords, ControlWaitingSection } from '@/features/account/ControlActivity'
import { useControlQuotaWarnings } from '@/features/account/useControlQuotaWarnings'
import { quotaStageName } from '@/features/account/controlWarnings'
import { ControlWarningField } from '@/features/account/ControlWarningField'
import { quotaWarningPercentError } from '@/features/account/quotaWarning'
import { Link } from '@/components/ui/nav'
import { ControlUsage, ControlUsageNotice } from '@/features/account/ControlUsage'
import { useLiveControl } from '@/stores/liveControl'
import { getAccount, getAccountControlPolicy } from '@/lib/api/accounts'
import { usePolling } from '@/lib/hooks/usePolling'
import { useDomainStore } from '@/stores/domain'
import { useToastStore } from '@/stores/ui'
import { notifyAccountSettingsSave } from '@/features/account/accountSettingsNavigation'
import type {
  AccountControlOperationMeta,
  AccountControlOperationOverride,
  AccountControlOperationPolicy,
  AccountControlOverride,
  AccountControlPolicyEditorModel,
  AccountControlRule,
  AccountControlRuleOverride,
  AccountControlScope,
  AccountControlScopeOverride,
  AccountControlTrigger,
} from '@/types/api'

type RuleKey = 'per_minute' | 'per_day' | 'min_interval_ms'
type ScopeKey = 'account' | 'symbol'

const RULES: { key: RuleKey; label: string; unit: string }[] = [
  { key: 'per_minute', label: '每分钟额度', unit: '次' },
  { key: 'per_day', label: '每日额度', unit: '次' },
  { key: 'min_interval_ms', label: '最小间隔', unit: '毫秒' },
]

/** 规则无值时开始编辑的起始草稿：取常见档位，避免从 1 起步。 */
const RULE_DRAFT_DEFAULT: Record<RuleKey, number> = {
  per_minute: 10,
  per_day: 100,
  min_interval_ms: 300,
}

/** 各规则的步进档位：按值域数量级分档（±1 对每日额度是酷刑）。 */
const RULE_STEP: Record<RuleKey, number> = {
  per_minute: 1,
  per_day: 10,
  min_interval_ms: 100,
}

/**
 * 排队优先四档：与后端 priority 实际使用的值一一对应。
 * 语义是「额度不足需要排队时谁先走」，不是连续谱。
 */
const PRIORITY_TIERS = [
  { key: 'fastest', value: 0, label: '最优先' },
  { key: 'high', value: 10, label: '高' },
  { key: 'mid', value: 20, label: '中' },
  { key: 'normal', value: 100, label: '普通' },
] as const
type PriorityTierKey = (typeof PRIORITY_TIERS)[number]['key']

/** 把任意 priority 吸附到最近档位（并列时取更优先的一档）；仅用于显示，不改写原值。 */
type PriorityTier = (typeof PRIORITY_TIERS)[number]
function priorityTierOf(priority: number): PriorityTier {
  let best: PriorityTier = PRIORITY_TIERS[0]
  for (const tier of PRIORITY_TIERS) {
    if (Math.abs(tier.value - priority) < Math.abs(best.value - priority)) best = tier
  }
  return best
}

const COMMON_KEYS = ['place_order', 'cancel_order', 'query_order']

function cloneOverride(value: AccountControlOverride | null): AccountControlOverride {
  return value
    ? structuredClone(value)
    : { operations: {}, groups: {} }
}

function ruleText(rule: AccountControlRule, key: RuleKey): string {
  if (key === 'per_minute') return `${rule.limit} 次/分钟`
  if (key === 'per_day') return `${rule.limit} 次/日`
  return `间隔 ${rule.limit} 毫秒`
}

function scopeSummary(scope: AccountControlScope | null | undefined): string {
  const limits = RULES.flatMap(({ key }) => {
    const rule = scope?.[key]
    return rule ? [ruleText(rule, key)] : []
  })
  return limits.join(' · ') || '不限额度与间隔'
}

function ruleError(key: RuleKey, rule: AccountControlRuleOverride | null | undefined): string | null {
  if (!rule || rule.unlimited) return null
  if (!Number.isInteger(rule.limit) || (rule.limit ?? -1) < 0) return '请输入不小于 0 的整数'
  if (key === 'min_interval_ms' && rule.limit === 0) return '最小间隔必须大于 0'
  return null
}

/** 「已改」行内标记：默认值提示 + 恢复。只在偏离时出现，正常态不加任何标签。 */
function ChangedMark({
  defaultText,
  onRestore,
  restoreLabel,
}: {
  defaultText: string
  onRestore: () => void
  restoreLabel: string
}) {
  return (
    <span className="flex items-baseline gap-2 text-[12px]">
      <span className="text-accent">已改</span>
      <span className="text-ink-3">默认 {defaultText}</span>
      <button
        type="button"
        className="cursor-pointer border-0 bg-transparent p-0 text-[12px] font-semibold text-accent"
        onClick={onRestore}
        aria-label={restoreLabel}
      >
        恢复
      </button>
    </span>
  )
}

/**
 * 可编辑行的公共骨架：标签是钉死的锚（不参与过渡）；值槽内查看/编辑两层
 * 常挂叠放（grid 同格），切换只做 opacity 双向交叉——无空窗、无挂载跳变。
 * 隐藏层 inert + aria-hidden，焦点与读屏不误入；行高恒定 min-h-10。
 */
const ROW_BASE = 'group -mx-2 flex min-h-10 items-center gap-x-2.5 rounded-[8px] px-2 py-1.5 transition-colors'
const VALUE_BUTTON = 'flex cursor-pointer items-center gap-x-2.5 border-0 bg-transparent p-0 text-left'
const PENCIL = 'h-3 w-3 text-ink-3 transition-colors group-hover:text-accent'
const CELL = 'col-start-1 row-start-1 flex min-w-0 items-center gap-x-2.5 transition-opacity duration-200 motion-reduce:transition-none'
const CELL_HIDDEN = 'pointer-events-none opacity-0'

/** 达到额度后的行为：两选项平铺（分段控件）。 */
const TRIGGER_CHOICES: { value: AccountControlTrigger; label: string }[] = [
  { value: 'wait', label: '排队' },
  { value: 'block', label: '阻断' },
]

function triggerText(trigger: AccountControlTrigger | undefined): string {
  return trigger === 'block' ? '超了直接阻断' : '超了排队等待'
}

function ControlRuleField({
  ruleKey,
  scopeLabel,
  preset,
  custom,
  onChange,
}: {
  scopeLabel?: string
  ruleKey: RuleKey
  preset: AccountControlRule | null | undefined
  custom: AccountControlRuleOverride | null | undefined
  onChange: (next: AccountControlRuleOverride | null) => void
}) {
  const meta = RULES.find((item) => item.key === ruleKey)!
  const active = Boolean(custom)
  const effective = resolveAccountControlRule(preset, custom)
  /** min_interval_ms 是渠道硬保护，不允许显式不限制 */
  const allowUnlimited = ruleKey !== 'min_interval_ms'
  const [editing, setEditing] = useState(false)
  const [draft, setDraft] = useState('')
  const [trigger, setTrigger] = useState<AccountControlTrigger>('wait')
  const [unlimited, setUnlimited] = useState(false)

  const inputRef = useRef<HTMLInputElement>(null)
  const editCellRef = useRef<HTMLDivElement>(null)
  const viewButtonRef = useRef<HTMLButtonElement>(null)
  const wasEditing = useRef(false)
  const exitRefocus = useRef(false)

  // 焦点随层切换：进编辑聚焦输入框（不预选数字，光标落在末尾）；「不限」模式下输入框
  // 不渲染，焦点落在编辑层容器上（保住 Esc 与失焦提交）。键盘退出（Enter/Esc）焦点还给
  // 值按钮，失焦退出（点了别处）不抢焦点。
  useEffect(() => {
    if (editing) {
      if (unlimited) editCellRef.current?.focus()
      else inputRef.current?.focus()
    } else if (wasEditing.current && exitRefocus.current) {
      viewButtonRef.current?.focus()
    }
    wasEditing.current = editing
  }, [editing, unlimited])

  const min = ruleKey === 'min_interval_ms' ? 1 : 0
  const parsed = Number(draft)
  const draftValid = draft.trim() !== '' && Number.isInteger(parsed) && parsed >= min
  const draftError = editing && !unlimited && !draftValid ? `请输入不小于 ${min} 的整数` : null
  const zeroWarning = editing && !unlimited && draftValid && ruleKey !== 'min_interval_ms' && parsed === 0

  const begin = () => {
    setUnlimited(allowUnlimited && Boolean(custom?.unlimited))
    setDraft(String(effective?.limit ?? RULE_DRAFT_DEFAULT[ruleKey]))
    setTrigger(effective?.on_trigger ?? 'wait')
    setEditing(true)
  }
  /** 提交即落覆盖：用户语义里「改没改」由恢复表达，不做等值归净。 */
  const commit = (refocus = false) => {
    if (draftError) return
    exitRefocus.current = refocus
    onChange(unlimited && allowUnlimited ? { unlimited: true } : { limit: parsed, on_trigger: trigger })
    setEditing(false)
  }
  const cancel = (refocus = false) => {
    exitRefocus.current = refocus
    setEditing(false)
  }
  /** 焦点离开编辑层：合法则提交，非法则放弃（不写脏数据）。 */
  const blurCommit = (event: ReactFocusEvent<HTMLDivElement>) => {
    if (event.currentTarget.contains(event.relatedTarget)) return
    if (draftError) cancel()
    else commit()
  }
  const valueText = effective ? `${effective.limit} ${meta.unit}` : '不限制'
  const behaviorText = effective ? `· ${triggerText(effective.on_trigger)}` : null

  return (
    <div className="border-t border-line/70 first:border-t-0">
      <div className={`${ROW_BASE} ${editing ? '' : 'hover:bg-fill'}`}>
        {!scopeLabel && <span className="w-24 flex-none text-[13px] text-ink-2">{meta.label}</span>}
        <div className="grid min-w-0 flex-1">
          {/* 查看层 */}
          <div className={`${CELL} ${editing ? CELL_HIDDEN : 'opacity-100'}`} inert={editing} aria-hidden={editing}>
            <button ref={viewButtonRef} type="button" className={VALUE_BUTTON} onClick={begin} aria-label={`调整${scopeLabel ?? ''}${meta.label}`}>
              <span className="num text-[14px] text-ink-1 transition-colors group-hover:text-accent">{valueText}</span>
              {behaviorText && <span className="text-[12px] text-ink-3">{behaviorText}</span>}
              <Pencil className={PENCIL} aria-hidden />
            </button>
            {active && (
              <ChangedMark
                defaultText={preset ? `${preset.limit} ${meta.unit}` : '不限制'}
                onRestore={() => onChange(null)}
                restoreLabel={`恢复${meta.label}默认值`}
              />
            )}
          </div>
          {/* 编辑层 */}
          <div
            ref={editCellRef}
            tabIndex={-1}
            className={`${CELL} outline-none ${editing ? 'opacity-100' : CELL_HIDDEN}`}
            inert={!editing}
            aria-hidden={!editing}
            onBlur={blurCommit}
            onKeyDown={(event) => {
              if (event.key === 'Escape') cancel(true)
            }}
          >
            {allowUnlimited && unlimited ? (
              <span className="text-[13px] text-ink-3">不限制{meta.label}</span>
            ) : (
              <>
                <StepperNumberInput
                  ref={inputRef}
                  size="sm"
                  ariaLabel={meta.label}
                  invalid={Boolean(draftError)}
                  value={draft}
                  onChange={setDraft}
                  step={RULE_STEP[ruleKey]}
                  min={min}
                  unit={meta.unit}
                  displayValue={draftValid ? parsed : undefined}
                  onEnter={() => commit(true)}
                />
                <span className="text-[13px] text-ink-3">· 超额后</span>
                <Segmented<AccountControlTrigger> size="sm" value={trigger} onChange={setTrigger} options={TRIGGER_CHOICES} />
              </>
            )}
            {/* 「不限」是极少切换的元决策：降为行尾小字切换，不占行首视觉首位。 */}
            {allowUnlimited && (
              <button
                type="button"
                className="ml-auto flex-none cursor-pointer border-0 bg-transparent p-0 text-[11px] text-ink-3 transition-colors hover:text-accent"
                onClick={() => setUnlimited((value) => !value)}
              >
                {unlimited ? '设置限额' : '改为不限'}
              </button>
            )}
          </div>
        </div>
      </div>
      {editing && (draftError || zeroWarning) && (
        <p className="mt-0.5 px-2 text-[12px] text-warn sm:ml-24 sm:px-0">
          {draftError ?? '0 次会阻断所有此类请求。'}
        </p>
      )}
    </div>
  )
}

function priorityError(priority: number | null | undefined): string | null {
  if (priority == null) return null
  return Number.isInteger(priority) ? null : '请输入整数'
}

function ControlPriorityField({
  preset,
  custom,
  onChange,
}: {
  preset: number
  custom: number | null | undefined
  onChange: (next: number | null) => void
}) {
  const active = custom != null
  const effective = custom ?? preset
  const tier = priorityTierOf(effective)
  const [editing, setEditing] = useState(false)
  const editCellRef = useRef<HTMLDivElement>(null)
  const viewButtonRef = useRef<HTMLButtonElement>(null)
  const wasEditing = useRef(false)
  const exitRefocus = useRef(false)

  useEffect(() => {
    if (editing) editCellRef.current?.focus()
    else if (wasEditing.current && exitRefocus.current) viewButtonRef.current?.focus()
    wasEditing.current = editing
  }, [editing])

  const choose = (key: PriorityTierKey) => {
    exitRefocus.current = true
    onChange(PRIORITY_TIERS.find((item) => item.key === key)!.value)
    setEditing(false)
  }
  const dismiss = (refocus = false) => {
    exitRefocus.current = refocus
    setEditing(false)
  }

  return (
    <div className={`${ROW_BASE} ${editing ? '' : 'hover:bg-fill'}`}>
      <span className="w-24 flex-none text-[13px] text-ink-2">排队优先</span>
      <div className="grid min-w-0 flex-1">
        {/* 查看层 */}
        <div className={`${CELL} ${editing ? CELL_HIDDEN : 'opacity-100'}`} inert={editing} aria-hidden={editing}>
          <button ref={viewButtonRef} type="button" className={VALUE_BUTTON} onClick={() => setEditing(true)} aria-label="调整排队优先">
            <span className="text-[14px] text-ink-1 transition-colors group-hover:text-accent">{tier.label}</span>
            <Pencil className={PENCIL} aria-hidden />
          </button>
          {active && (
            <ChangedMark
              defaultText={priorityTierOf(preset).label}
              onRestore={() => onChange(null)}
              restoreLabel="恢复排队优先默认值"
            />
          )}
        </div>
        {/* 编辑层 */}
        <div
          ref={editCellRef}
          tabIndex={-1}
          className={`${CELL} outline-none ${editing ? 'opacity-100' : CELL_HIDDEN}`}
          inert={!editing}
          aria-hidden={!editing}
          onBlur={(event) => {
            if (!event.currentTarget.contains(event.relatedTarget)) dismiss()
          }}
          onKeyDown={(event) => {
            if (event.key === 'Escape') dismiss(true)
          }}
        >
          <Segmented<PriorityTierKey>
            size="sm"
            value={tier.key}
            onChange={choose}
            options={PRIORITY_TIERS.map((item) => ({ value: item.key, label: item.label }))}
          />
          <span className="text-[12px] text-ink-3">额度不足需要排队时，谁先走</span>
        </div>
      </div>
    </div>
  )
}

function updatedScopeRule(scope: AccountControlScopeOverride | null | undefined, key: RuleKey, rule: AccountControlRuleOverride | null) {
  const next = { ...(scope ?? {}), [key]: rule }
  if (!rule) delete next[key]
  return Object.values(next).some(Boolean) ? next : null
}

function ControlScopeEditor({
  label,
  preset,
  custom,
  onChange,
}: {
  label: string
  preset: AccountControlScope | null | undefined
  custom: AccountControlScopeOverride | null | undefined
  onChange: (next: AccountControlScopeOverride | null) => void
}) {
  return (
    <div className="mt-3">
      <h3 className="text-[14px] font-semibold text-ink-1">{label}</h3>
      <div className="mt-1">
        {RULES.map(({ key }) => (
          <ControlRuleField key={key} ruleKey={key} preset={preset?.[key]} custom={custom?.[key]} onChange={rule => onChange(updatedScopeRule(custom, key, rule))} />
        ))}
      </div>
    </div>
  )
}

function ControlOperationRow({
  warning,
  meta,
  preset,
  effective,
  custom,
  open,
  onToggle,
  onChange,
  onWarningInvalidChange,
  warningEditVersion,
}: {
  warning?: string
  meta: AccountControlOperationMeta
  preset: AccountControlOperationPolicy
  effective: AccountControlOperationPolicy
  custom: AccountControlOperationOverride | undefined
  open: boolean
  onToggle: () => void
  onChange: (next: AccountControlOperationOverride | null) => void
  onWarningInvalidChange: (operation: string, invalid: boolean) => void
  warningEditVersion: number
}) {
  const customCount = countOperationOverrides(custom)
  const reportWarningInvalid = useCallback((invalid: boolean) => onWarningInvalidChange(meta.key, invalid), [meta.key, onWarningInvalidChange])
  const setScope = (key: ScopeKey, scope: AccountControlScopeOverride | null) => {
    const next = { ...(custom ?? {}), [key]: scope }
    if (!scope) delete next[key]
    onChange(normalizedOperationOverride(next))
  }
  const setPriority = (priority: number | null) => {
    const next: AccountControlOperationOverride = { ...(custom ?? {}) }
    if (priority == null) delete next.priority
    else next.priority = priority
    onChange(normalizedOperationOverride(next))
  }
  return (
    <div className="border-b border-line">
      <button type="button" className="w-full cursor-pointer rounded-md border-0 bg-transparent px-2 py-3 hover:bg-fill text-left" onClick={onToggle} aria-expanded={open}>
        <div className="flex items-center gap-3">
          <span className="min-w-0 flex-1">
            <span className="block text-[15px] font-medium text-ink-1">{meta.display_name}</span>
            <span className="mt-0.5 block text-[13px] leading-5 text-ink-3">{scopeSummary(effective.account)}
              {effective.daily_warning_percent != null && <span> · {effective.account.per_day?.limit ? `${effective.daily_warning_percent}% 预警` : '预警暂停'}</span>}
            </span>
          </span>
          <span className="text-[13px] text-ink-3">排队优先 · {priorityTierOf(effective.priority).label}</span>
          {warning && <span className="text-xs text-warn">{warning}</span>}
          {customCount > 0 && <span className="text-xs text-accent">已改 {customCount} 处</span>}
          <ChevronDown size={15} aria-hidden className={`text-ink-3 ${open ? 'rotate-180' : ''}`} />
        </div>
      </button>
      <div inert={!open} className={`grid transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${open ? 'grid-rows-[1fr]' : 'grid-rows-[0fr]'}`}>
        {/* 展开时焦点或滚动到控件不能移动裁剪层，否则控件会在点击过程中移位。 */}
        <div className="min-h-0 overflow-clip">
          <div className="border-t border-line px-4 pb-3">
            <ControlPriorityField preset={preset.priority} custom={custom?.priority} onChange={setPriority} />
            <div className="mt-3 grid grid-cols-[6rem_repeat(2,minmax(0,1fr))] items-baseline gap-x-4 text-[13px]">
              <span /><span className="font-medium">账户合计</span><span className="font-medium">每个品种</span>
              {RULES.map(({ key, label }) => <Fragment key={key}>
                <span className="text-ink-2">{label}</span>
                {(['account', 'symbol'] as const).map(scope =>
                  <ControlRuleField key={scope} scopeLabel={scope === 'account' ? '账户合计' : '每个品种'}
                    ruleKey={key} preset={preset[scope]?.[key]} custom={custom?.[scope]?.[key]}
                    onChange={rule => setScope(scope, updatedScopeRule(custom?.[scope], key, rule))} />)}
              </Fragment>)}
            </div>
            {['place_order', 'cancel_order'].includes(meta.key) && <ControlWarningField
                key={warningEditVersion}
                operationName={meta.display_name}
                limit={effective.account.per_day?.limit}
                value={effective.daily_warning_percent ?? null}
                onInvalidChange={reportWarningInvalid}
                onChange={(percent) => {
                  const next = { ...(custom ?? {}), daily_warning_percent: percent }
                  onChange(normalizedOperationOverride(next))
                }}
              />}
          </div>
        </div>
      </div>
    </div>
  )
}

export function AccountControlSettings({ accountId, onSavingChange }: {
  accountId: number
  onSavingChange?: (saving: boolean) => void
}) {
  const monitorFrame = useLiveControl((state) => state.frames[accountId])
  const warnings = useControlQuotaWarnings(monitorFrame)
  const warningLabels = Object.fromEntries(warnings.map(item => [item.operation, quotaStageName(item.stage) + (item.stale ? ' · 数据待更新' : '')]))
  const toast = useToastStore((state) => state.toast)
  const refreshAccounts = useDomainStore((state) => state.refreshAccounts)
  const account = usePolling(useCallback((signal: AbortSignal) => getAccount(accountId, signal), [accountId]), {
    queryKey: `account:${accountId}`,
    intervalMs: 0,
  })
  const [model, setModel] = useState<AccountControlPolicyEditorModel | null>(null)
  const [presetKey, setPresetKey] = useState('')
  const [override, setOverride] = useState<AccountControlOverride>({ operations: {}, groups: {} })
  const [openKey, setOpenKey] = useState<string | null>(null)
  const [tab, setTab] = useState('运行监测')
  const [scope, setScope] = useState('常用')
  const [monitorChoice, setMonitor] = useState('额度用量')
  const monitor = monitorChoice === '原生报撤监测' && !monitorFrame?.order_submissions ? '额度用量' : monitorChoice
  const [query, setQuery] = useState('')
  const [monitorQuery, setMonitorQuery] = useState('')
  const monitorSearch = monitorQuery.trim().toLowerCase()
  const panelId = `control-panel-${accountId}`
  const [previewing, setPreviewing] = useState(false)
  const [previewNote, setPreviewNote] = useState('')
  const [saving, setSaving] = useState(false)
  useLayoutEffect(() => { onSavingChange?.(saving) }, [saving, onSavingChange])
  const [invalidWarnings, setInvalidWarnings] = useState<Record<string, boolean>>({})
  const [warningEditVersion, setWarningEditVersion] = useState(0)
  const reportWarningInvalid = useCallback((operation: string, invalid: boolean) => setInvalidWarnings((previous) => previous[operation] === invalid ? previous : { ...previous, [operation]: invalid }), [])
  const [policyError, setPolicyError] = useState<Error | null>(null)
  const [previewError, setPreviewError] = useState<Error | null>(null)
  const [saveError, setSaveError] = useState<Error | null>(null)

  const policyRequest = useRef<AbortController | null>(null)
  useEffect(() => () => policyRequest.current?.abort(), [accountId])
  const loadPolicy = useCallback((preserveDraft = false) => {
    if (!account.data) return
    policyRequest.current?.abort()
    const controller = new AbortController()
    policyRequest.current = controller
    setPolicyError(null)
    getAccountControlPolicy(accountId, undefined, controller.signal)
      .then((value) => {
        if (controller.signal.aborted) return
        setModel(value)
        if (!preserveDraft) {
          setPresetKey(value.preset_key)
          setOverride(cloneOverride(value.override))
        }
      })
      .catch((error) => { if (!controller.signal.aborted) setPolicyError(error instanceof Error ? error : new Error(String(error))) })
  }, [account.data, accountId])
  useReadRecovery(() => loadPolicy(model != null))

  useEffect(() => {
    if (!model) loadPolicy()
  }, [loadPolicy, model])

  /** 取消：放弃草稿（含预设切换预览与展开态），从服务端重新加载已保存的策略。 */
  const cancelEdit = () => {
    setOpenKey(null)
    setScope('常用')
    setQuery('')
    setPreviewNote('')
    setPreviewError(null)
    setSaveError(null)
    loadPolicy()
  }

  const acc = account.data
  const normalized = normalizedAccountControlOverride(override)
  const effective = useMemo(() => model ? resolveAccountControlPolicy(model.preset_policy, override) : null, [model, override])
  const overrideCount = countAccountControlOverrides(normalized)
  const originalOverride = model?.override ?? null
  const dirtyPreset = Boolean(acc && presetKey !== acc.account_control_preset)
  const dirtyOverride = !sameAccountControlOverride(normalized, originalOverride)
  const dirty = dirtyPreset || dirtyOverride
  const errors = Object.values(override.operations ?? {}).flatMap((operation) => [
    priorityError(operation.priority),
    quotaWarningPercentError(operation.daily_warning_percent),
    ...[operation.account, operation.symbol].flatMap((scope) =>
      RULES.map(({ key }) => ruleError(key, scope?.[key])).filter(Boolean),
    ),
  ]).filter(Boolean).concat(
    Object.values(override.groups ?? {}).flatMap((scope) =>
      RULES.map(({ key }) => ruleError(key, scope?.[key])).filter(Boolean),
    ),
  )

  if (account.error && !acc) return <EditError error={account.error} onRetry={account.refresh} />
  if (policyError && !model)
    return (
      <EditError
        error={policyError}
        onRetry={loadPolicy}
      />
    )
  if (!acc || !model || !effective)
    return <EditLoading bare />

  const switchPreset = async (nextKey: string) => {
    if (nextKey === presetKey) return
    const previous = presetKey
    setPresetKey(nextKey)
    setPreviewing(true)
    setPreviewError(null)
    try {
      const preview = await getAccountControlPolicy(accountId, nextKey)
      setModel(preview)
      setPreviewNote(`已按「${preview.preset_display_name}」方案重新计算，你改过的 ${overrideCount} 处设置保持不变。`)
    } catch (error) {
      setPresetKey(previous)
      setPreviewError(error instanceof Error ? error : new Error(String(error)))
    } finally {
      setPreviewing(false)
    }
  }

  const setOperation = (key: string, next: AccountControlOperationOverride | null) => {
    setOverride((current) => {
      const operations = { ...current.operations }
      if (next) operations[key] = next
      else delete operations[key]
      return { ...current, operations }
    })
  }

  const operationNames = Object.fromEntries(model.operations.map((operation) => [operation.key, operation.display_name]))
  const operationRows = model.operations.filter((meta) => effective.operations[meta.key])
  const common = operationRows.filter((meta) => COMMON_KEYS.includes(meta.key) || Boolean(override.operations[meta.key]))
  const search = query.trim().toLowerCase()
  const placeholder = tab === '规则' ? '搜索操作' : ({
    额度用量: '搜索操作或共享限制', 等待请求: '搜索操作或合约', 原生报撤监测: '搜索监测指标', 账户摘要显示: '搜索已选指标',
  }[monitor] ?? '搜索监测')
  const listed = search
    ? operationRows.filter(meta => (meta.display_name + ' ' + meta.key).toLowerCase().includes(search))
    : scope === '常用' ? common : operationRows
  const renderOperation = (meta: AccountControlOperationMeta) => (
    <ControlOperationRow
      key={meta.key}
      warning={warningLabels[meta.key]}
      meta={meta}
      preset={model.preset_policy.operations[meta.key] ?? { priority: 100, account: {} }}
      effective={effective.operations[meta.key]}
      custom={override.operations[meta.key]}
      open={openKey === meta.key}
      onToggle={() => setOpenKey((value) => value === meta.key ? null : meta.key)}
      onChange={(next) => setOperation(meta.key, next)}
      onWarningInvalidChange={reportWarningInvalid}
      warningEditVersion={warningEditVersion}
    />
  )

  const changes = dirty ? [
    ...(dirtyPreset ? [`方案改为「${model.preset_display_name}」`] : []),
    ...(dirtyOverride ? [`流控已改 ${overrideCount} 处`] : []),
  ] : []

  const save = async () => {
    if (errors.length) return toast(`流控设置有误：${errors[0]}`)
    if (Object.values(invalidWarnings).some(Boolean)) return toast('请先修正额度预警比例')
    setSaving(true)
    setSaveError(null)
    try {
      const updated = await updateAccount(accountId, {
        account_control_preset: presetKey,
        account_control_override: normalized,
      })
      if (!updated) return
      notifyAccountSettingsSave(accountId, updated)
      toast('已保存，下次执行生效')
      void refreshAccounts()
      // 保存后留在本页：刷新 dirty 基线（acc 的 preset 与 model.override），
      // 否则底栏不会收敛（此前靠跳页卸载掩盖）。
      account.refresh()
      loadPolicy()
    } catch (error) {
      setSaveError(error instanceof Error ? error : new Error(String(error)))
    } finally {
      setSaving(false)
    }
  }

  return (
    <section className="account-control-settings mx-auto w-full max-w-[1024px]">
      <div className="sticky -top-5 z-10 -mt-1 mb-5 flex flex-wrap items-center gap-3 border-b border-line bg-dialog py-3" data-setting="常用操作"
        onFocus={event => {
          if (event.target === event.currentTarget) { setTab('规则'); setScope('常用'); setQuery('') }
        }}>
        <div data-setting={tab === '规则' ? undefined : '预设方案'} onFocus={event => {
          if (event.target === event.currentTarget) setTab('规则')
        }}>
          <Segmented ariaLabel="流控栏目" panelId={panelId} value={tab} onChange={setTab}
            options={['运行监测', '规则', '最近记录'].map(value => ({ value, label: value }))} />
        </div>
        {tab !== '最近记录' && <div className="border-l border-line pl-3">
          {tab === '规则'
            ? <Segmented radio ariaLabel="操作范围" value={search ? '全部' : scope} onChange={value => { setScope(value); setQuery('') }}
                options={['常用', '全部'].map(value => ({ value, label: value }))} />
            : <Segmented radio ariaLabel="监测视图" value={monitor} onChange={value => { setMonitor(value); setMonitorQuery('') }}
                options={['额度用量', '等待请求', ...(monitorFrame?.order_submissions ? ['原生报撤监测'] : []), '账户摘要显示'].map(value => ({ value, label: value }))} />}
        </div>}
        {tab !== '最近记录' && <label className="ml-auto flex items-center gap-2 rounded-lg bg-field px-3 text-ink-3 focus-within:outline-2 focus-within:outline-accent">
          <Search size={15} aria-hidden />
          <input type="search" aria-label={tab === '规则' ? '搜索流控操作' : placeholder} placeholder={placeholder + '…'} value={tab === '规则' ? query : monitorQuery}
            onChange={event => (tab === '规则' ? setQuery : setMonitorQuery)(event.target.value)} className="h-8 w-40 bg-transparent text-sm text-ink-1 outline-none" />
        </label>}
      </div>
      <div role="tabpanel" id={panelId} aria-labelledby={`${panelId}-${tab}`}>
        <fieldset disabled={saving} hidden={tab !== '规则'} className="min-w-0">
          <div data-setting="预设方案" className="rounded-[12px] bg-card px-4 py-3 md:col-span-2">
            <div className="flex flex-wrap items-center justify-between gap-3">
              <div>
                <h3 className="text-sm font-semibold">流控预设</h3>
                <p className="mt-1 text-sm text-ink-2">{model.compatible_presets.find(item => item.key === presetKey)?.description}</p>
              </div>
              <Select<string>
                ariaLabel="流控预设方案"
                disabled={previewing || saving}
                value={presetKey}
                onChange={(value) => void switchPreset(value)}
                className="w-40 justify-between px-3 py-2 text-[15px]"
                options={model.compatible_presets.map((item) => ({ value: item.key, label: item.display_name, hint: item.description }))}
              />
            </div>
            <p className="mt-3 border-t border-line pt-2 text-xs text-ink-3">统计时区 · {model.timezone_display_name}　保存后从下一次执行开始生效。</p>
            {previewNote && <p className="mt-2 text-[13px] text-ink-2">{previewNote}</p>}
          </div>
        <ErrorNotice intent="mutation" title="预设方案预览失败" error={previewError} variant="mutation" />

        {model.groups.length > 0 && (
          <Section label="共享限制">
            <div className="flex flex-col gap-2 md:col-span-2">
              {model.groups.map((group) => {
                const key = `group:${group.key}`
                const open = openKey === key
                const custom = override.groups[group.key]
                const preset = model.preset_policy.groups[group.key]
                const current = resolveAccountControlScope(preset, custom)
                return (
                  <div key={group.key} className="border-b border-line">
                    <button type="button" className="w-full cursor-pointer rounded-md border-0 bg-transparent px-2 py-3 hover:bg-fill text-left" onClick={() => setOpenKey(open ? null : key)} aria-expanded={open}>
                      <div className="flex items-center gap-3">
                        <span className="min-w-0 flex-1">
                          <span className="block text-[15px] font-medium text-ink-1">{group.display_name}</span>
                          <span className="mt-0.5 block text-[13px] leading-5 text-ink-3">{scopeSummary(current)}</span>
                        </span>
                        <span className="flex flex-none items-baseline gap-2">
                          {custom && <span className="text-[12px] text-accent">已改</span>}
                          <ChevronDown size={15} aria-hidden className={`text-ink-3 ${open ? 'rotate-180' : ''}`} />
                        </span>
                      </div>
                    </button>
                    <div inert={!open} className={`grid transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${open ? 'grid-rows-[1fr]' : 'grid-rows-[0fr]'}`}><div className="min-h-0 overflow-hidden"><div className="border-t border-line px-4 pb-3"><p className="pt-3 text-[13px] text-ink-3">{group.description}</p><ControlScopeEditor label="共同限制" preset={preset} custom={custom} onChange={(next) => setOverride((currentOverride) => { const groups = { ...currentOverride.groups }; if (next) groups[group.key] = next; else delete groups[group.key]; return { ...currentOverride, groups } })} /></div></div></div>
                  </div>
                )
              })}
            </div>
          </Section>
        )}

        <Section label={search ? '搜索结果' : scope + '操作'}>
          <div className="min-w-0 md:col-span-2">
            {operationRows.map(meta => <div key={meta.key} hidden={!listed.includes(meta)}>{renderOperation(meta)}</div>)}
            {!listed.length && <p className="py-4 text-sm text-ink-3">没有匹配的操作</p>}
          </div>
        </Section>
        <p className="mt-3 text-xs leading-5 text-ink-3">达到预警线和额度用尽时，页面分别自动提醒一次，关闭后仍保留额度状态。系统通知沿用系统告警的发送方式，同一账户、操作和统计日的额度预警只发送一次。<Link to="/settings/notification" className="ml-1 text-accent">查看系统告警配置 →</Link></p>
        </fieldset>
        <div hidden={tab !== '运行监测'}>
          <ControlUsageNotice frame={monitorFrame} editing={dirty} />
          <div hidden={monitor !== '额度用量'}>
            {tab === '运行监测' && monitor === '额度用量' &&
              <ControlUsage search={monitorSearch} frame={monitorFrame} groups={model.groups} operations={operationRows} commonKeys={COMMON_KEYS} />}
          </div>
          <div hidden={monitor !== '原生报撤监测'}>
            {monitorFrame?.order_submissions && <SubmissionMonitor search={monitorSearch} accountId={accountId} frame={monitorFrame} />}
          </div>
          <div hidden={monitor !== '账户摘要显示'}>
            <ControlSummarySettings search={monitorSearch} key={accountId} accountId={accountId} frame={monitorFrame} model={model} names={operationNames} />
          </div>
          {monitor === '等待请求' && <ControlWaitingSection search={monitorSearch} frame={monitorFrame} operationNames={operationNames} />}
        </div>
        {tab === '最近记录' && <ControlRecentRecords frame={monitorFrame} operationNames={operationNames} />}
      </div>
      {(dirty || saving || saveError || Object.values(invalidWarnings).some(Boolean)) && <div className="sticky bottom-0 bg-dialog">
        <EditSaveBar layout="inline" changes={changes} blocked={Boolean(errors.length || previewing || Object.values(invalidWarnings).some(Boolean))} onCancel={() => { cancelEdit(); setWarningEditVersion((version) => version + 1) }} onSave={() => void save()} saving={saving} error={saveError} />
      </div>}
    </section>
  )
}
