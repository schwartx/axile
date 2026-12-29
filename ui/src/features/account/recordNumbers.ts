import { fmtMoney } from '@/lib/format'

/** 用固定精度的格式器处理整页记录，避免为每个单元格重建 Intl 实例。 */
export const recordNumber = new Intl.NumberFormat('zh-CN', { maximumFractionDigits: 8 }).format
export const recordDecimal = new Intl.NumberFormat('zh-CN', { maximumFractionDigits: 12 }).format
export const recordMoney = new Intl.NumberFormat('zh-CN', { minimumFractionDigits: 2, maximumFractionDigits: 2 }).format

export function columnAmount(amount: number, compact: boolean) {
  return compact && Math.abs(amount) >= 10_000
    ? `${amount < 0 ? '-' : ''}${fmtMoney(amount)}`
    : recordMoney(amount)
}
