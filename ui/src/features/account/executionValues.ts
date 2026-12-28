type Dict = Record<string, unknown>
export function dict(value: unknown): Dict {
  return value && typeof value === 'object' && !Array.isArray(value) ? value as Dict : {}
}
export function number(value: unknown): number | null {
  if (typeof value !== 'number' && (typeof value !== 'string' || !value.trim())) return null
  const n = Number(value)
  return Number.isFinite(n) ? n : null
}
function string(value: unknown): string { return typeof value === 'string' ? value : '' }
export function sideOf(value: unknown): 'buy' | 'sell' | 'none' {
  const side = string(value).toLowerCase()
  return side === 'buy' || side === 'sell' ? side : 'none'
}

export function shanghaiTime(value: string): number {
  const iso = value.replace(' ', 'T')
  // 执行索引的 time_ms 含微秒尾数。日期解析只保留毫秒，补回余下三位。
  const micros = iso.match(/\.[0-9]{3}([0-9]{1,3})/)?.[1]
  const ms = Date.parse(/(?:Z|[+-]\d{2}:?\d{2})$/i.test(iso) ? iso : `${iso}+08:00`)
  return micros ? ms + Number(micros.padEnd(3, '0')) / 1000 : ms
}

