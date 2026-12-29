import { ArrowUpRight, Check } from 'lucide-react'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { useEffect, useLayoutEffect, useId, useRef, useState, useSyncExternalStore, type ReactNode } from 'react'
import { ChoiceGroup } from '@/components/ui/ChoiceGroup'
import { ParameterNumberInput } from '@/components/ui/ParameterNumberInput'
import { AlgorithmTemplates } from '@/features/setup/AlgorithmTemplates'
import { Select } from '@/components/ui/Select'
import { Skeleton } from '@/components/ui/Skeleton'
import { Toggle } from '@/features/account/editUi'
import { useBrokerDescriptor } from '@/stores/brokers'
import {
  algorithmSchemaDefaults, algorithmSchemaFields, algorithmFieldOptions, algorithmNumericDisplay,
  validateAlgorithmSchemaParams, type AlgorithmSchemaField,
} from '@/features/setup/algorithmSchema'
import { algoLabel, validateAlgorithmParams, type AlgorithmRef } from '@/features/setup/algorithms'
import { algorithmCatalog, availableAlgorithms } from '@/features/setup/algorithmCatalog'
import type { AlgorithmInfo, AlgorithmSlot, BrokerType } from '@/types/api'
import { useReadRecovery } from '@/lib/hooks/useReadRecovery'

// 保持 Object.keys 直接包住 glob，Vite 只生成路径名单，不引入图解模块。
const storyPaths = new Set(Object.keys(import.meta.glob('/stories/articles/*/index.tsx')))

function storyUrl(method: string) {
  const slug = method.toLowerCase()
  return storyPaths.has(`/stories/articles/${slug}/index.tsx`) ? `/stories/index.html?article=${encodeURIComponent(slug)}` : undefined
}

/** 换 method 时参数区交叉淡半程（总约 140+140ms）。 */
const PARAMS_FADE_MS = 140

/**
 * 换算法时：选择器行外的参数区做短交叉淡 + 高度过渡。
 * 同 method 下改 params 硬更新，不触发淡入（避免拖数字也闪）。
 */
