import { useMatch } from 'react-router'
import { useDomainStore } from '@/stores/domain'
import { SIGNAL_CHANNEL } from '@/features/signal/signalData'

const overview = { value: '', label: '账户概览' }
const tradingPages = [overview, { value: 'executions', label: '执行记录' }, { value: 'history', label: '实盘绩效' }]
const signalPages = [overview, { value: 'signals', label: '信号记录' }]

function accountPages(channel: string) {
  return channel === SIGNAL_CHANNEL ? signalPages : tradingPages
}

/** 仅接管有对应侧栏入口的账户页面，深层详情继续使用原来的返回路径。 */
export function useAccountNavigation() {
  const match = useMatch('/accounts/:id/:section?')
  const accounts = useDomainStore(s => s.accounts)
  if (!match || !accounts) return null
  const account = accounts.find(item => item.account_id === Number(match.params.id))
  if (!account) return null
  const pages = accountPages(account.trade_channel)
  const current = pages.find(page => page.value === (match.params.section ?? ''))
  return current && { account, pages, current }
}
