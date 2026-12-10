/** 账户设置中的定时任务与排程预览。 */
import { useCallback, useEffect, useLayoutEffect, useState } from 'react'
import type { Account } from '@/types/api'
import { RuntimeSyncStatus } from '@/features/account/RuntimeSyncStatus'
import { useAccountRuntimeSync } from '@/features/account/useAccountRuntimeSync'
import { useDomainStore } from '@/stores/domain'
import { useToastStore } from '@/stores/ui'
import { notifyAccountSettingsSave } from '@/features/account/accountSettingsNavigation'
import {
  gmTimerSessions,
  describeCron,
  parseSavedTimer,
  timerSupplement,
  timerStateToCronExpr,
  type TimerEditorState,
} from '@/features/setup/cron'
import { TimerEditor } from '@/features/setup/TimerEditor'
import { timerSettingsChange, useTimerSave } from '@/features/setup/timerSettings'
import { timerEditorError } from '@/features/setup/cron'
import { useChannelCatalogStore, useChannelDescriptor } from '@/stores/channels'
import { SIGNAL_CHANNEL } from '@/features/signal/signalData'
import { portfolioMarketDescriptor } from '@/features/portfolio/portfolioMarkets'
import {
  EditError,
  EditLoading,
  EditSaveBar,
} from '@/features/account/editUi'

export function AccountTimerSettings({ account: acc, onRefresh, onSavingChange }: {
  account: Account
  onRefresh: () => void
  onSavingChange?: (saving: boolean) => void
}) {
  const accountId = acc.id!
  const toast = useToastStore((s) => s.toast)
  const refreshAccounts = useDomainStore((s) => s.refreshAccounts)
  const runtime = useAccountRuntimeSync(accountId)
  const { saving, error: saveError, setError: setSaveError, save: saveSettings } = useTimerSave(accountId)
  useLayoutEffect(() => { onSavingChange?.(saving) }, [saving, onSavingChange])
  const channel = useChannelDescriptor(acc?.trade_channel)
  const channels = useChannelCatalogStore((state) => state.channels)
  const catalogError = useChannelCatalogStore((state) => state.error)
  const refreshCatalog = useChannelCatalogStore((state) => state.refresh)
  const signal = acc?.trade_channel === SIGNAL_CHANNEL
  const descriptor = signal ? portfolioMarketDescriptor(channels ?? [], acc.market) : channel
  const readTimer = useCallback(() => {
    if (!descriptor) return null
    const saved = parseSavedTimer(descriptor.schedule.kind, acc.cron_expr ?? '', descriptor.schedule.night,
      acc.supplement, acc.channel_options.gm)
    return signal ? { ...saved, autoOn: acc.is_started && saved.autoOn } : saved
  }, [acc, descriptor, signal])
  const [timer, setTimer] = useState(readTimer)
  const resetTimer = useCallback(() => {
    setTimer(readTimer())
    setSaveError(null)
  }, [readTimer, setSaveError])

  useEffect(() => {
    if (!timer && descriptor) resetTimer()
  }, [timer, descriptor, resetTimer])

  if (signal && !descriptor && (catalogError || channels))
    return <div className="px-4 pt-2 md:px-5"><EditError error={catalogError ?? new Error('所选市场未注册')} onRetry={refreshCatalog} /></div>

  if (!timer || !descriptor)
    return <EditLoading bare />

  const scheduleKind = descriptor.schedule.kind
  const cronNext = timerStateToCronExpr(scheduleKind, timer, descriptor.schedule.night)
  const supplement = timerSupplement(timer)
  const gmSessions = gmTimerSessions(descriptor.channel, timer)
  const change = timerSettingsChange(signal, descriptor.channel, {
    cronExpr: acc.cron_expr ?? '', isStarted: acc.is_started, supplement: acc.supplement, channelOptions: acc.channel_options,
  }, { cronExpr: cronNext, autoOn: timer.autoOn, supplement, gmSessions })
  const err = timerEditorError(timer) || (signal && timer.autoOn && !cronNext ? '请至少设置一个计算时点' : null)
  const changes = change ? [
    change.patch.is_started === false ? '暂停自动执行' : !signal && !cronNext ? '关闭自动调仓节奏' : '定时任务已改',
  ] : []

  // 与总览入口同构摘要（随草稿变）。
  const timerSummary = cronNext.trim()
    ? describeCron(scheduleKind, cronNext, descriptor.schedule.night, gmSessions) ?? '自定义执行节奏'
    : undefined

  const save = () => {
    if (err) return toast(`执行节奏有误：${err}`)
    if (!change) return toast('没有改动')
    void saveSettings(change, (updated) => {
      notifyAccountSettingsSave(accountId, updated)
      runtime.acceptSaved(updated.runtime_sync)
      void refreshAccounts()
      onRefresh()
    })
  }

  return (
    <section className="flex h-full flex-col">
      <div className="min-h-0 flex-1 overflow-auto">
        <TimerEditor
          tradeChannel={acc.trade_channel}
          scheduleChannel={descriptor.channel}
          scheduleKind={scheduleKind}
          nightSchedule={descriptor.schedule.night}
          value={timer}
          layout="page"
          scheduleSummary={timerSummary}
          leading={(
            <>
              <h3 className="text-base font-semibold">定时任务</h3>
              <p className="mt-2 text-sm leading-5 text-ink-2">
                {signal ? '时间均为北京时间。绑定组合后按计划执行，按通知设置推送信号。'
                  : '时间均为北京时间。保存执行计划后，账户保留当前启停状态。'}
              </p>
              <RuntimeSyncStatus runtime={runtime} disabled={saving} accountId={accountId} />
            </>
          )}
          onChange={(next) =>
            { setSaveError(null); setTimer((prev) => (typeof next === 'function' ? next(prev as TimerEditorState) : next)) }
          }
        />
      </div>

      <EditSaveBar layout="inline"
        changes={changes}
        blocked={Boolean(err)}
        onCancel={resetTimer}
        onSave={save}
        saving={saving}
        error={saveError}
      />
    </section>
  )
}
