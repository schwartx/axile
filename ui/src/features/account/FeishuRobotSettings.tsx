import { CircleHelp } from 'lucide-react'
import { useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { Tooltip } from '@/components/ui/Tooltip'
import { FeishuWebhookInput } from './FeishuWebhookInput'
import { extractFeishuKey } from './feishuUpdate'

/** undefined 沿用账户设置，null 表示明确移除。 */
export function FeishuRobotSettings({ configured, draft, disabled, onChange }: {
  configured: boolean
  draft?: string | null
  disabled?: boolean
  onChange: (next: string | null) => void
}) {
  const [open, setOpen] = useState(false)
  const [input, setInput] = useState('')
  const hasRobot = draft === undefined ? configured : Boolean(draft)
  const apply = (value: string | null) => {
    onChange(value)
    setInput('')
    setOpen(false)
  }
  return <div className="flex min-h-8 items-center gap-2 text-[13px] text-ink-2">
    {hasRobot && <span>飞书群机器人已设置</span>}
    <button type="button" disabled={disabled} className="cursor-pointer text-accent disabled:opacity-45"
      onClick={() => { setInput(''); setOpen(true) }}>{hasRobot ? '设置' : '设置飞书群机器人'}</button>
    <Tooltip arrow content="飞书群机器人可选。试跑和正式运行时，函数可通过 AXILE_ACCOUNT_FEISHU_KEY 读取当前账户的机器人凭据。保存函数会保留已设置的机器人。">
      <button type="button" aria-label="飞书群机器人设置说明" onClick={event => event.currentTarget.focus()}
        className="inline-flex size-6 cursor-help items-center justify-center rounded text-ink-3 focus-visible:outline-accent"><CircleHelp size={14} /></button>
    </Tooltip>
    <CenteredModal open={open} title="飞书群机器人" onClose={() => { setInput(''); setOpen(false) }}>
      <FeishuWebhookInput value={input} onChange={setInput} label="机器人 Webhook 地址" />
      <div className="flex items-center gap-4 py-3 text-[14px]">
        {hasRobot && <button type="button" className="text-ink-2" onClick={() => apply(null)}>移除机器人</button>}
        <button type="button" disabled={!extractFeishuKey(input)} className="ml-auto text-accent disabled:opacity-45"
          onClick={() => apply(extractFeishuKey(input))}>应用到草稿</button>
      </div>
    </CenteredModal>
  </div>
}
