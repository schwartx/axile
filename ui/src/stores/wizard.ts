import { useLayoutEffect, useRef } from 'react'
import { useLocation } from 'react-router'
import { createAccount } from '@/lib/api/accounts'
import { useToastStore } from '@/stores/ui'
import { defaultClosePolicy } from '@/features/account/futuresClosePolicy'
import type { FuturesClosePolicy } from '@/types/api'
import { create } from 'zustand'
import { defaultExecutionTimeoutForBroker } from '@/features/account/executionTimeout'
import type { AlgorithmRef } from '@/features/setup/algorithms'
import { getBrokerDescriptor } from '@/stores/brokers'
import type { BrokerType } from '@/types/api'
import {
  defaultTimerEditorState,
  type MarketSchedule,
  type GMSessions,
  type ScheduleRule,
  type TimerTab,
} from '@/features/setup/cron'

/** 账户流草稿。 */
export interface AccountDraft {
  decisionMode: 'portfolio' | 'strategy'
  name: string
  broker_type: BrokerType
  /** 连接表单（交易接口特定字段）。 */
  config: Record<string, unknown>
  portfolioId: number | null
  /** 主交易算法引用（`{method, params}`）；由「怎么交易」步的算法编辑器产出。 */
  algorithm: AlgorithmRef
  futuresClosePolicy: FuturesClosePolicy
  longLeverage: string
  shortLeverage: string
  executionTimeout: string
  clearTimeout: string
  autoOn: boolean
  /** 快捷 tab 选中的预设 id（可多选，高级组合后较少使用）。 */
  presetIds: string[]
  gm_sessions?: GMSessions | null
  /** 是否把交易接口声明的夜盘时点并入快捷节奏。 */
  nightOn: boolean
  supN: number
  supM: number
  rawCron: string
  /** 定时 UI：快捷 | 高级 | 自定义。 */
  timerTab: TimerTab
  /** 高级：时间规则；length≥2 时显示右栏组合列表。 */
  scheduleRules: ScheduleRule[]
  /** 高级当前编辑的规则 id。 */
  selectedRuleId: string
}

interface WizardState {
  acct: AccountDraft
  creating: boolean
  createError: Error | null
  setAcct: (patch: Partial<AccountDraft>) => void
  resetAcct: () => void
}

/** 返回交易接口对应的账户杠杆默认值。 */
export function defaultLeveragesForBroker(broker_type: BrokerType) {
  const defaults = getBrokerDescriptor(broker_type)?.defaults
  return {
    longLeverage: String(defaults?.long_leverage ?? 1),
    shortLeverage: String(defaults?.short_leverage ?? 1),
  }
}

export function initialTimerForSchedule(schedule: MarketSchedule) {
  return {
    ...defaultTimerEditorState(schedule),
    autoOn: true,
    gm_sessions: null,
    supN: 2,
  }
}

const initialAcct: AccountDraft = {
  decisionMode: 'portfolio',
  name: '',
  broker_type: '',
  config: {},
  portfolioId: null,
  algorithm: { method: '', params: {} },
  futuresClosePolicy: defaultClosePolicy(),
  ...defaultLeveragesForBroker(''),
  executionTimeout: defaultExecutionTimeoutForBroker(''),
  clearTimeout: '',
  autoOn: true,
  presetIds: [],
  nightOn: false,
  supN: 2,
  supM: 1,
  rawCron: '',
  timerTab: 'quick',
  scheduleRules: [],
  selectedRuleId: '',
}

/** 建号向导的跨步骤草稿。组合新建不走向导：列表页弹层创建后直接进编辑器。 */
export const useWizardStore = create<WizardState>((set) => ({
  acct: { ...initialAcct },
  creating: false,
  createError: null,
  setAcct: (patch) => set((s) => ({ acct: { ...s.acct, ...patch }, createError: null })),
  resetAcct: () => set({ acct: { ...initialAcct }, createError: null }),
}))

export function useWizardCreation() {
  const creating = useWizardStore(state => state.creating)
  const { key } = useLocation()
  const owner = useRef(false)
  useLayoutEffect(() => () => { owner.current = false }, [key])

  const submitAccount = async (payload: Parameters<typeof createAccount>[0]) => {
    if (useWizardStore.getState().creating) return
    useWizardStore.setState({ creating: true })
    owner.current = true
    try {
      const account = await createAccount(payload)
      if (owner.current) return account
      useToastStore.getState().toast(`账户「${account.name}」已创建`)
    } catch (error) {
      if (owner.current) throw error
      useToastStore.getState().toast('上次创建账户未确认成功，请检查账户列表')
    } finally {
      useWizardStore.setState({ creating: false })
    }
  }
  return { creating, submitAccount }
}
