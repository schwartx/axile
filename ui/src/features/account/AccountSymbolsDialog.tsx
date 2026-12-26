import { useEffect, useId, useMemo, useRef, useState } from 'react'

import { AccountOverviewConfigButton, SymbolControlValue } from '@/features/account/AccountOverviewHero'
import { notifyAccountSettingsSave } from '@/features/account/accountSettingsNavigation'
import { useOpenAccountSettings } from '@/features/account/useAccountSettingsLink'
import { useToastStore } from '@/stores/ui'
import { useSuggestionPosition } from '@/components/ui/useSuggestionPosition'
import { appendUniqueSymbols } from '@/components/ui/symbolTags'
import { algorithmScopeLabel } from '@/features/account/productAlgorithms'
import { SymbolTagInput } from '@/components/ui/SymbolTagInput'
import { getProducts, type Product } from '@/features/instrumentCatalog/catalogApi'
import { shortErrorReason } from '@/lib/errorInfo'
import { AccountConfigDialog } from '@/features/account/AccountConfigDialog'
import type { AccountUpdatePayload } from '@/lib/api/accounts'
import type { Account } from '@/types/api'

function sameList(a: string[], b: string[]): boolean {
  return a.length === b.length && a.every((symbol, index) => symbol === b[index])
}

type Group = 'forbidden' | 'risk'
const noConflicts: Record<Group, string[]> = { forbidden: [], risk: [] }

export type SymbolDraft = { patch: Pick<AccountUpdatePayload, 'forbidden_symbols' | 'risk_symbols'>; editing: boolean }
type SymbolChange = (draft: SymbolDraft | null) => void

export function AccountSymbolsPopover({ accountId, account, loading, text, onTrialChange, retainDraft }: {
  onTrialChange?: SymbolChange
  retainDraft?: boolean
  accountId: number
  account: Account | null | undefined
  loading: boolean
  text: string | null
}) {
  const id = useId()
  const trigger = useRef<HTMLDivElement>(null)
  const panel = useRef<HTMLDivElement>(null)
  const openSettings = useOpenAccountSettings(accountId)
  const [open, setOpen] = useState(false)
  const [saving, setSaving] = useState(false)
  useSuggestionPosition(trigger, panel, 384, 480)
  const close = () => panel.current?.hidePopover()
  const saved = (updated: Account) => {
    notifyAccountSettingsSave(accountId, updated)
    close()
    useToastStore.getState().toast('品种控制已保存')
  }
  return <>
    <div ref={open ? trigger : null} className="w-fit flex-none">
      <AccountOverviewConfigButton label="品种" title="品种控制" value={loading ? null : <SymbolControlValue text={text} />}
        disabled={!account || saving} popoverTarget={id} />
    </div>
    <div ref={panel} id={id} popover="auto" role="dialog" aria-label="品种控制"
      onBeforeToggle={event => setOpen(event.newState === 'open')}
      className="select-pop-in fixed inset-auto m-0 overflow-y-auto overscroll-contain rounded-xl border border-line bg-popover p-4 text-sm text-ink-1 shadow-popover">
      {(open || retainDraft) && account && <>
        {!onTrialChange && <div className="mb-3 flex items-center justify-between">
          <h3 className="font-semibold">品种控制</h3>
          <button type="button" className="cursor-pointer text-[13.5px] font-semibold text-accent hover:underline"
            disabled={saving} onClick={() => { close(); openSettings('symbols') }}>完整设置 →</button>
        </div>}
        <AccountSymbolsDialog onTrialChange={onTrialChange} accountId={accountId} account={account} onDismiss={close} onSaved={saved} onSavingChange={setSaving} />
      </>}
    </div>
  </>
}

