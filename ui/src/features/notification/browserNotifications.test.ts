import { expect, test } from 'bun:test'
import { subscriptions, preferenceKey, tradeLine } from './browserNotifications'

test('每笔成交使用实际方向、数量和货值，缺失货值保留未知', () => {
  expect(tradeLine({ symbol: 'IF', direction: 'BUY', trade_volume: 2, trade_price: 3820, trade_value: 2292000 }, '手'))
    .toBe('买入　IF　2手（3,820，货值 2,292,000）')
  expect(tradeLine({ symbol: 'IH', direction: 'SELL', trade_volume: 1 }, '手')).toBe('卖出　IH　1手（—，货值 —）')
})

test('旧开关仅订阅执行结果，委托和成交按账户独立订阅', () => {
  const keys = [preferenceKey(3), preferenceKey('1.order'), preferenceKey('2.trade'), preferenceKey('system')]
  expect(subscriptions(keys, () => 'on')).toBe('order=1&trade=2&execution=3')
  expect(subscriptions(keys, () => null)).toBe('')
})
