import { updateAccount } from '@/features/account/updateAccount'
import { useState, type ReactNode } from 'react'

import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { type AccountUpdatePayload } from '@/lib/api/accounts'
import type { Account } from '@/types/api'

export function AccountConfigDialog({ accountId, title, compact = false, patch, dirty, hideActionsWhenClean = false, preparePatch, onReset, onSaved, onSavingChange, children }: {
  accountId: number
  title: string
  compact?: boolean
  patch: AccountUpdatePayload | null
  hideActionsWhenClean?: boolean
  dirty?: boolean
  preparePatch?: (patch: AccountUpdatePayload) => Promise<AccountUpdatePayload>
  onReset: () => void
  onSavingChange?: (saving: boolean) => void
  onSaved: (updated: Account) => void
  children: ReactNode
}) {
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState<unknown>(null)
  const hasChanges = patch !== null && Object.keys(patch).length > 0
  const canSave = !saving && hasChanges
  const canReset = !saving && (dirty ?? (patch === null || hasChanges))

  const save = async () => {
    if (!canSave) return
    setError(null)
    setSaving(true)
    onSavingChange?.(true)
    try {
      const updated = await updateAccount(accountId, preparePatch ? await preparePatch(patch) : patch)
      if (!updated) return
      onSaved(updated)
    } catch (cause) {
      setError(cause)
    } finally {
      setSaving(false)
      onSavingChange?.(false)
    }
  }

  return (
    <section className="@container w-full min-w-0">
      {!compact && <h3 className="mb-5 text-base font-semibold leading-6 text-ink-1">{title}</h3>}
      <fieldset disabled={saving} className="min-w-0 space-y-5">{children}</fieldset>
      <ErrorNotice title={`保存${title}失败`} intent="mutation" error={error} />
      {(!hideActionsWhenClean || canReset || saving) && <div className={compact ? 'mt-4 grid grid-cols-2 gap-2 [&_button:first-child]:bg-fill' : 'mt-6 flex justify-end gap-2 border-t border-line pt-4'}>
        <button type="button" onClick={() => { setError(null); onReset() }} disabled={!canReset}
          className="h-9 cursor-pointer rounded-lg px-3 text-sm text-ink-2 enabled:hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent disabled:cursor-default disabled:opacity-45">
          取消
        </button>
        <button type="button" onClick={() => void save()} disabled={!canSave}
          className="h-9 cursor-pointer rounded-lg bg-accent-solid px-4 text-sm font-semibold text-on-accent focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent disabled:cursor-default disabled:opacity-45">
          {saving ? '保存中…' : '保存'}
        </button>
      </div>}
    </section>
  )
}
