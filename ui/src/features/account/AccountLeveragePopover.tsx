import { updateAccount } from '@/features/account/updateAccount'
import { Link2, Unlink2 } from 'lucide-react'
import { useId, useRef, useState } from 'react'
import { useOpenAccountSettings } from '@/features/account/useAccountSettingsLink'
import { LeverageInput } from '@/features/account/LeverageInput'
import { AccountOverviewConfigButton } from '@/features/account/AccountOverviewHero'
import { notifyAccountSettingsSave } from '@/features/account/accountSettingsNavigation'
import { formatLeverage, leverageError, leverageValue } from '@/features/account/leverage'
import { leverageSettingsPatch } from '@/features/account/leverageSettings'
import { shortErrorReason } from '@/lib/errorInfo'
import { useDomainStore } from '@/stores/domain'
import { useToastStore } from '@/stores/ui'
import type { Account, ChannelCapability, TrialLeverageOverrides } from '@/types/api'

type Side = 'long' | 'short'

interface Draft {
  base: { long_leverage: number; short_leverage: number; weight_precision: number }
  long: string
  short: string
  gap: number
}

export function AccountLeveragePopover({ accountId, account, channel, value, onTrialChange }: {
  accountId: number
  account: Account | null | undefined
  channel: ChannelCapability | undefined
  value: string | null
  onTrialChange?: (overrides: TrialLeverageOverrides | null, invalid: boolean, changes: TrialLeverageOverrides) => void
}) {
  const id = useId()
  const openSettings = useOpenAccountSettings(accountId)
  const preference = `axile:leverage-linked:${accountId}`
  const [linked, setLinked] = useState(true)
  const Chain = linked ? Link2 : Unlink2
  const panel = useRef<HTMLDivElement>(null)
  const [saving, setSaving] = useState(false)
  const [draft, setDraft] = useState<Draft | null>(null)
  const showShort = channel?.ui.show_short_leverage ?? false
  const limits = channel?.leverage
  const toggle = () => {
    if (!linked && draft) setDraft({ ...draft, gap: Number(draft.long) - Number(draft.short) })
    setLinked(!linked)
    try { localStorage.setItem(preference, String(!linked)) } catch { /* 仍可在当前页面切换。 */ }
  }

  // 整次编辑固定基准，账户轮询不改变原值。
  const open = () => {
    if (!account || !channel) return
    const base = {
      long_leverage: account.long_leverage ?? channel.defaults.long_leverage,
      short_leverage: account.short_leverage ?? channel.defaults.short_leverage,
      weight_precision: account.weight_precision,
    }
    try { setLinked(localStorage.getItem(preference) !== 'false') } catch { /* 保留当前选择。 */ }
    if (onTrialChange && draft) return
    const { long_leverage: long, short_leverage: short } = base
    setDraft({ base, long: String(long), short: String(short), gap: long - short })
  }

  // 联动时保持多空差值，任一侧到达渠道边界，两侧一起停止。
  const linkedGap = linked && showShort && draft ? draft.gap : 0
  const sideLimits = (gap: number) => {
    if (!limits || !gap) return limits
    const round = (value: number) => Number(formatLeverage(value, limits.step))
    return { ...limits, min: round(limits.min + Math.max(0, gap)), max: round(limits.max + Math.min(0, gap)) }
  }
  const longLimits = sideLimits(linkedGap)
  const shortLimits = sideLimits(-linkedGap)
  const edit = (side: Side, text: string) => {
    if (!draft || !limits) return
    const next = { ...draft, [side]: text }
    const value = leverageValue(text, side === 'long' ? longLimits : shortLimits)
    if (linked && showShort && value != null) {
      if (side === 'long') next.short = formatLeverage(value - draft.gap, limits.step)
      else next.long = formatLeverage(value + draft.gap, limits.step)
    }
    setDraft(next)
    if (onTrialChange) {
      const long = leverageValue(next.long, longLimits)
      const short = showShort ? leverageValue(next.short, shortLimits) : null
      const invalid = long === null || (showShort && short === null)
      const changed = long !== next.base.long_leverage || (showShort && short !== next.base.short_leverage)
      onTrialChange(!invalid && changed ? {
        long_leverage: long!, ...(showShort ? { short_leverage: short! } : {}),
      } : null, invalid, {
        ...(long != null && long !== next.base.long_leverage ? { long_leverage: long } : {}),
        ...(short != null && short !== next.base.short_leverage ? { short_leverage: short } : {}),
      })
    }
  }
  const longError = draft && leverageError(draft.long, longLimits)
  const shortError = draft && showShort ? leverageError(draft.short, shortLimits) : null
  const patch = draft && !longError && !shortError ? leverageSettingsPatch(draft.base, {
    long_leverage: Number(draft.long),
    short_leverage: showShort ? Number(draft.short) : null,
    weight_precision: draft.base.weight_precision,
  }) : null
  const dirty = !!patch && Object.keys(patch).length > 0
  const showActions = dirty || !!longError || !!shortError
  const canSave = patch && dirty && !saving
  const save = async () => {
    if (!canSave) return
    setSaving(true)
    try {
      const updated = await updateAccount(accountId, patch)
      panel.current?.hidePopover()
      if (!updated) return
      notifyAccountSettingsSave(accountId, updated)
      void useDomainStore.getState().refreshAccounts()
      useToastStore.getState().toast('杠杆已保存')
    } catch (error) {
      useToastStore.getState().toast(`杠杆保存失败，${shortErrorReason(error)}`)
    } finally {
      setSaving(false)
    }
  }
  const field = (side: Side) => {
    if (!draft) return null
    const label = !showShort ? '杠杆' : side === 'long' ? '多' : '空'
    const original = draft.base[`${side}_leverage`]
    const changed = !draft[side].trim() || Number(draft[side]) !== original
    const fieldId = `${id}-${side}`
    return <div role="group" aria-label={label} className="mt-5 flex items-center gap-3">
      <label htmlFor={fieldId} className="text-ink-2">{label}</label>
      <div className="relative min-w-0 flex-1">
        <span id={fieldId + '-original'} className={`num pointer-events-none absolute inset-0 flex items-center justify-center text-base font-medium transition-all duration-200 motion-reduce:transition-none ${changed ? '-translate-y-[30px] scale-75 text-ink-3' : 'opacity-0'}`}>
          <span className="sr-only">原值</span>{original} ×
        </span>
        <LeverageInput id={fieldId} describedBy={fieldId + '-original'} value={draft[side]}
          limits={side === 'long' ? longLimits : shortLimits} invalid={!!(side === 'long' ? longError : shortError)}
          onChange={text => edit(side, text)} />
      </div>
    </div>
  }
  return <>
    <AccountOverviewConfigButton label="杠杆" title="调整杠杆" value={value}
      disabled={!account || !channel || saving} popoverTarget={id} />
    <div ref={panel} id={id} popover="auto" role="dialog" aria-label="调整杠杆"
      onBeforeToggle={event => { if (event.newState === 'open') open(); else if (!onTrialChange || !showActions) setDraft(null) }}
      className="select-pop-in fixed inset-auto m-0 my-1.5 w-[21rem] max-w-[calc(100vw-1rem)] rounded-xl border border-line bg-popover p-4 text-sm text-ink-1 shadow-popover [position-anchor:auto] [top:anchor(bottom)] [left:clamp(0.5rem,anchor(left),100vw_-_21.5rem)] [position-try-fallbacks:flip-block]">
      {draft && <form onSubmit={event => { event.preventDefault(); if (!onTrialChange) void save() }}>
        <fieldset disabled={saving} className="min-w-0">
          <div className="flex items-center justify-between text-[13.5px]">
            {showShort && <button type="button" role="switch" aria-checked={linked} onClick={toggle} disabled={!linked && !!(longError || shortError)}
              title={linked ? '解除多空联动' : '开启多空联动'}
              className="flex h-7 cursor-pointer items-center gap-1.5 rounded text-ink-3 hover:underline focus-visible:outline-2 focus-visible:outline-accent aria-checked:text-accent disabled:opacity-40">
              <Chain size={16} aria-hidden />多空联动
            </button>}
            {!onTrialChange && <button type="button" className="ml-auto cursor-pointer font-semibold text-accent hover:underline"
              onClick={() => { panel.current?.hidePopover(); openSettings('leverage') }}>
              杠杆和权重 →
            </button>}
          </div>
          {field('long')}
          {showShort && field('short')}
          {(longError || shortError) && <p role="alert" className="mt-2 text-xs text-warn">{longError || shortError}</p>}
          {!onTrialChange && <div inert={!showActions} className={`grid transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${showActions ? 'grid-rows-[1fr]' : 'grid-rows-[0fr]'}`}>
            <div className="min-h-0 overflow-hidden">
              <div className={`mt-4 grid grid-cols-2 gap-2 ${showShort ? "ml-[calc(1em+0.75rem)]" : "ml-[calc(2em+0.75rem)]"}`}>
                <button type="button" onClick={() => panel.current?.hidePopover()}
                  className="h-9 cursor-pointer rounded-lg bg-fill px-3 font-medium text-ink-2 hover:bg-option-hover focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-accent">
                  取消
                </button>
                <button type="submit" disabled={!canSave}
                  className="h-9 cursor-pointer rounded-lg bg-accent-solid px-3 font-medium text-on-accent focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-accent disabled:cursor-default disabled:opacity-40">
                  保存
                </button>
              </div>
            </div>
          </div>}
        </fieldset>
      </form>}
    </div>
  </>
}
