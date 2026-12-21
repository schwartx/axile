/**
 * 账户设置中的执行算法工作区。
 *
 * 编辑主交易、清仓及时段算法和账户公共执行设置；只 PATCH 改动字段，保存与取消都不离开本页。
 */

import { updateAccount } from '@/features/account/updateAccount'
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react'
import { Info } from 'lucide-react'
import { Tooltip } from '@/components/ui/Tooltip'
import { ReplayRecordingStatus } from '@/features/replay/ReplayRecordingStatus'
import { replayRecordingPatch } from '@/features/replay/accountSetting'
import { getAccount } from '@/lib/api/accounts'
import { useRead } from '@/lib/hooks/useRead'
import { useToastStore } from '@/stores/ui'
import { notifyAccountSettingsSave } from '@/features/account/accountSettingsNavigation'
import { useBrokerDescriptor } from '@/stores/brokers'
import {
  writeAccountConfigSummary,
} from '@/features/account/configSummary'
import { algorithmTransitionSlot, readAlgorithmAccountPreview, writeAlgorithmAccountPreview } from '@/features/account/algorithmNameTransition'
import {
  algorithmRefOf,
  validateAlgorithmRef,
  type AlgorithmRef,
} from '@/features/setup/algorithms'
import { FuturesClosePolicyEditor } from '@/features/account/FuturesClosePolicyEditor'
import { defaultClosePolicy } from '@/features/account/futuresClosePolicy'
import { AlgorithmWorkbench } from '@/features/account/AlgorithmWorkbench'
import { AlgorithmScopePicker } from '@/features/account/AlgorithmScopePicker'
import { productAlgorithmDraft, productAlgorithmValue, productAlgorithmError, type ProductAlgorithmDraft } from '@/features/account/productAlgorithms'
import { withViewTransition } from '@/lib/viewTransition'
import { algorithmScheduleDraft, algorithmScheduleValue, algorithmScheduleErrors } from '@/features/account/algorithmSchedule'
import { ExecutionTimeoutInput } from '@/features/account/ExecutionTimeoutInput'
import { formatDuration } from '@/components/ui/duration'
import { executionTimeoutError } from '@/features/account/executionTimeout'
import {
  EditError,
  EditLoading,
  EditSaveBar,
  Toggle,
} from '@/features/account/editUi'
import type { Account } from '@/types/api'

function norm(v: unknown): string {
  return JSON.stringify(v ?? null)
}

function algoParamError(algo: AlgorithmRef | null): string | null {
  if (!algo) return null
  return validateAlgorithmRef(algo)
}

