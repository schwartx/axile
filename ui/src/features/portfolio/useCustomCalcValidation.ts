import { errorOperation } from '@/lib/api/operation'
import { useCallback, useState, useSyncExternalStore } from 'react'
import { usePythonRun } from '@/components/ui/pythonWorkbenchState'
import type { PythonValidationState } from '@/components/ui/PythonFunctionEditor'
import { clearTrialCache, validateCustomCalc } from '@/lib/api/portfolios'
import { useBrokerCatalogStore } from '@/stores/brokers'
import { useDomainStore } from '@/stores/domain'
import { useSimulationAccounts } from '@/stores/simulationAccounts'
import { useAccountConnection } from '@/stores/liveConnection'
import { useConnectionOperation } from '@/stores/connectionOperations'
import type { AccountOverview, BrokerCapability, SimulationAccount, TrialLeverageOverrides, ValidateCustomCalcResult } from '@/types/api'

function subscribeCache(update: () => void) {
  window.addEventListener('storage', update)
  window.addEventListener('axile-trial-cache', update)
  return () => {
    window.removeEventListener('storage', update)
    window.removeEventListener('axile-trial-cache', update)
  }
}

function newCacheToken() {
  return crypto.randomUUID().replaceAll('-', '')
}

type TrialResult = ValidateCustomCalcResult & { cacheToken?: string; trialAccountId?: number | null }

export interface CustomCalcValidation {
  cacheEnabled: boolean
  toggleCache: () => void
  refreshCache: () => void
  refreshingCache: boolean
  cacheStatus: string
  validating: boolean
  /** 原始校验结果（含 target 权重），供结果区渲染。 */
  result: TrialResult | null
  /** 编辑器直接消费的状态视图（定位错误行和本次操作）。 */
  editorResult: PythonValidationState | null
  /** 代码在最后一次试跑后又改过：结果保留展示但整体降级，不冒充新结论。 */
  stale: boolean
  accountId: number | null
  setAccountId: (id: number | null) => void
  accounts: AccountOverview[]
  simulationBrokers: BrokerCapability[]
  simulationBroker: BrokerCapability | undefined
  simulationAccount: SimulationAccount | null
  setSimulationBroker: (broker_type: string) => void
  blockedReason: string | null
  leverageEditing: boolean
  setLeverageDraft: (accountId: number | null, overrides: TrialLeverageOverrides | null, invalid: boolean) => void
  canRun: boolean
  run: (execute?: (code: string) => Promise<ValidateCustomCalcResult>) => Promise<ValidateCustomCalcResult | null>
}

/**
 * 「试跑目标计算函数」状态机：代码 + 试跑上下文 → 校验结果。
 * 改代码不清空旧结果，仅降级 stale（清空收放会让打字中的代码跳）。
 * 工作台编辑页与初始化向导（console 布局）共用这一份逻辑。
 */
