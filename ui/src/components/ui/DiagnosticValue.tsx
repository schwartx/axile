/** 只展开真正的结构化字段，历史文本保留原有内容。 */
export function DiagnosticValue({ value }: { value: object }) {
  const entries: [string, unknown][] = Object.entries(value)
  if (!entries.length) return <code>{Array.isArray(value) ? '[]' : '{}'}</code>
  return <dl className="space-y-1 text-[13px] [overflow-wrap:anywhere]">{entries.map(([key, item]) => {
    const label = Array.isArray(value) ? `[${key}]` : key
    if (item !== null && typeof item === 'object') return <div key={key}>
      <dt className="sr-only">{label}</dt>
      <dd><details><summary tabIndex={0} className="cursor-pointer font-mono text-ink-2">{label}</summary>
        <div className="ms-2 border-s border-line ps-3"><DiagnosticValue value={item} /></div>
      </details></dd>
    </div>
    return <div key={key} className="flex flex-wrap items-baseline gap-x-3">
      <dt className="font-mono text-ink-3">{label}</dt>
      <dd className="min-w-0 whitespace-pre-wrap font-mono">{item === '' ? '""' : String(item)}</dd>
    </div>
  })}</dl>
}
