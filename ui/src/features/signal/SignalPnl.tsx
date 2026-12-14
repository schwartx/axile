import { formatBeijingTimestamp } from '@/lib/scheduleTime'
import type { SignalDailyPnl } from '@/types/api'

const signedAmount = new Intl.NumberFormat('zh-CN', {
  signDisplay: 'exceptZero', minimumFractionDigits: 2, maximumFractionDigits: 2,
})

export function SignalPnl({ pnl, currency }: { currency?: string | null; pnl: SignalDailyPnl | null | undefined }) {
  if (!pnl) return <span className="text-ink-3">日盈亏 —</span>
  if ('unavailable_reason' in pnl) return <span className="text-ink-3">日盈亏 —（出入金未计入信号账本）</span>
  const { amount, daily_return: dailyReturn, baseline_at: at, basis } = pnl
  return <span className="whitespace-nowrap">
    <span className="mr-1.5 text-ink-3">{basis === 'opening' ? '开户日盈亏' : '较前一估值日'}</span>
    <span className={`num ${amount > 0 ? 'text-up' : amount < 0 ? 'text-down' : 'text-ink-2'}`}
      title={`基准估值于 ${formatBeijingTimestamp(at)}`}>
      {signedAmount.format(amount)} {currency || '¥'}
      {dailyReturn != null && `（${signedAmount.format(dailyReturn * 100)}%）`}
    </span>
  </span>
}
