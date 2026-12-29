import init, { AccountAnalysis } from '@/features/replay/heat-wasm/axile_replay_heat'

import type { CostView, CostViewQuery, LocalResult } from '@/features/history/localAnalysis'

let current: ReturnType<typeof windowCosts> | undefined

function windowCosts(engine: AccountAnalysis, window: CostViewQuery['window']) {
  const all = costs(engine, window)
  const bySymbol = (result: LocalResult) => new Map(result.symbols.map(row => [row.symbol, row.summary]))
  const buys = bySymbol(costs(engine, { ...window, side: 'buy' }))
  const sells = bySymbol(costs(engine, { ...window, side: 'sell' }))
  const rows = all.symbols.map(({ symbol, summary }) => {
    const buy = buys.get(symbol), sell = sells.get(symbol)
    return { symbol, buy, sell, hasUnknownSide: summary.count > (buy?.count ?? 0) + (sell?.count ?? 0) }
  })
  return {
    key: JSON.stringify(window),
    overview: { summary: all.summary, unknown: all.unknown, rows },
    summaries: new Map([['', bySymbol(all)], ['buy', buys], ['sell', sells]]),
  }
}

function costs(engine: AccountAnalysis, filters: CostViewQuery['window'] & { symbol?: string; side?: string }): LocalResult {
  return JSON.parse(engine.query(JSON.stringify(filters)))
}

function costView(engine: AccountAnalysis, { window, symbol, side }: CostViewQuery): CostView {
  if (current?.key !== JSON.stringify(window)) current = windowCosts(engine, window)
  if (!symbol) return { ...current.overview, detail: null }
  // 未知方向和缺少摘要的选区仍由引擎核算，成组手续费不能从总额倒推。
  const summary = current.summaries.get(side)?.get(symbol) ?? costs(engine, { ...window, symbol, side: side || undefined }).summary
  return { ...current.overview, detail: { symbol, side, summary } }
}

let kernel: AccountAnalysis | null = null
self.onmessage = async (event: MessageEvent<{ kind: 'load'; input: string; wasm: ArrayBuffer } | { kind: 'query'; id: number; query: CostViewQuery | { fee_rate: number; contribution?: [string, boolean] } }>) => {
  const request = event.data
  try {
    if (request.kind === 'load') {
      if (!(request.wasm instanceof ArrayBuffer)) throw Error('请先下载本地分析组件')
      await init({ module_or_path: request.wasm })
      kernel?.free()
      current = undefined
      kernel = new AccountAnalysis(request.input)
      self.postMessage({ kind: 'ready' })
    } else {
      if (!kernel) throw new Error('本地分析输入尚未就绪')
      self.postMessage({ kind: 'result', id: request.id, value: 'window' in request.query ? costView(kernel, request.query) : JSON.parse(kernel.query(JSON.stringify(request.query))) })
    }
  } catch (error) { self.postMessage({ kind: 'error', message: error instanceof Error ? error.message : String(error) }) }
}