export function AccountSymbolsDialog({ accountId, account, onDismiss, onSavingChange, onSaved, onTrialChange }: {
  onTrialChange?: SymbolChange
  accountId: number
  account: Account
  onDismiss?: () => void
  onSavingChange?: (saving: boolean) => void
  onSaved: (updated: Account) => void
}) {
  const compact = !!onDismiss
  const [baseline, setBaseline] = useState(() => ({
    forbidden: account.forbidden_symbols ?? [],
    risk: account.risk_symbols ?? [],
  }))
  const [{ forbidden, risk, conflicts }, setGroups] = useState({ ...baseline, conflicts: noConflicts })
  const futures = account.broker_type === 'ctp' || account.broker_type === 'tq'
  const [products, setProducts] = useState<Product[]>([])
  const [catalogError, setCatalogError] = useState('')
  const [editingForbidden, setEditingForbidden] = useState(false)
  const [editingRisk, setEditingRisk] = useState(false)
  const [inputRevision, setInputRevision] = useState(0)
  const reset = (value: typeof baseline) => {
    setGroups({ ...value, conflicts: noConflicts })
    setEditingForbidden(false)
    setEditingRisk(false)
    setInputRevision(revision => revision + 1)
  }
  const saved = (updated: Account) => {
    const value = { forbidden: updated.forbidden_symbols ?? [], risk: updated.risk_symbols ?? [] }
    setBaseline(value)
    reset(value)
    onSaved(updated)
  }
  useEffect(() => {
    if (!futures) return
    const controller = new AbortController()
    void getProducts(controller.signal).then(setProducts, cause => {
      if (!controller.signal.aborted) setCatalogError(shortErrorReason(cause))
    })
    return () => controller.abort()
  }, [futures])
  const control = futures ? { broker_type: account.broker_type, products } : undefined
  const patch = useMemo(() => {
    const changes: SymbolDraft['patch'] = {}
    if (!sameList(forbidden, baseline.forbidden)) changes.forbidden_symbols = forbidden.length ? forbidden : null
    if (!sameList(risk, baseline.risk)) changes.risk_symbols = risk.length ? risk : null
    return changes
  }, [baseline, forbidden, risk])
  const editing = editingForbidden || editingRisk
  const dirty = editing || Object.keys(patch).length > 0
  useEffect(() => {
    onTrialChange?.(dirty ? { patch, editing } : null)
  }, [onTrialChange, dirty, patch, editing])

  // 两栏可能同时校验，按回复到达时的最新分组去重，不能用发请求时的旧列表。
  const groupProps = (group: Group) => {
    const other = group === 'forbidden' ? 'risk' : 'forbidden'
    return {
      onChange: (symbols: string[]) => setGroups(current => ({
        ...current, [group]: symbols,
        conflicts: { ...current.conflicts, [other]: current.conflicts[other].filter(code => symbols.includes(code)) },
      })),
      otherGroup: {
        label: other === 'risk' ? '风险品种' : '禁投',
        conflicts: conflicts[group],
        onAdd: (symbols: string[]) => setGroups(current => {
          const existing = new Set(current[other])
          const incoming = [...new Set(symbols)]
          const additions = incoming.filter(code => !existing.has(code))
          // 旧版允许裸代码。重新选中该品种时才以规范键替换旧标签。
          const confirmed = new Set(additions.map(code => algorithmScopeLabel(account.broker_type, code).toLowerCase()))
          const retained = futures ? current[group].filter(code => !confirmed.has(code.toLowerCase())) : current[group]
          return {
            ...current, [group]: appendUniqueSymbols(retained, additions),
            conflicts: { ...current.conflicts, [group]: incoming.filter(code => existing.has(code)) },
          }
        }),
        onMove: () => setGroups(current => {
          const moved = current.conflicts[group]
          return {
            ...current, [group]: appendUniqueSymbols(current[group], moved),
            [other]: current[other].filter(code => !moved.includes(code)),
            conflicts: { ...current.conflicts, [group]: [] },
          }
        }),
      },
    }
  }

  const fields = <>
      {catalogError && <p role="alert" className="text-xs text-warn">{catalogError}</p>}
      <div className={compact ? 'grid gap-3' : 'grid gap-6'}>
        <div data-setting="禁投品种" className="grid min-w-0 gap-2">
          <div className={compact ? 'flex flex-wrap items-baseline gap-x-2' : 'space-y-1'}>
            <label htmlFor="account-forbidden-symbols" className="block text-[15px] font-medium leading-6 text-ink-1">禁投品种</label>
            <span id="account-forbidden-symbols-description" className="block text-[13px] leading-5 text-ink-3">常规调仓不交易，已有持仓保持不变。</span>
          </div>
          <SymbolTagInput compact={compact} fieldBackground={compact} key={inputRevision}
            id="account-forbidden-symbols"
            value={forbidden}
            warn
            placeholder={futures ? '搜索品种名称或代码' : '输入品种代码'}
            productControl={control} onEditing={setEditingForbidden}
            describedBy="account-forbidden-symbols-description account-symbol-entry-hint"
            {...groupProps('forbidden')}
          />
        </div>
        <div data-setting="风险品种" className="grid min-w-0 gap-2">
          <div className={compact ? 'flex flex-wrap items-baseline gap-x-2' : 'space-y-1'}>
            <label htmlFor="account-risk-symbols" className="block text-[15px] font-medium leading-6 text-ink-1">风险品种</label>
            <span id="account-risk-symbols-description" className="block text-[13px] leading-5 text-ink-3">调仓时目标持仓设为 0。</span>
          </div>
          <SymbolTagInput compact={compact} fieldBackground={compact} key={inputRevision}
            id="account-risk-symbols"
            value={risk}
            placeholder={futures ? '搜索品种名称或代码' : '输入品种代码'}
            productControl={control} onEditing={setEditingRisk}
            describedBy="account-risk-symbols-description account-symbol-entry-hint"
            {...groupProps('risk')}
          />
          <p id="account-symbol-entry-hint" className="text-xs leading-5 text-ink-3">按 Enter、Tab、逗号或空格确认，支持批量粘贴。</p>
        </div>
      </div>
  </>
  if (onTrialChange) return fields
  return (
    <AccountConfigDialog
      accountId={accountId}
      title="品种控制" compact={compact} hideActionsWhenClean={compact}
      dirty={dirty}
      patch={editing ? null : patch}
      onSavingChange={onSavingChange} onReset={onDismiss ?? (() => reset(baseline))}
      onSaved={saved}
    >
      {fields}
    </AccountConfigDialog>
  )
}
