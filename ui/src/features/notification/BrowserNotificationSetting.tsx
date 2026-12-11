import { useEffect, useId, useState } from 'react'
import { AccessibilitySwitch } from '@/components/ui/AccessibilitySwitch'
import { enabled, preferenceKey, type Scope } from '@/features/notification/browserNotifications'

export function BrowserNotificationSetting({ scope }: { scope: Scope }) {
  const id = useId()
  const [checked, setChecked] = useState(() => enabled(scope))
  const [message, setMessage] = useState('')
  useEffect(() => {
    const sync = () => setChecked(enabled(scope))
    window.addEventListener('storage', sync)
    window.addEventListener('focus', sync)
    return () => { window.removeEventListener('storage', sync); window.removeEventListener('focus', sync) }
  }, [scope])
  const supported = typeof Notification !== 'undefined'
  async function change(on: boolean) {
    if (on && await Notification.requestPermission() !== 'granted') {
      setMessage('请在浏览器的网站设置中允许通知')
      return
    }
    if (on) localStorage.setItem(preferenceKey(scope), 'on')
    else localStorage.removeItem(preferenceKey(scope))
    setMessage('')
    setChecked(on)
    window.dispatchEvent(new Event('browser-notifications-change'))
  }
  return <section data-setting="浏览器通知" className="flex items-center justify-between gap-4 border-b border-line py-4 mb-4">
    <div><h3 id={id} className="text-base font-semibold">浏览器通知</h3>
      <p id={id + '-hint'} className="mt-1 text-sm text-ink-3">{!supported ? '当前浏览器环境不支持通知' : message || (scope === 'system' ? '在此浏览器接收系统告警' : '在此浏览器接收该账户的委托回报、成交回报和执行结果')}</p></div>
    <AccessibilitySwitch checked={checked} disabled={!supported} labelledBy={id} describedBy={id + '-hint'} onChange={change} />
  </section>
}
