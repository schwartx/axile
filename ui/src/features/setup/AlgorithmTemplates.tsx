import { useMemo, useRef, useState, useSyncExternalStore } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { Select } from '@/components/ui/Select'
import { validateAlgorithmParams } from '@/features/setup/algorithms'
import type { AlgorithmInfo, AlgorithmRef } from '@/types/api'

type Template = { name: string; params: AlgorithmRef['params'] }
const changed = 'axile-algorithm-templates'

function subscribe(notify: () => void) {
  window.addEventListener('storage', notify)
  window.addEventListener(changed, notify)
  return () => {
    window.removeEventListener('storage', notify)
    window.removeEventListener(changed, notify)
  }
}

function read(key: string) {
  try { return localStorage.getItem(key) ?? '[]' } catch { return null }
}

function parse(raw: string | null): Template[] | null {
  if (raw == null) return null
  try {
    const rows = JSON.parse(raw)
    return Array.isArray(rows) && rows.every(row =>
      typeof row?.name === 'string' && row.name.trim() && row.params &&
      typeof row.params === 'object' && !Array.isArray(row.params)) ? rows : null
  } catch { return null }
}

export function AlgorithmTemplates({ broker, info, value, invalid, onChange }: {
  broker: string
  info: AlgorithmInfo
  value: AlgorithmRef
  invalid: boolean
  onChange: (value: AlgorithmRef) => void
}) {
  const key = 'axile:algorithm-templates:v1:' + JSON.stringify([broker, value.method])
  const raw = useSyncExternalStore(subscribe, () => read(key))
  const templates = useMemo(() => parse(raw), [raw])
  const [draft, setDraft] = useState<string | null>(null)
  const [error, setError] = useState('')
  const [undo, setUndo] = useState<{ name: string; before: AlgorithmRef; applied: string } | null>(null)
  // 账户页会将与已保存配置相同的草稿替换为原对象。后续改动参数才取消撤销。
  if (undo && JSON.stringify(value.params) !== undo.applied) setUndo(null)
  const input = useRef<HTMLInputElement>(null)
  const compatible = (templates ?? []).filter(row => !validateAlgorithmParams({ ...info.default_params, ...row.params }, info))
  const close = () => { setDraft(null); setError('') }
  const name = draft?.trim()
  const duplicate = templates?.some(row => row.name === name)
  const save = () => {
    if (!name || invalid || duplicate || !templates) return
    try {
      if (read(key) !== raw) { setError('模板列表已更新，请重新打开。'); return }
      localStorage.setItem(key, JSON.stringify([...templates, { name, params: value.params }]))
      window.dispatchEvent(new Event(changed))
      close()
    } catch { setError('未能保存模板，请检查浏览器存储权限和可用空间。') }
  }

  return <>
    <Select ariaLabel="参数模板" placeholder="参数模板" value={-1} menuWidth={232}
      options={[...compatible.map((row, index) => ({ value: index, label: row.name })), { value: -2, label: '将当前参数存为模板…' }]}
      onChange={choice => {
        if (choice === -2) { setDraft(''); return }
        const template = compatible[choice]
        if (!template) return
        const applied = { method: value.method, params: structuredClone(template.params) }
        setUndo({ name: template.name, before: structuredClone(value), applied: JSON.stringify(applied.params) })
        onChange(applied)
      }} />
    {!templates && <span role="alert" className="text-sm text-warn">无法读取本地模板</span>}
    {undo && <span role="status" className="flex min-w-0 items-center gap-2 text-sm text-ink-2">
      <span className="truncate">已套用「{undo.name}」</span>
      <button type="button" className="shrink-0 text-accent hover:underline" onClick={() => { onChange(undo.before); setUndo(null) }}>撤销</button>
    </span>}
    <CenteredModal open={draft !== null} title="保存参数模板" onClose={close} initialFocusRef={input}
      subtitle={(info.label || value.method) + ' · ' + broker + ' · 仅保存在此浏览器'}
      footer={<div className="flex justify-end gap-3">
        <button type="button" className="rounded-chip px-3 py-2 text-sm hover:bg-fill" onClick={close}>取消</button>
        <button type="button" className="rounded-chip bg-accent px-4 py-2 text-sm text-on-accent disabled:opacity-45"
          disabled={!name || duplicate || invalid || !templates} onClick={save}>保存模板</button>
      </div>}>
      <label className="grid gap-2 text-sm">模板名称
        <input ref={input} value={draft ?? ''} maxLength={60} className="rounded-lg border border-border-strong bg-field px-3 py-2 focus-visible:outline-accent"
          onChange={event => { setDraft(event.target.value); setError('') }}
          onKeyDown={event => { if (event.key === 'Enter' && !event.nativeEvent.isComposing) { event.preventDefault(); save() } }} />
      </label>
      <p className="mt-2 text-sm text-ink-2">套用时只复制参数。提交账户设置后才生效。</p>
      <p role="alert" className="mt-1 text-sm text-warn">{error || (!templates ? '本地存储不可用' : invalid ? '请先修正当前参数' : duplicate ? '此名称已使用，请更换名称' : '')}</p>
    </CenteredModal>
  </>
}
