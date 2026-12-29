import type { AlgorithmSlot } from '@/types/api'

/** 同一路径的两个入口由点击意图区分；返程沿用最后进入的槽位。 */
const activeSlots = new Map<number, AlgorithmSlot>()

export function selectAlgorithmTransitionSlot(accountId: number, slot: AlgorithmSlot): void {
  activeSlots.set(accountId, slot)
}

export function algorithmTransitionSlot(accountId: number): AlgorithmSlot | undefined {
  return activeSlots.get(accountId)
}
