export const tapes: Record<string, number[]> = {
  逐步上涨: [100, 100, 101, 102, 102, 103, 103, 104, 104],
  冲高回落: [100, 100, 101, 103, 102, 101, 100, 100, 100],
  原地波动: [100, 100, 101, 100, 100, 101, 100, 101, 100],
}
export const seconds = [0, 5, 12, 20, 30, 40, 50, 55, 59]
const hits = [0, 4, 0, 0, 2, 1, 0, 2, 4]
export const defaults = {
  openType: '限价',
  closeType: '限价',
  scope: '仅平仓',
  missing: '跳过',
  active: true,
  chase: false,
  market: true,
  deadline: false,
  wait: 60,
  ticks: 1,
  interval: 5,
  count: 5,
  lead: 10,
  cap: 1,
}
export type Plan = typeof defaults
const base = { ...defaults, active: false, market: false }
const chasing = { ...base, chase: true, ticks: 2 }
export const closing = { ...base, deadline: true, cap: 4 }
export const trials = [base, chasing, closing]
export const methods = ['原价等待', '允许追价', '临近截止改报']

// Each snapshot has one seller flow followed by a fresh four-lot ask.
// Repricing is evaluated only at snapshots, with no in-flight fills in this exercise.
export function simulate(plan: Plan, prices: number[], opening = false, noBook = false) {
  const market = (opening ? plan.openType : plan.closeType) === '市价'
  const inScope = plan.scope === '开仓和平仓' || plan.scope === (opening ? '仅开仓' : '仅平仓')
  const original = noBook ? 99 : prices[0] + Number(plan.active)
  let order = original,
    done = 0,
    cost = 0,
    count = 0,
    last = -Infinity
  let final = false,
    finish = plan.wait,
    askLeft = 4
  const ledger: { t: number; text: string; done: number }[] = []
  const record = (t: number, text: string) => ledger.push({ t, text, done })
  function match(t: number, price: number, available: number) {
    const size = Math.min(10 - done, available)
    if (!size) return 0
    done += size
    cost += price * size
    if (done === 10) finish = t
    record(t, '成交 ' + size + ' 手，价格 ' + price)
    return size
  }
  if (noBook && (market || plan.missing !== '最新价')) {
    const skip = !market && plan.missing === '跳过'
    record(0, skip ? '首报所需报价缺失，本笔未提交。' : '请求市价买入 10 手。缺少可用盘口，模拟在请求处停止。')
    return { ledger, avg: '—', done, finish: 0, unknown: !skip }
  }
  if (market) {
    record(0, '首报市价买入 10 手')
    match(0, prices[0] + 1, 4)
    match(0, prices[0] + 2, 6)
    return { ledger, done, finish, avg: (cost / done).toFixed(2), unknown: false }
  }
  record(0, (noBook ? '缺报价，按最新成交价' : '首报 10 手，限价 ') + order)
  for (const [i, t] of seconds.entries()) {
    if (t >= plan.wait || done === 10) break
    if (!i && noBook) continue
    const bid = prices[i],
      ask = bid + 1
    askLeft = 4
    if (order >= bid) match(t, order, hits[i])
    if (order >= ask) askLeft -= match(t, ask, askLeft)
    if (done === 10 || final) continue
    const quote = plan.active ? ask : bid
    if (plan.deadline && inScope && !plan.active && plan.wait - t <= plan.lead && ask - original <= plan.cap) {
      final = true
      order = ask
      record(t, '原单已撤，剩余 ' + (10 - done) + ' 手改报卖一 ' + ask)
    } else if (plan.chase && count < plan.count && quote - order >= plan.ticks && t - last >= plan.interval) {
      count++
      last = t
      order = quote
      record(t, '第 ' + count + ' 次追价，撤销余单后报 ' + (10 - done) + ' 手，限价 ' + order)
    } else continue
    if (order >= ask) askLeft -= match(t, ask, askLeft)
    if (!final && done < 10 && plan.market && count >= plan.count) {
      record(t, '追价次数耗尽，确认撤单后请求市价买入 ' + (10 - done) + ' 手')
      match(t, ask, askLeft)
      match(t, ask + 1, 10 - done)
    }
  }
  record(finish, done === 10 ? '买够 10 手' : '等待结束，仍差 ' + (10 - done) + ' 手')
  return { done, avg: done ? (cost / done).toFixed(2) : '—', finish, ledger, unknown: false }
}
