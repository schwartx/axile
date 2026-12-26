import { formatObservedAt } from '@/lib/scheduleTime'
import type { AccountConnection, AccountConnectionDetail } from '@/types/api'

const text = (value: unknown): string => typeof value === 'string' ? value.trim() : ''
export function connectionLabel(connection?: AccountConnection): string {
  const labels = { uninitialized: '未连接', unknown: '状态待确认', ready: '已连接', unavailable: '连接异常', connecting: '连接中…', recovering: '恢复中…', disconnected: '已断开' }
  if (connection?.status === 'unavailable') return text(connection.label) || labels.unavailable
  return connection ? labels[connection.status] ?? labels.unknown : labels.uninitialized
}

export function connectionProblem(detail: AccountConnectionDetail) {
  const failed = detail.status === 'unavailable'
  const label = connectionLabel(detail)
  const title = failed ? text(detail.label) || '账户会话暂不可用' : label
  const summaries = {
    ready: '账户会话已准备并完成核对。最近一次访问成功不保证后续请求一定成功。',
    disconnected: '柜台已断开。可手动连接，下次调仓时也会自动连接。',
    connecting: '账户正在准备会话，完成后会核对资产和未完成委托。',
    recovering: '账户正在恢复会话，完成核对后才会重新标记为就绪。',
    unknown: '当前会话状态待确认；上次成功的访问记录不能证明当前通道可用。',
    uninitialized: '当前服务尚未建立该账户会话，可按需连接。',
    unavailable: '账户会话暂不可用，请检查连接设置后重试。',
  }
  const summary = failed ? detail.message || summaries.unavailable : summaries[detail.status] ?? summaries.unknown
  const at = (value?: string | null) => value ? formatObservedAt(value, Date.now(), 'second') : '尚无记录'
  const facts = [
    { label: '工作进程', value: detail.worker_alive == null ? '待确认' : detail.worker_alive ? '运行中' : '未运行' },
    { label: '状态更新', value: at(detail.observed_at) },
    { label: '最近访问成功', value: at(detail.last_success_at) },
  ]
  if (detail.retry_after_seconds) facts.push({ label: '恢复冷却', value: `${detail.retry_after_seconds} 秒后可尝试恢复` })
  const displayFacts = facts.filter(field => field.label !== '状态更新' || detail.observed_at)
  return { title, summary, facts: displayFacts }
}