export function useCustomCalcValidation(
  code: string,
  market: string | null | undefined,
  portfolioId?: number,
  preferredAccountId?: number | null,
): CustomCalcValidation {
  const [selection, setSelection] = useState<{ portfolioId: number | undefined; accountId: number | null; simulationBroker?: string } | null>(null)
  const [leverageDrafts, setLeverageDrafts] = useState<Record<string, { overrides: TrialLeverageOverrides | null; invalid: boolean }>>({})
  const setLeverageDraft = useCallback((id: number | null, overrides: TrialLeverageOverrides | null, invalid: boolean) => {
    setLeverageDrafts((previous) => ({ ...previous, [id ?? 'sample']: { overrides, invalid } }))
  }, [])
  const accounts = useDomainStore((state) => state.accounts)
  const brokers = useBrokerCatalogStore((state) => state.brokers)
  const matchingAccounts = (accounts ?? []).filter(
    (account) => account.market === market,
  )
  const boundAccount = portfolioId === undefined ? undefined
    : matchingAccounts.find((account) => account.portfolio_id === portfolioId)
  const currentSelection = selection?.portfolioId === portfolioId ? selection : null
  const selected = currentSelection
    ? matchingAccounts.find((account) => account.account_id === currentSelection.accountId)
    : matchingAccounts.find((account) => account.account_id === preferredAccountId) ?? boundAccount ?? matchingAccounts[0]
  const contextAccountId = selected?.account_id ?? null
  const simulationBrokers = (brokers ?? []).filter((broker) => broker.simulation_account
    && market != null && broker.market?.id === market)
  const simulationBroker = simulationBrokers.find((broker) => broker.broker_type === currentSelection?.simulationBroker) ?? simulationBrokers[0]
  const savedSimulations = useSimulationAccounts((state) => state.accounts)
  const simulationAccount = simulationBroker
    ? savedSimulations[simulationBroker.broker_type] ?? simulationBroker.simulation_account ?? null : null
  const broker = selected ? brokers?.find((item) => item.broker_type === selected.broker_type) : undefined
  const leverageDraft = leverageDrafts[contextAccountId ?? 'sample']
  const overrides = leverageDraft?.overrides ?? null
  const connection = useAccountConnection(contextAccountId ?? -1)
  const operation = useConnectionOperation(contextAccountId ?? -1)
  const blockedReason = leverageDraft?.invalid ? '杠杆参数有误，请先修正'
    : accounts === null && !currentSelection ? '正在加载试跑账户，请稍候'
    : contextAccountId === null ? simulationAccount ? null : '正在加载交易接口模拟账户，请稍候'
      : broker?.supports_trading === false || broker?.independent_market_data ? null
        : operation.pending !== null || connection.status === 'connecting' || connection.status === 'recovering' ? '账户连接操作中，请稍候'
          : connection.status === 'ready' ? null
            : connection.status === 'unknown' ? '正在确认账户连接状态'
              : '请先连接账户，确认就绪后再试跑'
  // 每个组合单独记住开关。换一枚随机标识即可彻底隔离旧响应，浏览器不保存响应内容。
  const storageKey = 'axile.trialCache.' + portfolioId
  const token = useSyncExternalStore(subscribeCache, () => portfolioId == null ? undefined
    : localStorage.getItem(storageKey) ?? undefined)
  const changeCache = (enable: boolean) => {
    const next = enable ? newCacheToken() : undefined
    if (next) localStorage.setItem(storageKey, next)
    else localStorage.removeItem(storageKey)
    window.dispatchEvent(new Event('axile-trial-cache'))
    // 旧标识已失效。网络中断时服务端仍会按有效期自动回收。
    if (token) void clearTrialCache(token).catch(() => {})
    return next
  }
  const execute = async (draft: string, cacheToken = token) => {
    const context = contextAccountId === null
      ? { account_id: null, simulation_broker: simulationBroker?.broker_type, simulation_account: simulationAccount }
      : { account_id: contextAccountId, leverage_overrides: overrides }
    const value = await validateCustomCalc({ ...context, custom_calc_py_code: draft, trial_cache: cacheToken })
    return { ...value, trialAccountId: contextAccountId, cacheToken }
  }
  const trial = usePythonRun<TrialResult>({
    code, contextKey: JSON.stringify(contextAccountId === null ? [simulationBroker?.broker_type, simulationAccount] : [contextAccountId,
      overrides?.long_leverage ?? selected?.long_leverage ?? broker?.defaults.long_leverage ?? 1,
      overrides?.short_leverage ?? selected?.short_leverage ?? broker?.defaults.short_leverage ?? 1]),
    enabled: blockedReason === null,
    execute,
    failed: (error) => {
      const message = error instanceof Error ? error.message : String(error)
      return { valid: false, target: null, error: message, operation: errorOperation(error), error_line: null,
        error_offset: null, error_type: null }
    },
    toEditorResult: (result) => ({ valid: result.valid, businessError: result.business_error, errorLine: result.error_line,
      errorType: result.error_type, errorMessage: result.error, operation: result.operation, output: result.output }),
  })
  const { running: validating, result, editorResult, stale, run } = trial

  const [refreshingCache, setRefreshingCache] = useState(false)
  const info = token && result?.cacheToken === token && result.trialAccountId === contextAccountId ? result.http_cache : null
  const at = info?.hit ?? info?.saved
  const label = info?.hit ? (info.saved ? '部分使用缓存' : '使用缓存') : '已获取新数据'
  const cacheStatus = at ? label + ' · ' + new Date(Number(at)).toLocaleTimeString('zh-CN', { hour12: false })
    : info ? '本次未缓存请求' : ''
  return {
    cacheEnabled: !!token,
    toggleCache: () => changeCache(!token),
    refreshingCache,
    refreshCache: () => {
      setRefreshingCache(true)
      void run(draft => execute(draft, changeCache(true))).finally(() => setRefreshingCache(false))
    },
    cacheStatus,
    validating,
    result,
    editorResult,
    stale,
    accountId: contextAccountId,
    setAccountId: (accountId) => setSelection({ portfolioId, accountId }),
    accounts: matchingAccounts,
    simulationBrokers,
    simulationBroker,
    simulationAccount,
    setSimulationBroker: (simulationBroker) => setSelection({ portfolioId, accountId: null, simulationBroker }),
    blockedReason,
    leverageEditing: !!(overrides || leverageDraft?.invalid),
    setLeverageDraft,
    canRun: trial.canRun,
    run,
  }
}
