import { useMatch } from 'react-router'
import { useDomainStore } from '@/stores/domain'
import { SIGNAL_BROKER } from '@/features/signal/signalData'

const overview = { value: '', label: '账户概览' }
const notification = { value: 'edit/notification', label: '通知函数' }
export const signalFunctions = {
  quotes: { value: 'edit/quotes/function', label: '行情函数', section: 'quotes', docs: '/docs/signal-quotes' },
} as const
const tradingPages = [overview, { value: 'executions', label: '执行记录' }, { value: 'history', label: '实盘绩效' }]
const signalPages = [...tradingPages, { value: 'signals', label: '信号记录' }]

function accountPages(broker_type: string) {
  return broker_type === SIGNAL_BROKER ? signalPages : tradingPages
}

/** 仅接管有对应侧栏入口的账户页面，深层详情继续使用原来的返回路径。 */
export function useAccountNavigation() {
  const match = useMatch('/accounts/:id/*')
  const accounts = useDomainStore(s => s.accounts)
  if (!match || !accounts) return null
  const account = accounts.find(item => item.account_id === Number(match.params.id))
  if (!account) return null
  const section = match.params['*']?.replace(/\/$/, '') ?? ''
  const editor = account.broker_type === SIGNAL_BROKER
    ? Object.values(signalFunctions).find(page => page.value === section) : undefined
  if (editor) return { account, pages: [], current: editor, editor }
  const pages = section === notification.value
    ? [overview, notification]
    : accountPages(account.broker_type)
  const current = pages.find(page => page.value === section)
  return current && { account, pages, current, editor }
}
