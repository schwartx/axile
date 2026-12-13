export function schedule(n: number, limits: Record<number, number>) {
  let total = 0
  return Array.from({ length: n }, (_, i) => {
    const before = total,
      target = ((i + 1) * 100) / n,
      order = target - before
    const filled = Math.min(order, limits[i] ?? order)
    total += filled
    return { before, target, order, filled, total, missing: target - total }
  })
}
