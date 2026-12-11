import { expect, test } from 'bun:test'
import { executionTrades, tradeLine } from './browserNotifications'

test('每笔成交使用实际方向、数量和货值，缺失货值保留未知', () => {
  expect(tradeLine({ symbol: 'IF', direction: 'BUY', trade_volume: 2, trade_price: 3820, trade_value: 2292000 }, '手'))
    .toBe('买入　IF　2手（3,820，货值 2,292,000）')
  expect(tradeLine({ symbol: 'IH', direction: 'SELL', trade_volume: 1 }, '手')).toBe('卖出　IH　1手（—，货值 —）')
})

test('从品种成交与关联订单读取方向，并按合约乘数计算货值', () => {
  const trades = executionTrades({ symbol_results: { IF: {
    sizing: { unit_multiplier: 300 }, orders: [{ order_id: 'a', direction: 'BUY' }],
    trades: [{ order_id: 'a', trade_price: 3820, trade_volume: 2 }],
  } } })
  expect(tradeLine(trades[0], '手')).toBe('买入　IF　2手（3,820，货值 2,292,000）')
})
