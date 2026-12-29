import { useErrorPresentation } from '@/lib/errorPresentation'
import { shortErrorReason } from '@/lib/errorInfo'
import { useConnectionOperation } from '@/stores/connectionOperations'

/** 操作记录保留原始错误，提示只展示尚未恢复且由本地承接的失败。 */
export function useConnectionFeedback(accountId: number) {
  const operation = useConnectionOperation(accountId)
  const failure = operation.feedback === 'recovered' ? null : operation.error
  const { local } = useErrorPresentation(failure, { intent: 'mutation', networkFeedback: 'global-only' })
  const error = local ? failure : null
  // 标识直接说明本次失败原因；全文交给 OverflowText，不在数据层截断。
  const reason = error ? shortErrorReason(error, Infinity) : ''
  const fallback = operation.action === 'disconnect' ? '断开失败' : '连接失败'
  const label = error ? (reason && reason !== '未知错误' ? reason : fallback) : null
  return { error, label }
}
