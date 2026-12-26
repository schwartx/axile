import { useEffect, useId, useRef, useState, type ReactNode } from 'react'

import { InputHint } from '@/components/ui/InputHint'
import { useContractSuggestions } from '@/features/instrumentCatalog/useContractSuggestions'
import type { AccountToolProps } from '@/features/tools/ToolsButton'

const validPrefix = /^[A-Za-z][A-Za-z0-9]*$/
const contract = /^[A-Za-z]+\d{3,4}$/
const buttonStyle = 'shrink-0 cursor-pointer rounded-lg border border-line px-2.5 py-1.5 text-ink-1 hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent disabled:cursor-not-allowed disabled:opacity-45'

export function ContractRateQuery<T extends { instrumentId: string }>({
  accountId, open, label, columns, query, renderRows,
}: AccountToolProps & {
  label: string
  columns: readonly string[]
  query: (accountId: number, code: string, signal: AbortSignal) => Promise<T>
  renderRows: (rates: T) => ReactNode
}) {
  const id = useId()
  const [symbol, setSymbol] = useState('')
  const [pendingCode, setPendingCode] = useState('')
  const [error, setError] = useState('')
  const [results, setResults] = useState(() => new Map<string, T>())
  const input = useRef<HTMLInputElement>(null)
  const request = useRef<AbortController | null>(null)
  const suggestions = useContractSuggestions(accountId, open, id, input, submit)
  const busy = suggestions.downloading || !!pendingCode

  useEffect(() => () => request.current?.abort(), [])
  function changeSymbol(value: string) {
    setSymbol(value)
    suggestions.search(value)
    setError('')
  }

  async function submit(code: string) {
    if (busy || request.current) return
    setError('')
    if (!contract.test(code)) {
      if (validPrefix.test(code)) {
        suggestions.highlightFirst(code)
      } else {
        setError('期货合约代码应为字母加月份，例如 rb2705')
      }
      return
    }
    // 查询期间按钮禁用，焦点留在只读输入框内，Esc 仍能退出工具箱。
    input.current?.focus()
    suggestions.dismissCandidates()
    setSymbol(code)
    const controller = new AbortController()
    request.current = controller
    setPendingCode(code)
    try {
      const rates = await query(accountId, code, controller.signal)
      if (!controller.signal.aborted) {
        setResults(previous => new Map(previous).set(rates.instrumentId.toLowerCase(), rates))
      }
    } catch (cause) {
      if (!controller.signal.aborted) setError(cause instanceof Error ? cause.message : `${label}查询失败`)
    } finally {
      request.current = null
      if (!controller.signal.aborted) setPendingCode('')
    }
  }

  const pendingNew = pendingCode && !results.has(pendingCode.toLowerCase())
  return <>
    <form onKeyDown={suggestions.onFormKey} onSubmit={event => { event.preventDefault(); void submit(symbol.trim()) }} className="space-y-2"
      onBlur={event => {
        if (!event.currentTarget.contains(event.relatedTarget)) suggestions.dismissCandidates()
      }}>
      <div className="flex items-center gap-2 text-sm">
        <label htmlFor={id} className="shrink-0 text-ink-2">合约</label>
        <div className="relative min-w-0 flex-1">
          <input id={id} ref={input} data-tool-autofocus {...suggestions.inputProps}
            value={symbol} maxLength={32} readOnly={busy} autoComplete="off" spellCheck={false}
            onKeyDown={suggestions.onSearchKey}
            onChange={event => changeSymbol(event.target.value)}
            className="w-full min-w-0 rounded-lg border border-ink-3/30 contrast:border-border-strong bg-surface px-2.5 py-1.5 outline-none focus:border-accent" />
          <InputHint inputId={id} value={symbol} suggestion="rb2705" onFill={changeSymbol} disabled={busy} className="left-[11px]" />
        </div>
        <button type="submit" disabled={busy || !symbol.trim()} className={buttonStyle}>
          {pendingCode ? '查询中…' : '查询'}
        </button>
      </div>
      {suggestions.panel}
      {error && <p role="alert" className="break-words text-xs text-warn">{error}</p>}
    </form>
    {(results.size > 0 || pendingNew) && <div className="tool-enter mt-3 border-t border-line pt-2 text-sm" aria-live="polite">
      <table aria-label={`${label}对照`} className="w-full tabular-nums">
        <thead className="text-xs text-ink-2"><tr>
          <th scope="col" className="py-1 text-left font-normal">合约</th>
          {columns.map(column => <th key={column} scope="col" className="py-1 pl-2 text-right font-normal">{column}</th>)}
        </tr></thead>
        <tbody className="divide-y divide-line">
          {Array.from(results.values(), renderRows)}
          {pendingNew && <tr>
            <th scope="row" className="break-all py-1.5 text-left font-medium">{pendingCode}</th>
            <td colSpan={columns.length} className="py-1.5 pl-2 text-right text-xs text-ink-2">查询中…</td>
          </tr>}
        </tbody>
      </table>
    </div>}
  </>
}