function MethodParamsStage({ method, children }: { method: string; children: ReactNode }) {
  const methodRef = useRef(method)
  const [body, setBody] = useState(children)
  const [opaque, setOpaque] = useState(true)
  const [height, setHeight] = useState<number | undefined>(undefined)
  const innerRef = useRef<HTMLDivElement>(null)
  const heightTimerRef = useRef<number | undefined>(undefined)
  const boot = useRef(true)

  // 同 method：同步最新 children（改参数）。
  useEffect(() => {
    if (method !== methodRef.current) return
    setBody(children)
  }, [children, method])

  // 换 method：先淡出 → 换内容 → 淡入。
  useEffect(() => {
    if (method === methodRef.current) {
      // 快速切回仍在显示的算法时，撤销尚未完成的淡出。
      setOpaque(true)
      return
    }

    const reduced =
      typeof window !== 'undefined' && window.matchMedia('(prefers-reduced-motion: reduce)').matches
    if (reduced || boot.current) {
      methodRef.current = method
      setBody(children)
      setOpaque(true)
      setHeight(undefined)
      boot.current = false
      return
    }

    setHeight(innerRef.current?.offsetHeight)
    setOpaque(false)
    const t = window.setTimeout(() => {
      methodRef.current = method
      setBody(children)
      setOpaque(true)
    }, PARAMS_FADE_MS)
    return () => window.clearTimeout(t)
  }, [method, children])

  useEffect(() => {
    boot.current = false
    return () => {
      if (heightTimerRef.current !== undefined) window.clearTimeout(heightTimerRef.current)
    }
  }, [])

  // 只在 method 替换期间量一次新内容高度；结束后回到 auto，让内部条件展开独立走布局流。
  useLayoutEffect(() => {
    const el = innerRef.current
    if (!el || height === undefined) return
    const frame = window.requestAnimationFrame(() => {
      setHeight(el.offsetHeight)
      if (heightTimerRef.current !== undefined) window.clearTimeout(heightTimerRef.current)
      heightTimerRef.current = window.setTimeout(() => setHeight(undefined), 150)
    })
    return () => window.cancelAnimationFrame(frame)
    // body 是 method 替换的唯一触发源；height 后续变化不应重新采样自身动画。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [body])

  return (
    <div
      className={`overflow-hidden transition-[height,opacity] duration-150 ease-[cubic-bezier(0.4,0,0.2,1)] motion-reduce:transition-none`}
      style={{
        height: height != null ? height : undefined,
        opacity: opaque ? 1 : 0,
      }}
    >
      <div ref={innerRef}>{body}</div>
    </div>
  )
}

/** 数字框：藏原生 spinner + 产品 focus，避免系统亮蓝/箭头掉队。 */
const FIELD =
  'w-28 rounded-[9px] border border-ink-3/30 bg-surface px-3 py-1.5 text-right text-[15px] num outline-none transition-[border-color] duration-200 ease-[cubic-bezier(0.4,0,0.2,1)] focus:border-accent motion-reduce:transition-none [-moz-appearance:textfield] [&::-webkit-inner-spin-button]:m-0 [&::-webkit-inner-spin-button]:appearance-none [&::-webkit-outer-spin-button]:m-0 [&::-webkit-outer-spin-button]:appearance-none'
const VALUE_FIELD =
  'w-full max-w-72 rounded-[9px] border border-ink-3/30 bg-surface px-3 py-1.5 text-[15px] outline-none transition-[border-color] duration-200 ease-[cubic-bezier(0.4,0,0.2,1)] focus:border-accent motion-reduce:transition-none'
const ROW = 'flex flex-col gap-2 border-t border-line py-3 sm:flex-row sm:items-center sm:justify-between'
const HINT = 'mt-1 block text-xs leading-relaxed text-ink-3'

/** 数字输入行：读写 params 里的某个数值键，超范围时给出琥珀色提示。 */
function NumRow({
  label,
  hint,
  value,
  onChange,
  min,
  max,
  step,
  suffix,
  exclusiveMin,
}: {
  label: string
  hint?: string
  value: number
  onChange: (v: number) => void
  min?: number
  max?: number
  step?: number
  suffix?: string
  exclusiveMin?: boolean
}) {
  const bad = (min !== undefined && (exclusiveMin ? value <= min : value < min)) ||
    (max !== undefined && value > max) || !Number.isFinite(value)
  return (
    <div className={ROW}>
      <span className="text-[15px]">
        {label} {hint && <span className={HINT}>{hint}</span>}
      </span>
      <span className="flex items-center gap-2">
        <input
          className={FIELD}
          aria-label={label}
          type="number"
          value={Number.isFinite(value) ? value : ''}
          min={min}
          max={max}
          step={step ?? 1}
          onChange={(e) => onChange(e.target.value === '' ? Number.NaN : Number(e.target.value))}
        />
        {suffix && <span className="w-6 text-[14px] text-ink-3">{suffix}</span>}
        {bad && <span className="text-[13px] text-warn">超范围</span>}
      </span>
    </div>
  )
}

/** 通用编辑器：自定义算法无专属 UI，直接编辑裸 JSON 参数。 */
function GenericEditor({
  params,
  onChange,
  onValidationError,
}: {
  params: Record<string, unknown>
  onChange: (p: Record<string, unknown>) => void
  onValidationError?: (error: string | null) => void
}) {
  // 切回栏目时 effect 会重新挂载，只有参数内容变化才应替换未完成的 JSON。
  const saved = JSON.stringify(params, null, 2)
  const [baseline, setBaseline] = useState(saved)
  const [text, setText] = useState(saved)
  const [err, setErr] = useState<string | null>(null)
  if (saved !== baseline) {
    setBaseline(saved)
    setText(saved)
    setErr(null)
  }
  useEffect(() => { onValidationError?.(err) }, [err, onValidationError])
  return (
    <div className="max-w-[620px]">
      <textarea
        className="w-full rounded-[11px] border border-ink-3/30 bg-surface p-3 font-mono text-[14px] leading-relaxed"
        aria-label="算法参数 JSON"
        rows={8}
        spellCheck={false}
        value={text}
        placeholder='{\n  "key": "value"\n}'
        onChange={(e) => {
          const t = e.target.value
          setText(t)
          const trimmed = t.trim()
          if (!trimmed) {
            setErr(null)
            onChange({})
            return
          }
          try {
            const parsed = JSON.parse(trimmed) as unknown
            if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
              setErr('params 必须是 JSON 对象')
              return
            }
            setErr(null)
            onChange(parsed as Record<string, unknown>)
          } catch (e2) {
            setErr(e2 instanceof Error ? e2.message : '无效 JSON')
          }
        }}
      />
      {err && <div className="mt-1 text-[13px] text-warn">JSON 有误：{err}</div>}
    </div>
  )
}

/** 将显示草稿与持久数值分离，保留输入中的小数点和空值。 */
function NumericSchemaField({ field, value, onChange, describedBy }: {
  field: AlgorithmSchemaField
  value: unknown
  onChange: (value: unknown) => void
  describedBy?: string
}) {
  const spec = field.schema
  const display = algorithmNumericDisplay(spec, value)
  const external = Number.isFinite(display.value) ? String(display.value) : ''
  const [draft, setDraft] = useState(external)
  const lastEmitted = useRef<unknown>(value)
  useEffect(() => {
    if (!Object.is(value, lastEmitted.current)) setDraft(external)
    lastEmitted.current = value
  }, [value, external])
  const parsed = draft.trim() === '' ? Number.NaN : Number(draft)
  const raw = draft.trim() === '' && spec.nullable ? null : parsed / display.scale
  const schema = { type: 'object', properties: { [field.name]: spec }, required: [field.name] }
  const error = validateAlgorithmSchemaParams({ [field.name]: raw }, schema)
  const mode = spec['x-control'] === 'presets' || spec['x-control'] === 'slider' || spec['x-control'] === 'numberflow' ? spec['x-control'] : 'stepper'
  // 排他边界仅阻止越界步进，不以显示步长缩窄手动输入的合法范围。
  const min = display.min
  const max = display.max
  return <ParameterNumberInput label={spec.title || field.name} value={draft} unit={display.suffix}
    duration={spec.type === 'integer' && display.suffix === '秒' && !spec.nullable}
    step={display.step} min={min} max={max} exclusiveMin={spec.exclusiveMinimum !== undefined} exclusiveMax={spec.exclusiveMaximum !== undefined} decimal={spec.type === 'number'} mode={mode}
    presets={spec['x-presets']?.map((item) => item * display.scale)}
    sliderMin={spec['x-slider-min']} sliderMax={spec['x-slider-max']} describedBy={describedBy}
    error={error ?? undefined} onChange={(next) => {
      setDraft(next)
      const nextValue = next.trim() === '' ? (spec.nullable ? null : Number.NaN) : Number(next) / display.scale
      lastEmitted.current = nextValue
      onChange(nextValue)
    }} />
}

export function SchemaFieldRow({ field, value, onChange }: {
  field: AlgorithmSchemaField
  value: unknown
  onChange: (value: unknown) => void
}) {
  const hintId = useId()
  const spec = field.schema
  const label = spec.title || field.name
  const hint = spec.description
  const error = validateAlgorithmSchemaParams({ [field.name]: value }, {
    type: 'object', properties: { [field.name]: spec }, required: field.required ? [field.name] : [],
  })
  const heading = <span className="min-w-0 text-[15px]">{label}{hint && <span id={hintId} className={HINT}>{hint}</span>}</span>
  if (spec.type === 'array') {
    const selected = Array.isArray(value) ? value : []
    return <div className={ROW}>{heading}
      <div role="group" aria-label={label} aria-describedby={hint ? hintId : undefined} className="flex flex-wrap gap-4">
        {spec.items?.enum.map((item) => <label key={item} className="flex cursor-pointer items-center gap-2">
          <span className="relative inline-flex shrink-0 items-center justify-center">
            <input type="checkbox" checked={selected.includes(item)} onChange={(event) =>
              onChange(event.target.checked ? [...selected, item] : selected.filter((entry) => entry !== item))}
              className="peer size-4 cursor-pointer appearance-none rounded-[3px] border border-ink-3 bg-transparent checked:border-accent checked:bg-accent-soft hover:border-accent focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent forced-colors:appearance-auto" />
            <Check size={12} strokeWidth={2} aria-hidden="true" className="pointer-events-none absolute text-accent opacity-0 peer-checked:opacity-100 forced-colors:hidden" />
          </span>
          {spec['x-enum-labels']?.[item] ?? item}
        </label>)}
      </div>
    </div>
  }
  const options = algorithmFieldOptions(spec)
  if (options && (spec['x-control'] === 'choice' || spec['x-control'] === 'cards')) return (
    <div className={spec['x-control'] === 'cards' ? 'flex flex-col gap-2 border-t border-line py-3' : ROW}>
      {heading}
      <ChoiceGroup ariaLabel={label} describedBy={hint ? hintId : undefined} value={String(value ?? '')}
        variant={spec['x-control'] === 'cards' ? 'cards' : 'buttons'}
        options={options.map((option) => ({ ...option, description: spec['x-option-descriptions']?.[option.value] }))}
        onChange={(next) => onChange(spec.enum?.find((item) => String(item) === next) ?? next)} />
    </div>
  )
  if (options) return (
    <div className={ROW}>
      {heading}
      <Select className="min-w-[180px] shrink-0 justify-between px-3 py-1.5 text-[15px]" ariaLabel={label}
        value={String(value ?? '')} options={options}
        onChange={(next) => onChange(spec.enum?.find((item) => String(item) === next) ?? next)} />
    </div>
  )
  if (spec.type === 'boolean' && spec.nullable) return (
    <div className={ROW}>{heading}<Select ariaLabel={label} value={value == null ? '' : String(value)}
      options={[{ value: '', label: '未设置' }, { value: 'true', label: '开启' }, { value: 'false', label: '关闭' }]}
      onChange={(next) => onChange(next === '' ? null : next === 'true')} /></div>
  )
  if (spec.type === 'boolean') return (
    <div className={ROW}>{heading}<Toggle on={value === true} ariaLabel={label}
      describedBy={hint ? hintId : undefined} onClick={() => onChange(value !== true)} /></div>
  )
  if (!spec.decimal && (spec.type === 'integer' || spec.type === 'number')) {
    if ((spec.type === 'integer' && spec['x-unit'] === '秒') || spec.nullable || ['stepper', 'numberflow', 'presets', 'slider'].includes(spec['x-control'] ?? '')) return (
      <div className={ROW}>{heading}<NumericSchemaField field={field} value={value} onChange={onChange} describedBy={hint ? hintId : undefined} /></div>
    )
    const display = algorithmNumericDisplay(spec, value)
    return <NumRow label={label} hint={hint} {...display} onChange={(next) => onChange(next / display.scale)} />
  }
  return (
    <div className={ROW}>{heading}<input className={VALUE_FIELD} aria-label={label}
      aria-describedby={hint ? hintId : undefined} aria-invalid={!!error || undefined} inputMode={spec.decimal ? 'decimal' : undefined}
      placeholder={spec.nullable ? '未设置' : undefined}
      value={typeof value === 'string' || (spec.decimal && typeof value === 'number') ? String(value) : ''}
      onChange={(event) => onChange(event.target.value === '' && spec.nullable ? null : event.target.value)} /></div>
  )
}

/** 按 schema 声明组织参数；名称、说明、选项文案与数值单位只读取服务端 schema。 */
export function SchemaEditor({ info, params, onChange, onValidationError }: {
  info: AlgorithmInfo | null
  params: Record<string, unknown>
  onChange: (params: Record<string, unknown>) => void
  onValidationError?: (error: string | null) => void
}) {
  const fields = info ? algorithmSchemaFields(info.params_schema) : null
  const effective = { ...algorithmSchemaDefaults(fields ?? []), ...info?.default_params, ...params }
  const error = info && fields ? validateAlgorithmParams(effective, info) : null
  useEffect(() => { if (info && fields) onValidationError?.(error) }, [info, fields, error, onValidationError])
  if (!info || !fields) return <GenericEditor params={params} onChange={onChange} onValidationError={onValidationError} />
  const byName = new Map(fields.map((field) => [field.name, field]))
  const children = new Set(fields.flatMap((field) => field.schema['x-controls'] ?? []))
  function renderRow(field: AlgorithmSchemaField) {
    const fallbackInactive = field.name === 'market_fallback_enabled' && effective.chase_enabled === false
    const row = fallbackInactive
      ? { ...field, schema: { ...field.schema, description: '当前追单已关闭。可预设市价兜底，开启追单后生效。' } }
      : field
    return <SchemaFieldRow key={field.name} field={row} value={effective[field.name]}
      onChange={(value) => onChange({ ...params, [field.name]: value })} />
  }
  return (
    <div className="max-w-[720px]">
      {fields.filter((field) => !children.has(field.name)).map((field) => {
        const members = field.schema['x-controls']
        if (!members) return renderRow(field)
        return <fieldset key={field.name} aria-label={field.schema.title || field.name}
          className="my-2 min-w-0 rounded-lg border border-line px-3 [&>div:first-child]:border-t-0">
          {renderRow(field)}
          {effective[field.name] === true && members.map((name) => {
            const member = byName.get(name)
            return member && renderRow(member)
          })}
        </fieldset>
      })}
      {info.name === 'TWAP' && Number(effective.slices) > 0 && (
        <div className="text-xs text-ink-3">{Number(effective.total_duration) / Number(effective.slices)} 秒 / 片</div>
      )}
      {error && <div role="alert" className="py-2 text-[13px] text-warn">{error}</div>}
    </div>
  )
}

export interface AlgorithmEditorProps {
  slot: AlgorithmSlot
  broker_type: BrokerType
  value: AlgorithmRef | null
  onChange: (value: AlgorithmRef | null) => void
  allowClear?: boolean
  onValidationError?: (error: string | null) => void
  headerAction?: ReactNode
  nameVtName?: string
}

export function AlgorithmEditor({ slot, broker_type, value, onChange, allowClear, onValidationError, nameVtName, headerAction }: AlgorithmEditorProps) {
  const [invalid, setInvalid] = useState(false)
  useReadRecovery(() => algorithmCatalog.load())
  const catalog = useSyncExternalStore(algorithmCatalog.subscribe, algorithmCatalog.getSnapshot, algorithmCatalog.getSnapshot)
  useEffect(() => {
    const state = algorithmCatalog.getSnapshot()
    if (state.data === null && !state.error) void algorithmCatalog.load()
  }, [])
  useEffect(() => { if (value === null) onValidationError?.(null) }, [value, onValidationError])
  const descriptor = useBrokerDescriptor(broker_type)
  const fallback = slot === 'trade' ? descriptor?.defaults.trade_algorithm : descriptor?.defaults.empty_positions_algorithm
  const candidates = availableAlgorithms(catalog.data ?? [], broker_type, slot)
  const info = catalog.data?.find((algo) => algo.name === value?.method) ?? null
  const story = value && storyUrl(value.method)
  const currentAvailable = candidates.some((algo) => algo.name === value?.method)
  const options = candidates.map((algo) => ({ value: algo.name, label: algo.label ? `${algo.label} · ${algo.name}` : algo.name }))
  if (value && !currentAvailable) options.push({ value: value.method, label: `${value.method} · 当前配置，清单未提供` })
  const pick = (method: string) => {
    if (method === value?.method) return
    const next = candidates.find((algo) => algo.name === method)
    if (next) onChange({ method, params: { ...next.default_params } })
  }

  return (
    <div>
      <ErrorNotice intent="read" hasData={catalog.data != null} contextKey={`${broker_type}:${slot}`} title="算法清单加载失败" evidence={[{ label: '交易接口', value: broker_type }, { label: '槽位', value: slot }]} error={catalog.error} onRetry={() => algorithmCatalog.load()} />
      {catalog.data && candidates.length === 0 && <p className="mb-3 text-sm text-ink-3">当前交易接口无可选算法</p>}
      {value === null ? (
        <div className="text-sm text-ink-3">未设置 · 使用默认清仓逻辑
          <button type="button" disabled={!fallback} className="ml-3 text-accent disabled:opacity-50"
            onClick={() => { if (fallback) onChange(structuredClone(fallback)) }}>设置清仓算法</button>
        </div>
      ) : (
        <>
          <div className="mb-3 flex flex-wrap items-center gap-3">
            <Select ariaLabel={slot === 'trade' ? '主交易算法' : '清仓算法'}
              className="min-w-0 max-w-full justify-between px-3 py-1.5 text-[15px]" value={value.method} onChange={pick} options={options}
              selectedValue={<span className="block min-w-0 truncate">
                <span style={nameVtName ? { viewTransitionName: nameVtName } : undefined}>{algoLabel(value.method)}</span>
                <span className="text-ink-3"> · {value.method}</span>
              </span>} />
            {info && currentAvailable && <AlgorithmTemplates key={JSON.stringify([broker_type, value.method])}
              broker={broker_type} info={info} value={value} invalid={invalid} onChange={onChange} />}
            {story && <a href={story} target="_blank" rel="noopener noreferrer"
              className="inline-flex items-center gap-1 rounded-chip text-sm text-accent hover:underline focus-visible:outline-2 focus-visible:outline-accent">
              阅读图解<ArrowUpRight size={14} aria-hidden />
            </a>}
            {catalog.loading && <Skeleton className="h-4 w-8" />}
            {fallback && JSON.stringify(value) !== JSON.stringify(fallback) && <button type="button" className="text-sm text-ink-3 hover:text-ink-1"
              onClick={() => onChange(structuredClone(fallback))}>恢复默认</button>}
            {allowClear && <button type="button" className="text-sm text-ink-3 hover:text-warn" onClick={() => onChange(null)}>清除</button>}
            {headerAction}
          </div>
          <MethodParamsStage method={value.method}>
            <p className="mb-3 max-w-[720px] whitespace-pre-line text-sm leading-relaxed text-ink-2">{info?.description || '说明暂不可用'}</p>
            <SchemaEditor key={value.method} onValidationError={error => { setInvalid(!!error); onValidationError?.(error) }} info={info} params={value.params} onChange={(params) => onChange({ method: value.method, params })} />
          </MethodParamsStage>
        </>
      )}
    </div>
  )
}
