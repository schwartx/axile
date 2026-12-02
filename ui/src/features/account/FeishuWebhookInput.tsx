import { Copy } from 'lucide-react'
import { useId } from 'react'
import { TEXT } from '@/features/account/editUi'
import { extractFeishuKey } from '@/features/account/feishuUpdate'
import { useToastStore } from '@/stores/ui'

export function FeishuWebhookInput({ id, value, onChange, configured, disabled, required, label = '飞书 Webhook', placeholder, className = '' }: {
  id?: string
  value: string
  onChange: (value: string) => void
  configured?: boolean
  disabled?: boolean
  required?: boolean
  placeholder?: string
  label?: string
  className?: string
}) {
  return <div className={`min-w-0 flex-1 ${className}`}>
    <input id={id} aria-label={label} type="text" className={TEXT}
      value={value} disabled={disabled} required={required}
      placeholder={placeholder ?? (configured ? '已配置 · 留空保持不变' : '可粘贴整条 webhook 链接')}
      spellCheck={false} autoComplete="off" onChange={(event) => onChange(event.target.value)}
      onBlur={() => {
        const key = extractFeishuKey(value)
        if (key !== value) onChange(key)
      }} />
  </div>
}

export function FeishuKeyInput({ value, disabled, onChange }: {
  value: string
  disabled?: boolean
  onChange: (key: string) => void
}) {
  const inputId = useId()
  const toast = useToastStore((state) => state.toast)
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(value)
      toast('飞书机器人密钥已复制')
    } catch {
      toast('复制失败，请选中飞书机器人密钥后手动复制')
    }
  }
  return <div className="space-y-2">
    <label htmlFor={inputId} className="block text-[14px] text-ink-2">飞书机器人密钥</label>
    <div className="flex items-stretch gap-2">
      <FeishuWebhookInput id={inputId} value={value} disabled={disabled} label="飞书机器人密钥"
        placeholder="飞书机器人密钥或者完整 Webhook 链接" onChange={(raw) => onChange(extractFeishuKey(raw))} />
      <button type="button" disabled={!value || disabled}
        className="inline-flex shrink-0 cursor-pointer items-center gap-1.5 rounded-[9px] border border-border-strong px-3 text-[14px] text-ink-2 enabled:hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent disabled:cursor-default disabled:opacity-50"
        onClick={() => void copy()}><Copy size={15} aria-hidden />复制</button>
    </div>
  </div>
}
