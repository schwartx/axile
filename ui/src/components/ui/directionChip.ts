/** 持仓和执行记录共用的多空、买卖方向标签样式。 */
export function directionChip(value: number | null | undefined): string {
  const tone = value == null || value === 0 ? 'bg-fill text-ink-2' : value > 0 ? 'bg-up/15 text-up-on-tint' : 'bg-down/15 text-down-on-tint'
  return `inline-block whitespace-nowrap rounded-chip px-2 py-0.5 text-xs ${tone}`
}
