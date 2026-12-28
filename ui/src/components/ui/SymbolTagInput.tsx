import { createPortal } from 'react-dom'
import { useSuggestionPosition } from '@/components/ui/useSuggestionPosition'
import { X } from 'lucide-react'
import { useLayoutEffect, useRef, useState, type ClipboardEvent, type KeyboardEvent } from 'react'

import { appendUniqueSymbols, splitSymbols } from '@/components/ui/symbolTags'
import { catalogProductKey, matchingProducts, moveProductHighlight } from '@/features/instrumentCatalog/productSuggestions'
import { ProductOptions } from '@/features/instrumentCatalog/ProductPicker'
import type { Product } from '@/features/instrumentCatalog/catalogApi'
import { algorithmScopeLabel } from '@/features/account/productAlgorithms'
import { validateAlgorithmScope } from '@/lib/api/system'
import { shortErrorReason } from '@/lib/errorInfo'

interface SymbolTagInputProps {
  id: string
  value: string[]
  placeholder: string
  productControl?: { broker_type: string; products: Product[] }
  onEditing?: (editing: boolean) => void
  compact?: boolean
  fieldBackground?: boolean
  warn?: boolean
  invalid?: boolean
  describedBy?: string
  onChange: (value: string[]) => void
  otherGroup?: {
    label: string
    conflicts: string[]
    onAdd: (symbols: string[]) => void
    onMove: () => void
  }
}

