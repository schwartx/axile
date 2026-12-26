import { useEffect, useId, useState } from 'react'
import { AccessibilitySwitch } from '@/components/ui/AccessibilitySwitch'
import { accountKinds, accountScope, kindLabel, enabled, preferenceKey, type Scope } from '@/features/notification/browserNotifications'

const hints = {
  order: '委托提交、确认或结束时，显示品种、买卖方向和委托状态。',
  trade: '每笔成交单独提醒，显示品种、买卖方向、成交量、成交价和货值。',
  execution: '账户执行结束时，汇总执行状态、总权益、今日涨跌幅和成交明细。',
}

export function BrowserNotificationSetting({ scope }: { scope: number | 'system' }) {
  if (scope === 'system') return <Setting scope={scope} label="浏览器通知" hint="在此浏览器接收系统告警" />
  return <section data-setting="浏览器通知">
    <p className="mt-1 text-sm text-ink-3">打开任意 Axile 页面时，只提醒开启订阅后发生的回报。</p>
    <div className="mt-2 divide-y divide-line">
      {accountKinds.map(kind => <Setting key={kind} scope={accountScope(scope, kind)} label={kindLabel[kind]} hint={hints[kind]} />)}
    </div>
  </section>
}

function Setting({ scope, label, hint }: { scope: Scope; label: string; hint?: string }) {
  const id = useId()
  const [checked, setChecked] = useState(() => enabled(scope))
  const [message, setMessage] = useState('')
  useEffect(() => {
    const sync = (event: Event) => {
      if (event instanceof StorageEvent) {
        if (event.key !== null && event.key !== preferenceKey(scope)) return
        setMessage('')
      }
      setChecked(enabled(scope))
    }
    window.addEventListener('storage', sync)
    window.addEventListener('focus', sync)
    return () => { window.removeEventListener('storage', sync); window.removeEventListener('focus', sync) }
  }, [scope])
  const supported = typeof Notification !== 'undefined'
  async function change(on: boolean) {
    if (on && Notification.permission !== 'granted') {
      try {
        if (await Notification.requestPermission() !== 'granted') {
          setMessage('请在浏览器的网站设置中允许通知')
          return
        }
      } catch {
        setMessage('无法请求通知权限，请检查浏览器的网站设置')
        return
      }
    }
    try {
      if (on) localStorage.setItem(preferenceKey(scope), 'on')
      else localStorage.removeItem(preferenceKey(scope))
    } catch {
      setChecked(enabled(scope))
      setMessage('通知设置未保存，请检查站点存储权限和剩余空间后重试')
      return
    }
    setMessage('')
    setChecked(enabled(scope))
    window.dispatchEvent(new Event('browser-notifications-change'))
  }
  return <section data-setting={label} className={`flex items-center justify-between gap-4 ${scope === 'system' ? 'mb-4 border-b border-line py-4' : 'py-3 last:pb-0'}`}>
    <div><h3 id={id} className="text-sm font-medium">{label}</h3>
      <p id={id + '-hint'} role="status" className="mt-1 text-sm text-ink-3">{!supported ? '当前浏览器环境不支持通知'
        : message || (checked === null ? '无法读取通知设置，请允许本站使用浏览器存储后重试' : hint)}</p></div>
    <AccessibilitySwitch checked={checked === true} disabled={!supported} labelledBy={id} describedBy={id + '-hint'} onChange={change} />
  </section>
}
