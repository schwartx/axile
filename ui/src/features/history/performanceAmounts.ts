import type { AccountPerformance, PerformancePoint } from '@/types/api'
import { copyObservation, pointTime } from '@/features/history/chartModel'
import { amount, shanghaiTime } from '@/features/history/costs'

export type PerformanceUnit = 'rate' | 'amount'
export const performanceUnits: { value: PerformanceUnit; label: string }[] = [
  { value: 'rate', label: '收益率' }, { value: 'amount', label: '金额' },
]

export function signedAmount(value: number | null | undefined) {
  return value == null ? '—' : (value > 0 ? '+' : '') + amount(value)
}

// 仅供绘图和读数，沿用原序列的键。回测以同一笔期初权益折算，不跟随实盘出入金。
export function amountPoints({ points, cash_flow_adjustment }: AccountPerformance): PerformancePoint[] {
  const base = points[0]?.account_equity
  const flows = cash_flow_adjustment?.flows ?? []
  const flowTimes = flows.map(flow => shanghaiTime(flow.occurred_at))
  let next = 0, net = 0
  return points.map((point, i) => {
    const time = pointTime(point)
    const previous = points[i - 1]
    let dailyFlow = 0
    while (next < flows.length && flowTimes[next] <= time) {
      dailyFlow += flows[next++].amount
    }
    net += dailyFlow
    const equity = point.account_equity
    const account = equity == null || base == null ? null : equity - base - net
    const portfolio = (rate: number | null | undefined) => base == null || rate == null ? null : base * rate
    const daily = (rate: number | null | undefined, prior: number | null | undefined) =>
      rate == null || base == null ? null : base * (1 + (prior ?? 0)) * rate
    return Object.assign(copyObservation(point), {
      account_return: account,
      account_daily_return: equity == null || previous?.account_equity == null ? null : equity - previous.account_equity - dailyFlow,
      portfolio_return: portfolio(point.portfolio_return),
      target_portfolio_return: portfolio(point.target_portfolio_return),
      portfolio_daily_return: daily(point.portfolio_daily_return, previous?.portfolio_return),
      target_portfolio_daily_return: daily(point.target_portfolio_daily_return, previous?.target_portfolio_return),
      difference: account == null || point.portfolio_return == null || base == null ? null : base * point.portfolio_return - account,
    })
  })
}
