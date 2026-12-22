import { useId } from 'react'
import { AccessibilitySwitch } from '@/components/ui/AccessibilitySwitch'
import { MacTimePicker } from '@/components/ui/MacTimePicker'
import type { GMSessions, StockPhases } from '@/features/setup/cron'

/** 阶段触发独立于盘中节奏；盘后能力尚未验证。 */
export function GMSessionControls({ phases, open, signalOnly, value: sessions, onChange }: {
  phases: StockPhases
  open: string
  signalOnly?: boolean
  value: GMSessions
  onChange: (value: GMSessions) => void
}) {
  const id = useId()
  const locked = phases.opening_locked
  return <div className="@container my-4 space-y-3">
    <p className="text-sm font-[640]">{signalOnly ? '特殊交易阶段 · A 股' : '特殊交易阶段 · 仅股票（GM）'}</p>
    <div className="grid grid-cols-1 gap-x-6 gap-y-4 @min-[640px]:grid-cols-2">
      {(Object.keys(phases) as (keyof GMSessions)[]).map(key => {
        const { start, label } = phases[key]
        const unavailable = key === 'after_hours'
        const selected = sessions[key]
        return <div key={key} className="flex flex-wrap items-center gap-3">
          <AccessibilitySwitch checked={selected.enabled} disabled={unavailable} labelledBy={`${id}-${key}`}
            describedBy={`${id}-${key}-range`} onChange={(enabled) => onChange({ ...sessions, [key]: { ...selected, enabled } })} />
          <div className="min-w-0 flex-1">
            <div id={`${id}-${key}`} className="text-sm font-[640]">{label}{key.startsWith('opening_') && '阶段'}</div>
            <div id={`${id}-${key}-range`} className="text-xs text-ink-3">
              {unavailable
                ? (signalOnly ? '暂不支持盘后生成信号' : '当前交易接口尚未验证盘后交易能力')
                : key === 'opening_locked' ? `${start}–${locked.last} 可选 · 北京时间` : `固定 ${start} 触发 · 北京时间`}
            </div>
          </div>
          {key === 'opening_locked' && <MacTimePicker ariaLabel="早盘不可撤单阶段触发时间" value={selected.time}
            min={locked.start} max={locked.last} compact
            onChange={(time) => onChange({ ...sessions, [key]: { ...selected, time } })} />}
        </div>
      })}
    </div>
    <p className="text-xs text-ink-3">{signalOnly
      ? '每个已开启阶段在交易日独立执行一次。'
      : `每个已开启阶段独立触发一次；${locked.end}–${open} 仅等待已有订单。补发不跨阶段，账户忙时跳过。撤单受限时保留原委托，确认结束后才可换单。`}</p>
  </div>
}
