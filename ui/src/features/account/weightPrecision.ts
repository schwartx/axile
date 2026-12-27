const WEIGHT_STEPS = [1, 0.1, 0.01, 0.001, 0.0001, 0.00001, 0.000001]

/** 校验权重精度：必须为 10 的非正整数次幂。 */
export function weightPrecisionError(value: string, options: { allowEmpty?: boolean } = {}): string | null {
  if (value.trim() === '') return options.allowEmpty ? null : '请输入权重精度'
  const precision = Number(value)
  if (!Number.isFinite(precision) || precision <= 0) return '需为正数'
  if (!WEIGHT_STEPS.includes(precision)) return '需为 1、0.1、0.01 等，最多 6 位小数，最小为 0.000001'
  return null
}

/** 按十倍数量级调整权重精度；数值越小，精度越高。 */
export function stepWeightPrecision(value: string, direction: -1 | 1): string {
  const index = WEIGHT_STEPS.indexOf(Number(value))
  if (index < 0) return value
  return WEIGHT_STEPS[index - direction]?.toString() ?? value
}

/** 将小数权重精度翻译为用户更容易理解的百分比。 */
export function weightPrecisionPercent(value: string): string | null {
  if (weightPrecisionError(value) !== null) return null
  return `${Number((Number(value) * 100).toFixed(4))}%`
}
