export type DetailTable = { title: string; columns: string[]; rows: string[][] }

export function settlementDetails(content: string) {
  const funds = new Map<string, number>()
  const tables: DetailTable[] = []
  let inFunds = false
  let title = ''
  let table: DetailTable | undefined
  for (const raw of content.split('\n')) {
    const line = raw.trim()
    if (!line || /^[-+＝=]+$/.test(line)) continue
    if (line.startsWith('|') && line.endsWith('|')) {
      inFunds = false
      const cells = line.slice(1, -1).split('|').map(cell => cell.trim())
      if (!table) {
        table = { title, columns: cells, rows: [] }
        tables.push(table)
        title = ''
      } else if (table.rows.length || /[\d\u4e00-\u9fff]/.test(line)) {
        table.rows.push(cells)
      }
      continue
    }
    table = undefined
    if (line.startsWith('资金状况')) {
      inFunds = true
      continue
    }
    if (inFunds && /[:：]/.test(line)) {
      // 柜台每行可并排印两项，风险度按柜台的百分数显示。
      for (const match of line.matchAll(/([\u4e00-\u9fff][^:：]*?)[:：]\s*([+-]?\d[\d,]*(?:\.\d+)?(?: *%)?)(?=\s|$)/g)) {
        funds.set(match[1].replace(/[a-z].*$/i, '').replace(/\s/g, ''), Number(match[2].replace(/[,%]/g, '')))
      }
    } else {
      inFunds = false
      title = line.match(/^[\u4e00-\u9fff]+(?:明细|汇总|记录|状况|表)/)?.[0] ?? ''
    }
  }
  return { funds, tables }
}

export function settlementOverview(funds: Map<string, number>) {
  const start = funds.get('期初结存')
  const end = funds.get('期末结存')
  const transfer = funds.get('出入金')
  const net = start != null && end != null && transfer != null
    ? (Math.round(end * 100) - Math.round(start * 100) - Math.round(transfer * 100)) / 100
    : undefined
  return [
    { label: '客户权益', value: funds.get('客户权益') },
    { label: '当日盈亏', value: funds.get('当日盈亏') ?? net, derived: !funds.has('当日盈亏') && net != null },
    { label: '可用资金', value: funds.get('可用资金') },
    { label: '风险度', value: funds.get('风险度') },
  ]
}