export function AccountAlgorithmSettings({ accountId, onSavingChange }: {
  accountId: number
  onSavingChange?: (saving: boolean) => void
}) {
  const accountPreview = readAlgorithmAccountPreview(accountId)
  const activeSlot = algorithmTransitionSlot(accountId)
  const alive = useRef(true)
  useEffect(() => { alive.current = true; return () => { alive.current = false } }, [])
  const toast = useToastStore((s) => s.toast)
  const account = useRead(useCallback((s: AbortSignal) => getAccount(accountId, s), [accountId]), {
    queryKey: `account:${accountId}`,
  })
  const [savedAccount, setSavedAccount] = useState<Account | null>(null)
  const acc = savedAccount ?? account.data ?? accountPreview
  const descriptor = useBrokerDescriptor(acc?.broker_type)

  useEffect(() => {
    if (acc && descriptor) {
      writeAccountConfigSummary(accountId, acc, {
        showShortLeverage: descriptor.ui.show_short_leverage,
      })
    }
  }, [acc, descriptor, accountId])
  const [ready, setReady] = useState(() => algorithmRefOf(accountPreview?.algorithm) !== null)
  const [trade, setTrade] = useState<AlgorithmRef | null>(() => algorithmRefOf(accountPreview?.algorithm))
  const [empty, setEmpty] = useState<AlgorithmRef | null>(() => algorithmRefOf(accountPreview?.empty_positions_algorithm))
  const [schedule, setSchedule] = useState(() => algorithmScheduleDraft(accountPreview?.algorithm_schedule ?? []))
  const [products, setProducts] = useState(() => productAlgorithmDraft(accountPreview?.product_algorithms))
  const [scope, setScope] = useState('')
  const [inputRevision, setInputRevision] = useState(0)
  const [closePolicy, setClosePolicy] = useState(accountPreview?.futures_close_policy ?? defaultClosePolicy())
  const [replayRecording, setReplayRecording] = useState(accountPreview?.replay_recording_enabled ?? false)
  const [clearSeconds, setClearSeconds] = useState(() => String(accountPreview?.clear_timeout ?? ''))
  const [executionTimeout, setExecutionTimeout] = useState(() => String(accountPreview?.execution_timeout ?? ''))
  const [saving, setSaving] = useState(false)
  useLayoutEffect(() => { onSavingChange?.(saving) }, [saving, onSavingChange])
  const [editorErrors, setEditorErrors] = useState<Record<string, string | null>>({})
  const setEditorError = useCallback((key: string, error: string | null) => {
    setEditorErrors(previous => previous[key] === error ? previous : { ...previous, [key]: error })
  }, [])
  const [saveError, setSaveError] = useState<Error | null>(null)

  /** 草稿重置为服务端当前设置；数据未就绪时返回 false（供首帧初始化门控）。 */
  const resetAlgorithms = useCallback(() => {
    if (!acc || !descriptor) return false
    setTrade(structuredClone(algorithmRefOf(acc.algorithm) ?? descriptor.defaults.trade_algorithm))
    setEmpty(structuredClone(algorithmRefOf(acc.empty_positions_algorithm)))
    setEditorErrors({})
    setSchedule(previous => algorithmScheduleDraft(acc.algorithm_schedule ?? [], previous))
    setProducts(previous => productAlgorithmDraft(acc.product_algorithms, previous))
    setScope('')
    setClosePolicy(acc.futures_close_policy ?? defaultClosePolicy())
    setReplayRecording(acc.replay_recording_enabled ?? false)
    setClearSeconds(String(acc.clear_timeout))
    setExecutionTimeout(String(acc.execution_timeout ?? ''))
    setSaveError(null)
    return true
  }, [acc, descriptor])

  useEffect(() => {
    if (!ready && resetAlgorithms()) setReady(true)
  }, [ready, resetAlgorithms])

  if (account.error && !acc)
    return <EditError error={account.error} onRetry={account.refresh} />

  const isReady = !(!ready || !acc || !trade || !descriptor)
  if (!isReady) return <EditLoading bare />

  const origTrade = algorithmRefOf(acc.algorithm) ?? descriptor.defaults.trade_algorithm
  const origEmpty = algorithmRefOf(acc.empty_positions_algorithm)

  const tradeChanged = norm(trade) !== norm(origTrade)
  const emptyChanged = norm(empty) !== norm(origEmpty)
  const scheduleValue = algorithmScheduleValue(schedule)
  const scheduleChanged = norm(scheduleValue) !== norm([...(acc.algorithm_schedule ?? [])].sort((a, b) => a.start.localeCompare(b.start)))
  const productsValue = productAlgorithmValue(products)
  const productsChanged = norm(productsValue) !== norm(productAlgorithmValue(productAlgorithmDraft(acc.product_algorithms)))
  const closeChanged = norm(closePolicy) !== norm(acc.futures_close_policy ?? defaultClosePolicy())
  const recordingPatch = replayRecordingPatch(replayRecording, acc.replay_recording_enabled)
  const recordingChanged = recordingPatch.replay_recording_enabled !== undefined
  const timeoutErr = executionTimeoutError(executionTimeout)
  const clearErr = executionTimeoutError(clearSeconds)
  const clearChanged = Number(clearSeconds) !== acc.clear_timeout
  const timeoutChanged = executionTimeout.trim() !== '' && Number(executionTimeout) !== acc.execution_timeout
  const dirty = tradeChanged || emptyChanged || scheduleChanged || productsChanged || closeChanged || recordingChanged || timeoutChanged || clearChanged

  const productEditorKeys = Object.entries(products).flatMap(([key, profile]) => [`product:${key}`, ...profile.schedule.map(rule => rule.key)])
  const err = timeoutErr ?? clearErr ?? ['trade', 'empty', ...schedule.map(rule => rule.key), ...productEditorKeys].map(key => editorErrors[key]).find(Boolean)
    ?? algorithmScheduleErrors(schedule).find(Boolean) ?? algoParamError(trade) ?? algoParamError(empty)
    ?? productAlgorithmError(products)
  const changes: string[] = []
  if (recordingChanged) changes.push(`执行回放录制：${replayRecording ? '开启' : '关闭'}`)
  if (timeoutChanged) changes.push(timeoutErr ? '执行超时有误' : `执行超时 ${formatDuration(acc.execution_timeout)} → ${formatDuration(Number(executionTimeout))}`)
  if (clearChanged) changes.push(clearErr ? '清仓超时有误' : '清仓超时 ' + formatDuration(acc.clear_timeout) + ' → ' + formatDuration(Number(clearSeconds)))
  if (closeChanged) changes.push('平仓规则已改')
  if (tradeChanged) changes.push('主交易算法已改')
  if (emptyChanged) changes.push(empty ? '清仓算法已改' : '清仓算法已清除')
  if (scheduleChanged) changes.push('交易时段已改')
  if (productsChanged) changes.push('品种算法已改')

  const save = async () => {
    if (err) return toast(err)
    if (!dirty) return toast('没有改动')
    const patch: Partial<Account> = { ...recordingPatch }
    if (clearChanged) patch.clear_timeout = Number(clearSeconds)
    if (timeoutChanged) patch.execution_timeout = Number(executionTimeout)
    if (tradeChanged) patch.algorithm = trade as unknown as Record<string, unknown>
    if (scheduleChanged) patch.algorithm_schedule = scheduleValue
    if (productsChanged) patch.product_algorithms = productsValue
    if (emptyChanged) {
      patch.empty_positions_algorithm = empty
        ? (empty as unknown as Record<string, unknown>)
        : null
    }
    if (closeChanged) patch.futures_close_policy = closePolicy
    if (saving) return
    setSaving(true)
    setSaveError(null)
    try {
      const updated = await updateAccount(accountId, patch)
      if (!updated) return
      notifyAccountSettingsSave(accountId, updated)
      if (!alive.current) return
      setSavedAccount(updated)
      writeAlgorithmAccountPreview(accountId, updated)
      setTrade(algorithmRefOf(updated.algorithm) ?? descriptor.defaults.trade_algorithm)
      setEmpty(algorithmRefOf(updated.empty_positions_algorithm))
      setSchedule(previous => algorithmScheduleDraft(updated.algorithm_schedule ?? [], previous))
      setProducts(previous => productAlgorithmDraft(updated.product_algorithms, previous))
      setScope(previous => previous in (updated.product_algorithms ?? {}) ? previous : '')
      setEditorErrors({})
      setClosePolicy(updated.futures_close_policy ?? defaultClosePolicy())
      setReplayRecording(updated.replay_recording_enabled ?? false)
      setClearSeconds(String(updated.clear_timeout))
      setExecutionTimeout(String(updated.execution_timeout ?? ''))
      // 保存响应直接写摘要缓存：返回详情时 hero「算法」值首帧即新值，FLIP 落地同文。
      writeAccountConfigSummary(accountId, updated, {
        showShortLeverage: descriptor.ui.show_short_leverage,
      })
      toast(tradeChanged || emptyChanged || closeChanged || scheduleChanged || timeoutChanged || clearChanged || productsChanged
        ? '已保存，下次执行生效。'
        : '录制设置已保存，实际状态请看录制开关旁的提示。')
    } catch (e) {
      if (alive.current) {
        setSaveError(e instanceof Error ? e : new Error(String(e)))
      }
    } finally {
      if (alive.current) setSaving(false)
    }
  }

  const updateProduct = (key: string, patch: Partial<ProductAlgorithmDraft>) => {
    setSaveError(null)
    setProducts(previous => ({ ...previous, [key]: { ...previous[key], ...patch } }))
  }
  const saveBar = <EditSaveBar layout="inline" saveLabel="保存全部" changes={changes} blocked={Boolean(err)}
    onCancel={() => { if (!saving) { resetAlgorithms(); setInputRevision(previous => previous + 1) } }} onSave={() => void save()}
    saving={saving} error={saveError} />

  return (
    <div className="@container/algorithm h-full"><section aria-label="执行算法设置" className="grid h-full min-h-0 min-w-0 grid-rows-[auto_minmax(0,1fr)_auto] gap-y-2 @min-[46rem]/algorithm:grid-cols-[minmax(0,3fr)_minmax(280px,2fr)] @min-[46rem]/algorithm:grid-rows-[auto_auto_auto_minmax(0,1fr)_auto] @min-[46rem]/algorithm:gap-x-5 @min-[46rem]/algorithm:gap-y-0">
      <div className="min-w-0 @min-[46rem]/algorithm:contents">
        <div className="min-w-0 @min-[46rem]/algorithm:col-start-2 @min-[46rem]/algorithm:row-start-1">
          <fieldset aria-label="通用" disabled={saving} className="flex flex-wrap items-start justify-between gap-x-3 gap-y-2 border-b border-line py-2">
            <span className="inline-flex min-h-8 items-center text-sm font-semibold">通用</span>
            <div className="grid gap-y-1">
              {([
                ['execution', '执行超时', executionTimeout, setExecutionTimeout, timeoutErr],
                ['clear', '清仓超时', clearSeconds, setClearSeconds, clearErr],
              ] as const).map(([key, label, value, setValue, error]) => {
                const id = 'algorithm-' + key + '-timeout'
                return <div key={key} data-setting={label} role="group" aria-label={label} className="flex min-h-8 flex-wrap items-center gap-x-2">
                  <label htmlFor={id} className="shrink-0 text-xs text-ink-2">{label}</label>
                  <ExecutionTimeoutInput size="sm" id={id} label={label} describedBy={error ? id + '-help' : undefined}
                    value={value} invalid={Boolean(error)} onChange={next => { setSaveError(null); setValue(next) }} />
                  {error && <p id={id + '-help'} role="alert" className="w-full text-xs text-warn">{error}</p>}
                </div>
              })}
            </div>
            <div data-setting="回放录制" role="group" aria-label="执行回放录制" className="grid min-h-8 grid-cols-[auto_auto_auto] items-center gap-x-1.5">
              <span className="text-xs text-ink-2">回放录制</span>
              <Toggle on={replayRecording} onClick={() => { setSaveError(null); setReplayRecording(!replayRecording) }} ariaLabel="记录执行回放" />
              <Tooltip arrow content="记录行情、委托和成交，保存后对后续执行生效。">
                <button type="button" aria-label="执行回放录制说明" className="inline-flex size-6 items-center justify-center rounded-chip text-ink-3 hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent">
                  <Info size={14} aria-hidden />
                </button>
              </Tooltip>
              <ReplayRecordingStatus accountId={accountId} />
            </div>
            {descriptor.futures_close && <div className="flex min-h-8 items-center gap-2">
              <span className="shrink-0 text-xs text-ink-2">平仓规则</span>
              <FuturesClosePolicyEditor compact value={closePolicy} capability={descriptor.futures_close}
                onChange={value => { setSaveError(null); setClosePolicy(value) }} />
            </div>}
          </fieldset>
        </div>
        <fieldset data-setting="调仓算法范围" disabled={saving} className="min-w-0 @min-[46rem]/algorithm:col-start-2 @min-[46rem]/algorithm:row-start-3 @min-[46rem]/algorithm:mb-2">
          <AlgorithmScopePicker key={inputRevision} broker_type={acc.broker_type} capability={descriptor.algorithm_scope} products={Object.keys(products)} value={scope}
            onChange={value => withViewTransition(() => setScope(value), 'algorithm-config')}
            onAdd={key => {
              setProducts(previous => ({ ...previous, [key]: {
                algorithm: structuredClone(trade), schedule: algorithmScheduleDraft(scheduleValue),
              } }))
              setScope(key); setSaveError(null)
            }} />
        </fieldset>
      </div>

      <fieldset disabled={saving} className="min-h-0 min-w-0 overflow-hidden @min-[46rem]/algorithm:contents" inert={saving}>
        <div className="h-full min-h-0 @min-[46rem]/algorithm:contents">
          <div className={scope === '' ? 'h-full @min-[46rem]/algorithm:contents' : 'hidden'} inert={scope !== ''}>
            <AlgorithmWorkbench
              broker_type={acc.broker_type} trade={trade} empty={empty} schedule={schedule} showEmpty
              initialSlot={activeSlot}
              onTradeChange={value => { setSaveError(null); setTrade(value) }}
              onEmptyChange={value => { setSaveError(null); setEmpty(value) }}
              onScheduleChange={value => { setSaveError(null); setSchedule(value) }}
              errors={editorErrors} onValidationError={setEditorError} saveBar={null} footer={null} />
          </div>
          {Object.entries(products).map(([key, profile]) => <div key={key} className={scope === key ? 'h-full @min-[46rem]/algorithm:contents' : 'hidden'} inert={scope !== key}>
            <AlgorithmWorkbench broker_type={acc.broker_type} trade={profile.algorithm} empty={null} schedule={profile.schedule}
              showEmpty={false} product={key}
              onRestoreDefault={() => withViewTransition(() => {
                setProducts(previous => Object.fromEntries(Object.entries(previous).filter(([name]) => name !== key)))
                setScope(''); setSaveError(null)
              }, 'algorithm-config', () => {
                document.querySelector<HTMLButtonElement>('[aria-label="调仓算法范围"] button[aria-pressed="true"]')?.focus({ preventScroll: true })
              })}
              onTradeChange={algorithm => updateProduct(key, { algorithm })} onEmptyChange={() => {}}
              onScheduleChange={value => updateProduct(key, { schedule: value })}
              errors={{ ...editorErrors, trade: editorErrors[`product:${key}`] }}
              onValidationError={(field, error) => setEditorError(field === 'trade' ? `product:${key}` : field, error)}
              footer={null} saveBar={null} />
          </div>)}
        </div>
      </fieldset>
      <div className="pb-3 @min-[46rem]/algorithm:col-start-2 @min-[46rem]/algorithm:row-start-5" aria-label="保存全部算法设置">{saveBar}</div>
    </section></div>
  )
}
