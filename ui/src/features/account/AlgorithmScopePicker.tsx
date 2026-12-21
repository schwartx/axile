import { useEffect, useRef, useState } from 'react'
import { Check, LoaderCircle, Plus } from 'lucide-react'
import { InputHint } from '@/components/ui/InputHint'
import { Tooltip } from '@/components/ui/Tooltip'
import { ApiError } from '@/lib/api/client'
import { validateAlgorithmScope } from '@/lib/api/system'
import { shortErrorReason } from '@/lib/errorInfo'
import { algorithmScopeLabel } from '@/features/account/productAlgorithms'
import type { BrokerCapability } from '@/types/api'

/** 展示可配置的调仓范围，输入由交易接口后端校验后才能加入草稿。 */
export function AlgorithmScopePicker({ broker_type, capability, products, value, onChange, onAdd }: {
  broker_type: string; capability: BrokerCapability['algorithm_scope']; products: string[]; value: string
  onChange: (value: string) => void; onAdd: (value: string) => void
}) {
  const [adding, setAdding] = useState(false)
  const rowRef = useRef<HTMLDivElement>(null)
  const inputRef = useRef<HTMLInputElement>(null)
  const addButtonRef = useRef<HTMLButtonElement>(null)
  const [code, setCode] = useState('')
  const [attempt, setAttempt] = useState(0)
  const [validation, setValidation] = useState<{ input: string; code?: string; error?: string; retryable?: boolean } | null>(null)
  const input = code.trim()
  const formatError = input && capability && !new RegExp(`^(?:${capability.pattern})$`, 'i').test(input)
    ? `格式不正确，请按示例输入：${capability.example}` : null
  const current = validation?.input === input ? validation : null
  const label = (key: string) => algorithmScopeLabel(broker_type, key)
  const normalized = current?.code
  const duplicate = normalized && products.some(product => product.toLowerCase() === normalized.toLowerCase())
    ? `${label(normalized)} 已配置，请直接选择` : null
  const error = current?.error || duplicate
  const pending = Boolean(input && !error && !current?.code)

  useEffect(() => {
    if (!input || !capability) return
    const controller = new AbortController()
    setValidation(null)
    const timer = setTimeout(() => {
      if (formatError) { setValidation({ input, error: formatError }); return }
      void validateAlgorithmScope(broker_type, input, controller.signal).then(result => {
        if (!controller.signal.aborted) setValidation({ input, code: result.code })
      }).catch(reason => {
        if (!controller.signal.aborted) setValidation({
          input, error: shortErrorReason(reason), retryable: !(reason instanceof ApiError) || reason.status >= 500,
        })
      })
    }, 300)
    return () => { clearTimeout(timer); controller.abort() }
  }, [broker_type, input, capability, formatError, attempt])

  useEffect(() => {
    if (!adding || !inputRef.current) return
    // 等展开样式生效后再聚焦。
    const frame = requestAnimationFrame(() => {
      inputRef.current?.focus({ preventScroll: true })
    })
    return () => cancelAnimationFrame(frame)
  }, [adding])

  const focusProduct = () => rowRef.current?.querySelector<HTMLButtonElement>('[aria-label="调仓算法范围"] > button[aria-pressed="true"]')?.focus({ preventScroll: true })

  const resetInput = () => { setAdding(false); setCode(''); setValidation(null) }
  const close = () => {
    resetInput()
    requestAnimationFrame(() => addButtonRef.current?.focus({ preventScroll: true }))
  }
  const add = () => {
    if (!current?.code || error || pending) return
    onAdd(current.code)
    resetInput()
    requestAnimationFrame(focusProduct)
  }
  return <div ref={rowRef} className="flex min-w-0 flex-col py-1">
    <div className="relative mb-1 flex h-9 items-center justify-between gap-2">
      <h2 className="shrink-0 text-sm font-semibold">品种配置</h2>
      {capability && !adding && <button type="button" ref={addButtonRef} aria-expanded={adding} aria-controls="algorithm-product-form"
        onClick={() => setAdding(true)}
        className="inline-flex cursor-pointer items-center gap-1 rounded-chip px-2 py-1.5 text-xs text-accent hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent">
        <Plus size={14} aria-hidden />添加品种
      </button>}
      {capability && <div id="algorithm-product-form" role="group" aria-label="添加品种" aria-hidden={!adding} inert={!adding}
        className={`absolute right-0 flex max-w-[calc(100%-4.5rem)] min-w-0 items-center gap-1 overflow-hidden rounded-chip bg-surface transition-[width,opacity] duration-[180ms] ease-out motion-reduce:transition-none ${adding ? 'w-60 opacity-100' : 'w-0 opacity-0'}`}>
          <div className="relative min-w-0 flex-1">
            <Tooltip open={adding && Boolean(error)} arrow interactive={Boolean(current?.retryable)} content={
              error && <div role="alert" className="select-pop-in space-y-2">
                <p className="text-warn">{error}</p>
                {current?.retryable && <button type="button" onClick={() => setAttempt(previous => previous + 1)}
                  className="cursor-pointer rounded-chip px-2 py-1 text-xs text-accent focus-visible:outline-2 focus-visible:outline-accent">重试</button>}
              </div>
            }>
              <input ref={inputRef} id="algorithm-product-code" aria-label="新增算法品种代码" aria-describedby="algorithm-code-status" aria-invalid={!!error} maxLength={80}
                value={code}
                onChange={event => { setCode(event.target.value); setValidation(null) }}
                onKeyDown={event => {
                  if (event.key === 'Enter') { event.preventDefault(); add() }
                  if (event.key === 'Escape') { event.preventDefault(); event.stopPropagation(); close() }
                }}
                className="h-8 w-full rounded-md border border-transparent bg-transparent px-1.5 text-xs text-ink-1 caret-accent transition-colors duration-150 aria-invalid:border-warn focus-visible:outline-1 focus-visible:-outline-offset-1 focus-visible:outline-accent motion-reduce:transition-none" />
            </Tooltip>
            <InputHint inputId="algorithm-product-code" value={code} suggestion={capability.example} className="left-[7px] text-xs"
              onFill={(value) => { setCode(value); setValidation(null) }} />
          </div>
          <button type="button" aria-label="确认添加品种" aria-busy={pending} onClick={add} disabled={!input || pending || !!error || !current?.code}
            className="inline-flex h-8 w-10 shrink-0 cursor-pointer items-center justify-center rounded-md text-xs text-ink-1 transition-colors duration-150 hover:bg-fill active:bg-line focus-visible:outline-2 focus-visible:outline-accent disabled:cursor-not-allowed disabled:text-ink-3 motion-reduce:transition-none">
            {pending ? <LoaderCircle size={12} aria-hidden className="animate-spin motion-reduce:animate-none" /> : '添加'}
          </button>
          <button type="button" aria-label="取消添加品种" onClick={close}
            className="h-8 shrink-0 cursor-pointer rounded-md px-1.5 text-xs text-ink-2 transition-colors duration-150 hover:bg-fill hover:text-ink-1 active:bg-line focus-visible:outline-2 focus-visible:outline-accent motion-reduce:transition-none">取消</button>
          <span id="algorithm-code-status" aria-live="polite" className="sr-only">
            {pending ? '品种代码校验中' : !error && current?.code ? `代码格式通过：${label(current.code)}` : ''}
          </span>
      </div>}
    </div>
    <div role="group" aria-label="调仓算法范围" className="flex max-h-[min(7rem,20dvh)] min-w-0 flex-wrap gap-1 overflow-y-auto p-0.5">
      {['', ...products].map(key => <button key={key} type="button" aria-pressed={key === value} onClick={() => onChange(key)}
        className={`inline-flex max-w-full cursor-pointer items-center gap-1 rounded-chip border px-2 py-1 text-sm transition-colors duration-[140ms] focus-visible:outline-2 focus-visible:outline-accent motion-reduce:transition-none ${key === value ? 'border-accent bg-accent/10 font-semibold text-ink-1' : 'border-line text-ink-2 hover:bg-fill'}`}>
        <span className="break-all">{key ? label(key) : '默认'}</span>
        <Check size={14} aria-hidden className={`shrink-0 transition-opacity duration-[140ms] motion-reduce:transition-none ${key === value ? 'opacity-100' : 'opacity-0'}`} />
      </button>)}
    </div>
  </div>
}
