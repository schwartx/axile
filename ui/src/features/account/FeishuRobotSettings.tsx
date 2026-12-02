import { CircleAlert, CircleHelp } from 'lucide-react'
import { useEffect, useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { getAccountFeishuKey } from '@/lib/api/accounts'
import { Tooltip } from '@/components/ui/Tooltip'
import { FeishuKeyInput } from './FeishuWebhookInput'
import { extractFeishuKey } from './feishuUpdate'

/** undefined 沿用账户设置，null 表示明确移除。 */
export function FeishuRobotSettings({ accountId, configured, draft, disabled, inline, onChange }: {
  accountId?: number
  configured: boolean
  draft?: string | null
  inline?: boolean
  disabled?: boolean
  onChange: (next: string | null) => void
}) {
  const [open, setOpen] = useState(false)
  const [input, setInput] = useState('')
  const [loading, setLoading] = useState(false)
  const [readError, setReadError] = useState(false)
  const [readAttempt, setReadAttempt] = useState(0)
  const readSavedKey = configured && draft === undefined && accountId !== undefined
  useEffect(() => {
    if (!(inline || open) || !readSavedKey) return
    setLoading(true)
    setInput('')
    const controller = new AbortController()
    getAccountFeishuKey(accountId, controller.signal).then(({ feishu_key }) => {
      if (!controller.signal.aborted) {
        setInput(extractFeishuKey(feishu_key ?? ''))
        setReadError(false)
      }
    }).catch(() => {
      if (!controller.signal.aborted) setReadError(true)
    }).finally(() => {
      if (!controller.signal.aborted) setLoading(false)
    })
    return () => controller.abort()
  }, [inline, open, accountId, readSavedKey, readAttempt])
  const value = inline ? draft === undefined ? configured ? input : '' : draft ?? '' : input
  const hasRobot = draft === undefined ? configured : Boolean(draft)
  const apply = (value: string | null) => {
    onChange(value)
    setInput('')
    setOpen(false)
  }
  const field = <div aria-busy={loading && readSavedKey}>
    <FeishuKeyInput value={value} disabled={disabled || (loading && readSavedKey)} onChange={(key) => {
      if (inline) onChange(key || null)
      else setInput(key)
    }} />
    {readError && readSavedKey && <div className="mt-3 flex flex-wrap items-center gap-x-1.5 text-[13px]">
      <span role="alert" className="inline-flex items-center gap-1.5 text-warn">
        <CircleAlert size={13} aria-hidden />读取飞书机器人密钥失败
      </span>
      <span className="text-ink-3" aria-hidden>·</span>
      <button type="button" disabled={loading || disabled} className="cursor-pointer text-ink-2 enabled:hover:underline disabled:opacity-50"
        onClick={() => setReadAttempt((attempt) => attempt + 1)}>重试</button>
    </div>}
  </div>
  if (inline) return field
  return <div className="flex min-h-8 items-center gap-2 text-[13px] text-ink-2">
    {hasRobot && <span>飞书群机器人已设置</span>}
    <button type="button" disabled={disabled} className="cursor-pointer text-accent disabled:opacity-45"
      onClick={() => { setInput(draft ?? ''); setLoading(readSavedKey); setReadError(false); setOpen(true) }}>{hasRobot ? '设置' : '设置飞书群机器人'}</button>
    <Tooltip arrow content="飞书群机器人可选。试跑和正式运行时，函数可通过 AXILE_ACCOUNT_FEISHU_KEY 读取当前账户的机器人凭据。保存函数会保留已设置的机器人。">
      <button type="button" aria-label="飞书群机器人设置说明" onClick={event => event.currentTarget.focus()}
        className="inline-flex size-6 cursor-help items-center justify-center rounded text-ink-3 focus-visible:outline-accent"><CircleHelp size={14} /></button>
    </Tooltip>
    <CenteredModal open={open} ariaLabel="飞书群机器人" onClose={() => { setInput(''); setOpen(false) }}>
      {field}
      <div className="flex items-center gap-4 py-3 text-[14px]">
        {hasRobot && <button type="button" className="text-ink-2" onClick={() => apply(null)}>移除机器人</button>}
        <button type="button" disabled={!extractFeishuKey(input)} className="ml-auto text-accent disabled:opacity-45"
          onClick={() => apply(extractFeishuKey(input))}>应用到草稿</button>
      </div>
    </CenteredModal>
  </div>
}
