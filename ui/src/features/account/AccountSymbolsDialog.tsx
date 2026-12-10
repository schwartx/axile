import { useEffect, useState } from 'react'

import { SymbolTagInput } from '@/components/ui/SymbolTagInput'
import { getProducts, type Product } from '@/features/instrumentCatalog/catalogApi'
import { shortErrorReason } from '@/lib/errorInfo'
import { AccountConfigDialog } from '@/features/account/AccountConfigDialog'
import type { AccountUpdatePayload } from '@/lib/api/accounts'
import type { Account } from '@/types/api'

function sameList(a: string[], b: string[]): boolean {
  return a.length === b.length && a.every((symbol, index) => symbol === b[index])
}

export function AccountSymbolsDialog({ accountId, account, onClose, onSaved }: {
  accountId: number
  account: Account
  onClose: () => void
  onSaved: (updated: Account) => void
}) {
  const [baseline] = useState(() => ({
    forbidden: account.forbidden_symbols ?? [],
    risk: account.risk_symbols ?? [],
  }))
  const [forbidden, setForbidden] = useState(baseline.forbidden)
  const [risk, setRisk] = useState(baseline.risk)
  const futures = account.trade_channel === 'ctp' || account.trade_channel === 'tq'
  const [products, setProducts] = useState<Product[]>([])
  const [catalogError, setCatalogError] = useState('')
  const [editingForbidden, setEditingForbidden] = useState(false)
  const [editingRisk, setEditingRisk] = useState(false)
  useEffect(() => {
    if (!futures) return
    const controller = new AbortController()
    void getProducts(controller.signal).then(setProducts, cause => {
      if (!controller.signal.aborted) setCatalogError(shortErrorReason(cause))
    })
    return () => controller.abort()
  }, [futures])
  const control = (onEditing: (editing: boolean) => void) => futures ? { channel: account.trade_channel, products, onEditing } : undefined
  const patch: AccountUpdatePayload = {}
  if (!sameList(forbidden, baseline.forbidden)) patch.forbidden_symbols = forbidden.length ? forbidden : null
  if (!sameList(risk, baseline.risk)) patch.risk_symbols = risk.length ? risk : null

  return (
    <AccountConfigDialog
      accountId={accountId}
      accountName={account.name}
      title="品种控制"
      patch={editingForbidden || editingRisk ? null : patch}
      onClose={onClose}
      onSaved={onSaved}
    >
      {catalogError && <p role="alert" className="text-xs text-warn">{catalogError}</p>}
      <div className="space-y-1.5">
        <div className="flex items-baseline gap-2">
          <label htmlFor="account-forbidden-symbols" className="text-sm font-medium text-ink-1">禁投品种</label>
          <span id="account-forbidden-symbols-description" className="text-xs text-ink-3">永不建仓</span>
        </div>
        <SymbolTagInput
          id="account-forbidden-symbols"
          value={forbidden}
          warn
          placeholder={futures ? '搜索品种名称或代码' : '输入品种代码'}
          productControl={control(setEditingForbidden)}
          describedBy="account-forbidden-symbols-description account-symbol-entry-hint"
          onChange={setForbidden}
          otherGroup={{
            label: '风险品种',
            value: risk,
            onMove: (symbols) => {
              setForbidden([...forbidden, ...symbols.filter((symbol) => !forbidden.includes(symbol))])
              setRisk(risk.filter((symbol) => !symbols.includes(symbol)))
            },
          }}
        />
      </div>
      <div className="space-y-1.5">
        <div className="flex items-baseline gap-2">
          <label htmlFor="account-risk-symbols" className="text-sm font-medium text-ink-1">风险品种</label>
          <span id="account-risk-symbols-description" className="text-xs text-ink-3">调仓目标为 0</span>
        </div>
        <SymbolTagInput
          id="account-risk-symbols"
          value={risk}
          placeholder={futures ? '搜索品种名称或代码' : '输入品种代码'}
          productControl={control(setEditingRisk)}
          describedBy="account-risk-symbols-description account-symbol-entry-hint"
          onChange={setRisk}
          otherGroup={{
            label: '禁投',
            value: forbidden,
            onMove: (symbols) => {
              setForbidden(forbidden.filter((symbol) => !symbols.includes(symbol)))
              setRisk([...risk, ...symbols.filter((symbol) => !risk.includes(symbol))])
            },
          }}
        />
      </div>
      <p id="account-symbol-entry-hint" className="text-xs text-ink-3">按 Enter、Tab、逗号或空格确认，支持批量粘贴</p>
    </AccountConfigDialog>
  )
}
