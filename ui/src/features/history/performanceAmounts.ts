import type { AccountPerformance, PerformancePoint } from '@/types/api'
import { pointTime } from '@/features/history/chartModel'
import { amount, shanghaiTime } from '@/features/history/costs'

export type PerformanceUnit = 'rate' | 'amount'
export const performanceUnits: { value: PerformanceUnit; label: string }[] = [
  { value: 'rate', label: '收益率' }, { value: 'amount', label: '金额' },
]

export function signedAmount(value: number | null | undefined) {
  return value == null ? '—' : (value > 0 ? '+' : '') + amount(value)
}

// 仅供绘图和读数，沿用原序列的键。回测金额使用各自连续模拟账本的区间期初权益。
export function amountPoints({ points, cash_flow_adjustment, simulation_opening }: AccountPerformance): PerformancePoint[] {
  const base = points[0]?.account_equity
  const [sizedBase, targetBase] = simulation_opening ?? [base, base]
  const flows = cash_flow_adjustment?.flows ?? []
  let next = 0, net = 0
  return points.map((point, i) => {
    const time = pointTime(point)
    const previous = points[i - 1]
    let dailyFlow = 0
    while (next < flows.length && shanghaiTime(flows[next].occurred_at) <= time) {
      dailyFlow += flows[next++].amount
    }
    net += dailyFlow
    const equity = point.account_equity
    const account = equity == null || base == null ? null : equity - base - net
    const portfolio = (rate: number | null | undefined, capital = sizedBase) => capital == null || rate == null ? null : capital * rate
    const daily = (rate: number | null | undefined, prior: number | null | undefined, capital = sizedBase) =>
      rate == null || capital == null ? null : capital * (1 + (prior ?? 0)) * rate
    return {
      ...point, account_return: account,
      account_daily_return: equity == null || previous?.account_equity == null ? null : equity - previous.account_equity - dailyFlow,
      portfolio_return: portfolio(point.portfolio_return),
      target_portfolio_return: portfolio(point.target_portfolio_return, targetBase),
      portfolio_daily_return: daily(point.portfolio_daily_return, previous?.portfolio_return),
      target_portfolio_daily_return: daily(point.target_portfolio_daily_return, previous?.target_portfolio_return, targetBase),
      difference: account == null || point.portfolio_return == null || sizedBase == null ? null : sizedBase * point.portfolio_return - account,
    }
  })
}
