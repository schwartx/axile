import { useOutletContext } from 'react-router'
import { executionTimeoutError } from '@/features/account/executionTimeout'
import { leverageError } from '@/features/account/leverage'
import { validateAlgorithmRef } from '@/features/setup/algorithms'
import { connectionErrors } from '@/features/setup/brokerAccountFields'
import { timerEditorError, timerStateToCronExpr } from '@/features/setup/cron'
import { SIGNAL_BROKER } from '@/features/signal/signalData'
import type { AccountDraft } from '@/stores/wizard'
import type { BrokerCapability, PortfolioLite } from '@/types/api'

/** 普通账户的步骤顺序与 ACCT_STEPS 一致。只检查草稿，不发起连接或预览请求。 */
export function validateAccountDraft(
  acct: AccountDraft, broker: BrokerCapability | undefined, portfolios: PortfolioLite[] | null,
  algorithmError: string | null,
) {
  const market = broker?.market
  const connection = connectionErrors(broker?.account_form.fields ?? [], acct.name, acct.config)
  const strategy = acct.decisionMode === 'strategy'
  const portfolioMissing = !strategy && acct.portfolioId != null && !portfolios?.some(p => p.id === acct.portfolioId && p.market === market?.id)
  const trade = {
    timeoutErr: executionTimeoutError(acct.executionTimeout),
    clearErr: executionTimeoutError(acct.clearTimeout),
    longLeverageErr: leverageError(acct.longLeverage, broker?.leverage),
    shortLeverageErr: broker?.ui.show_short_leverage === false ? null : leverageError(acct.shortLeverage, broker?.leverage),
    algorithmError: algorithmError ?? validateAlgorithmRef(acct.algorithm),
  }
  const cronExpr = market && !strategy ? timerStateToCronExpr(market.schedule, acct) : ''
  const blocked = {
    broker: !broker?.available || !market || broker.supports_trading === false || broker.broker_type === SIGNAL_BROKER,
    connect: Object.keys(connection).length > 0,
    portfolio: portfolioMissing,
    trade: !strategy && Object.values(trade).some(Boolean),
    timer: !strategy && (!market || Boolean(timerEditorError(acct, market.schedule)) || (acct.autoOn && !cronExpr)),
  }
  return { connection, trade, cronExpr, blocked, firstInvalid: Object.values(blocked).indexOf(true) }
}

type AccountValidation = ReturnType<typeof validateAccountDraft> & {
  setAlgorithmError: (error: string | null) => void
}

export function useAccountValidation() {
  return useOutletContext<AccountValidation>()
}
