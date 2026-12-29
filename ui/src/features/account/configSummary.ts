/** 杠杆值统一显示：整数不带小数点，否则一位小数；未设置为 —。 */
function fmtLev(v: number | null): string {
  return v == null ? '—' : `${Number.isInteger(v) ? v : v.toFixed(1)}×`
}

/** 杠杆摘要；交易接口不暴露空头档时只报多头。 */
export function describeLeverage(
  longLeverage: number | null,
  shortLeverage: number | null,
  showShort: boolean,
): string {
  return showShort
    ? `多 ${fmtLev(longLeverage)} / 空 ${fmtLev(shortLeverage)}`
    : fmtLev(longLeverage)
}

/** 品种控制摘要：无控制为「未设限」，否则按类计数。 */
export function describeSymbolControl(
  forbidden: readonly string[] | null,
  risk: readonly string[] | null,
): string {
  const forbiddenCount = forbidden?.length ?? 0
  const riskCount = risk?.length ?? 0
  if (forbiddenCount + riskCount === 0) return '未设限'
  return [
    forbiddenCount > 0 ? `禁投 ${forbiddenCount}` : null,
    riskCount > 0 ? `风险 ${riskCount}` : null,
  ]
    .filter(Boolean)
    .join('、')
}