/** 可连续录入、批量粘贴与快速删除的品种标签输入器。 */
export function SymbolTagInput({
  id,
  value,
  placeholder,
  productControl,
  onEditing,
  compact = false,
  fieldBackground = false,
  warn = false,
  invalid = false,
  describedBy,
  onChange,
  otherGroup,
}: SymbolTagInputProps) {
  const inputRef = useRef<HTMLInputElement | null>(null)
  const panel = useRef<HTMLDivElement>(null)
  useSuggestionPosition(inputRef, panel, 160)
  const [text, setText] = useState('')
  const [armed, setArmed] = useState<string | null>(null)
  const conflicts = otherGroup?.conflicts ?? []

  const tagClass = warn ? 'border-warn/45 bg-warn-tint text-warn' : 'border-line bg-fill text-ink-2'

  useLayoutEffect(() => {
    const input = inputRef.current
    if (compact && input === document.activeElement) input?.scrollIntoView({ block: 'nearest' })
  }, [compact, value.length])

  const request = useRef<AbortController | null>(null)
  useLayoutEffect(() => () => request.current?.abort(), [])
  const [active, setActive] = useState(-1)
  const [focused, setFocused] = useState(false)
  const [clipped, setClipped] = useState(false)
  const hasProducts = !!productControl
  // 联想浮层挂在标签滚动区外。输入框被滚出视野时，不能让候选盖住另一组。
  useLayoutEffect(() => {
    const input = inputRef.current
    if (!focused || !hasProducts || !input) return
    const observer = new IntersectionObserver(([entry]) => {
      setClipped(entry.intersectionRatio < 0.5)
    }, { threshold: 0.5 })
    observer.observe(input)
    return () => observer.disconnect()
  }, [focused, hasProducts])
  const [validating, setValidating] = useState(false)
  const [error, setError] = useState('')
  const label = (code: string) => productControl ? algorithmScopeLabel(productControl.broker_type, code) : code
  const matches = productControl ? matchingProducts(productControl.products, value.filter(code => code.includes('.')).map(code => label(code).toLowerCase()), text) : []
  const suggesting = hasProducts && focused && !!text.trim() && !validating && !error
  const showSuggestions = suggesting && !clipped
  const expanded = Boolean(showSuggestions && matches.length)
  const edit = (next: string) => {
    setText(next)
    setActive(-1)
    setError('')
    onEditing?.(Boolean(next.trim()))
  }
  const commit = async (raw: string) => {
    let incoming = [...new Set(splitSymbols(raw))]
    if (!incoming.length || request.current) return
    if (productControl) {
      const controller = new AbortController()
      request.current = controller
      edit(raw)
      setValidating(true)
      try {
        incoming = await Promise.all(incoming.map(async item =>
          catalogProductKey(productControl.products, item)
          ?? (await validateAlgorithmScope(productControl.broker_type, item, controller.signal)).code))
        if (controller.signal.aborted) return
      } catch (cause) {
        if (!controller.signal.aborted) setError(shortErrorReason(cause))
        return
      } finally {
        request.current = null
        setValidating(false)
      }
    }
    if (otherGroup) otherGroup.onAdd(incoming)
    else onChange(appendUniqueSymbols(value, incoming))
    edit('')
    setArmed(null)
  }

  const remove = (symbol: string) => {
    onChange(value.filter((item) => item !== symbol))
    setArmed(null)
    inputRef.current?.focus()
  }

  const handleKeyDown = (event: KeyboardEvent<HTMLInputElement>) => {
    if (event.nativeEvent.isComposing) return
    if (validating) return
    if (productControl && text && event.key === 'Escape') {
      event.preventDefault()
      event.stopPropagation()
      edit('')
      return
    }
    if (clipped && suggesting && (event.key === 'ArrowDown' || event.key === 'ArrowUp' || event.key === 'Enter')) {
      event.currentTarget.scrollIntoView({ block: 'nearest', behavior: 'instant' })
      if (event.key === 'Enter') {
        event.preventDefault()
        return
      }
    }
    if (suggesting && moveProductHighlight(event, matches, active, setActive)) return
    if (expanded && event.key === 'Enter') {
      event.preventDefault()
      void commit(matches[active]?.code ?? matches.find(product => product.name === text.trim())?.code ?? text)
      return
    }
    if (event.key === 'Tab') {
      if (text.trim()) void commit(text)
      return
    }
    if (event.key === 'Enter' || event.key === ',' || event.key === '，' || event.key === ' ') {
      event.preventDefault()
      void commit(text)
      return
    }
    if (event.key === 'Backspace' && !text && value.length) {
      const last = value[value.length - 1]
      if (armed === last) remove(last)
      else setArmed(last)
      return
    }
    setArmed(null)
  }

  const handlePaste = (event: ClipboardEvent<HTMLInputElement>) => {
    event.preventDefault()
    void commit(event.clipboardData.getData('text'))
  }

  return (
    <div>
      <div
        className={`flex min-w-0 cursor-text flex-wrap content-start items-center rounded-[9px] border focus-within:border-accent ${invalid ? 'border-warn' : 'border-ink-3/25 contrast:border-border-strong'} ${compact ? 'h-[76px] gap-1 overflow-y-auto px-2.5 py-1.5' : 'min-h-28 gap-x-1.5 gap-y-1 px-3 py-2'} ${compact && !fieldBackground ? 'bg-bg' : 'bg-field'}`}
        onClick={() => inputRef.current?.focus()}
      >
        {value.map((symbol) => (
          <span
            key={symbol}
            className={`inline-flex max-w-full items-center gap-1 rounded-[7px] border pl-2 font-mono text-[13px] ${compact ? 'h-6' : 'h-7'} ${tagClass} ${armed === symbol ? 'outline-2 outline-offset-1 outline-accent' : ''}`}
          >
            <span className="truncate" title={symbol}>{label(symbol)}</span>
            <button
              type="button"
              className={`grid shrink-0 cursor-pointer place-items-center rounded-r-[6px] text-current opacity-65 hover:opacity-100 focus-visible:outline-2 focus-visible:outline-accent ${compact ? 'h-6 w-6' : 'h-7 w-7'}`}
              aria-label={`删除 ${label(symbol)}`}
              onMouseDown={(event) => event.preventDefault()}
              onClick={(event) => {
                event.stopPropagation()
                remove(symbol)
              }}
            >
              <X size={13} />
            </button>
          </span>
        ))}
        <input
          role={productControl ? 'combobox' : undefined}
          aria-autocomplete={productControl ? 'list' : undefined}
          aria-expanded={productControl ? expanded : undefined}
          aria-controls={expanded ? `${id}-options` : undefined}
          aria-activedescendant={expanded && matches[active] ? `${id}-${matches[active].code}` : undefined}
          readOnly={validating}
          onFocus={() => setFocused(true)}
          onBlur={() => {
            setFocused(false)
            if (!productControl && text.trim()) void commit(text)
            setArmed(null)
          }}
          ref={inputRef}
          id={id}
          className={`max-w-full font-mono text-ink-1 outline-none placeholder:text-ink-3 ${compact ? 'h-6 min-w-[8rem] flex-1 bg-transparent text-[13px]' : 'h-6 min-w-[9rem] flex-1 bg-transparent text-sm placeholder:font-sans'}`}
          value={text}
          placeholder={value.length ? '继续输入…' : placeholder}
          autoComplete="off"
          autoCapitalize="none"
          autoCorrect="off"
          spellCheck={false}
          aria-describedby={[describedBy, otherGroup && `${id}-help`].filter(Boolean).join(' ') || undefined}
          aria-invalid={invalid || !!error || undefined}
          onChange={(event) => {
            const next = event.target.value
            if (/[\n,，\s]/.test(next)) void commit(next)
            else {
              if (clipped) event.currentTarget.scrollIntoView({ block: 'nearest', behavior: 'instant' })
              edit(next)
              setFocused(true)
            }
            setArmed(null)
          }}
          onKeyDown={handleKeyDown}
          onPaste={handlePaste}
        />
      </div>
      {showSuggestions && createPortal(<div ref={panel} className="select-pop-in fixed z-50 overflow-y-auto overscroll-contain rounded-lg border border-line bg-popover p-1 text-ink-1 shadow-card">
        <ProductOptions compact id={id} query={text} matches={matches} active={active} pick={code => void commit(code)} />
      </div>, inputRef.current?.closest('[popover]') ?? document.body)}
      {error && <p role="alert" className="mt-1 text-xs text-warn">{error}</p>}
      {/* 仅承载冲突提示（aria-live）；录入规则说明由调用方在整个分组级别给一次。 */}
      {otherGroup && <div id={`${id}-help`} className="text-xs text-ink-3 not-empty:mt-1" aria-live="polite">
        {conflicts.length ? (
          <span className="text-warn">
            {conflicts.map(label).join('、')} 已在「{otherGroup.label}」
            <button
              type="button"
              className="ml-2 cursor-pointer text-warn underline decoration-warn/40 underline-offset-2 hover:decoration-warn"
              onMouseDown={(event) => event.preventDefault()}
              onClick={() => {
                otherGroup.onMove()
                inputRef.current?.focus()
              }}
            >
              移至此组
            </button>
          </span>
        ) : null}
      </div>}
    </div>
  )
}
