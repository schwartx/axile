import type { BrokerCapability, BrokerType } from '@/types/api'

export interface PortfolioMarketOption {
  value: string
  label: string
  exampleSymbols: string[]
}

/** 交易接口市场标识和组合市场名称可以指向同一个市场。 */
export function portfolioMarketId(brokers: BrokerCapability[], market: string): string {
  return brokers.find(broker => broker.market === market || broker.portfolio?.market_label === market)?.market ?? market
}

/** 优先使用上下文账户的交易接口单位；样例或缺少账户信息时按组合市场解析。 */
export function portfolioQuantityUnit(
  brokers: BrokerCapability[], market: string | null | undefined, broker_type?: BrokerType,
): string {
  const descriptor = brokers.find((item) => item.broker_type === broker_type && item.supports_trading !== false)
    ?? brokers.find((item) => item.market === market || item.portfolio?.market_label === market)
  return descriptor?.units.quantity_label ?? ''
}

/** 按交易接口注册顺序生成去重后的组合市场目录。 */
export function portfolioMarketOptions(brokers: BrokerCapability[]): PortfolioMarketOption[] {
  const seen = new Set<string>()
  const options: PortfolioMarketOption[] = []
  for (const broker of brokers) {
    if (!broker.market || !broker.portfolio || seen.has(broker.market)) continue
    seen.add(broker.market)
    options.push({
      value: broker.market,
      label: broker.portfolio.market_label,
      exampleSymbols: broker.portfolio.example_symbols,
    })
  }
  return options
}

/** 找到与组合创建时使用的市场名称对应的交易接口描述。 */
export function portfolioMarketDescriptor(brokers: BrokerCapability[], market: string) {
  return brokers.find((broker) => broker.market && broker.portfolio?.market_label === market)
}

/** 根据交易接口提供的标的生成最小可运行组合函数。 */
export function portfolioTemplate(option: PortfolioMarketOption): string {
  const weight = 1 / option.exampleSymbols.length
  const entries = option.exampleSymbols.map((symbol) => `${JSON.stringify(symbol)}: ${Number(weight.toFixed(6))}`)
  return `from axile.server.context import Context\n\ndef calculate_portfolio(context: Context) -> dict[str, float]:\n    # 返回 {品种: 目标权重}\n    return {${entries.join(', ')}}`
}
