import { useEffect, useRef, useState, type KeyboardEvent, type RefObject } from 'react'
import { isCompositionKey } from '@/lib/keyboard'
import { createPortal } from 'react-dom'

import { useSuggestionPosition } from '@/components/ui/useSuggestionPosition'
import { downloadSpecs, searchSavedFutures, type CatalogSearch } from '@/features/instrumentCatalog/catalogApi'

const exchanges: Record<string, string> = { SHFE: '上期所', DCE: '大商所', CZCE: '郑商所', CFFEX: '中金所', INE: '上期能源', GFEX: '广期所' }
const validPrefix = /^[A-Za-z][A-Za-z0-9]*$/

export function useContractSuggestions(
  accountId: number | undefined, open: boolean, id: string, input: RefObject<HTMLInputElement | null>,
  onSelect: (symbol: string) => void,
) {
  const listId = `${id}-suggestions`
  const [prefix, setPrefix] = useState('')
  const [suggestions, setSuggestions] = useState<(CatalogSearch & { prefix: string; message?: string }) | null>(null)
  const [searchRevision, setSearchRevision] = useState(0)
  const [downloading, setDownloading] = useState(false)
  const [cursor, setHighlight] = useState<number | 'last'>(-1)
  const [error, setError] = useState('')
  const downloadButton = useRef<HTMLButtonElement>(null)
  const list = useRef<HTMLUListElement>(null)
  const currentSuggestions = suggestions?.prefix === prefix ? suggestions : null
  const candidates = currentSuggestions?.data ?? []
  const highlight = cursor === 'last' ? candidates.length - 1 : cursor
  const downloadProduct = currentSuggestions?.download_product
  const expanded = open && candidates.length > 0

  useSuggestionPosition(input, list)

  useEffect(() => {
    if (accountId === undefined || !open || !validPrefix.test(prefix)) return
    const controller = new AbortController()
    const timer = window.setTimeout(async () => {
      try {
        const reply = await searchSavedFutures(prefix, controller.signal)
        if (controller.signal.aborted) return
        setSuggestions({ ...reply, prefix, message: reply.data.length ? undefined : '合约资料里没有匹配项，可手动输入合约代码。' })
      } catch {
        if (!controller.signal.aborted) setSuggestions({ prefix, data: [], download_product: null, message: '合约联想暂不可用，可手动输入合约代码。' })
      }
    }, 150)
    return () => {
      window.clearTimeout(timer)
      controller.abort()
    }
  }, [accountId, open, prefix, searchRevision])

  function dismissCandidates() {
    setError('')
    setPrefix('')
    setSuggestions(null)
    setHighlight(-1)
  }

  function search(value: string) {
    dismissCandidates()
    setPrefix(value.trim())
  }

  async function download() {
    if (accountId === undefined || !downloadProduct || downloading) return
    input.current?.focus()
    setDownloading(true)
    setError('')
    try {
      await downloadSpecs({ source: 'ctp', account_id: accountId, products: [downloadProduct.code] })
      setSuggestions(null)
      setSearchRevision(previous => previous + 1)
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '合约资料下载失败')
    } finally {
      setDownloading(false)
    }
  }

  function onFormKey(event: KeyboardEvent<HTMLFormElement>) {
    if (event.key !== 'Escape' || !validPrefix.test(prefix) || input.current?.readOnly
        || isCompositionKey(event.nativeEvent)) return
    event.preventDefault()
    event.stopPropagation()
    dismissCandidates()
    input.current?.focus()
  }

  function onSearchKey(event: KeyboardEvent<HTMLInputElement>) {
    if (isCompositionKey(event.nativeEvent) || event.currentTarget.readOnly) return
    if (!expanded && event.key === 'ArrowDown' && downloadButton.current) {
      event.preventDefault()
      downloadButton.current.focus()
      return
    }
    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      if (!expanded) {
        const value = event.currentTarget.value.trim()
        if (currentSuggestions || !validPrefix.test(value)) return
        event.preventDefault()
        setPrefix(value)
        setHighlight(event.key === 'ArrowUp' ? 'last' : 0)
        return
      }
      event.preventDefault()
      const step = event.key === 'ArrowDown' ? 1 : -1
      const index = highlight < 0 && step < 0 ? candidates.length - 1 : (highlight + step + candidates.length) % candidates.length
      setHighlight(index)
    } else if (event.key === 'Enter' && expanded && highlight >= 0) {
      event.preventDefault()
      onSelect(candidates[highlight].symbol)
    }
  }

  const panel = <>
    {expanded && createPortal(<ul ref={list} id={listId} aria-label="合约候选" role="listbox" tabIndex={-1}
      className="select-pop-in fixed z-50 overflow-y-auto overscroll-contain rounded-lg border border-line contrast:border-border-strong bg-popover p-1 text-sm text-ink-1 shadow-card">
      {candidates.map(({ symbol, exchange }, index) => <li key={`${exchange}.${symbol}`} id={`${listId}-${index}`}
        role="option" aria-selected={highlight === index} onMouseDown={event => event.preventDefault()}
        onClick={() => onSelect(symbol)}
        className="flex cursor-pointer justify-between gap-2 rounded-md px-2 py-1.5 hover:bg-fill aria-selected:bg-fill">
        <span>{symbol}</span><span className="text-ink-2">{exchanges[exchange] ?? exchange}</span>
      </li>)}
    </ul>, document.body)}
    {currentSuggestions?.message && <p role="status" className="break-words text-xs text-ink-2">{currentSuggestions.message}</p>}
    {downloadProduct && <button type="button" disabled={downloading} ref={downloadButton} onMouseDown={event => event.preventDefault()} className="cursor-pointer rounded-lg border border-line px-2.5 py-1.5 text-xs text-ink-1 hover:bg-fill disabled:opacity-45"
      onClick={() => void download()}>{downloading ? '下载中…' : `下载${downloadProduct.name}合约`}</button>}
    {error && <p role="alert" className="break-words text-xs text-warn">{error}</p>}
  </>
  const inputProps = accountId === undefined ? {} : {
    onClick: () => {
      const field = input.current
      if (!prefix && field && !field.readOnly && validPrefix.test(field.value.trim())) search(field.value)
    },
    role: 'combobox', 'aria-autocomplete': 'list' as const, 'aria-expanded': expanded,
    'aria-controls': expanded ? listId : undefined,
    'aria-activedescendant': expanded && highlight >= 0 ? `${listId}-${highlight}` : undefined,
  }
  return { inputProps, panel, search, dismissCandidates, onSearchKey, onFormKey, downloading, downloadButton,
    highlightFirst: (code: string) => {
      input.current?.focus()
      setPrefix(code)
      setHighlight(0)
      if (list.current) list.current.scrollTop = 0
    } }
}
