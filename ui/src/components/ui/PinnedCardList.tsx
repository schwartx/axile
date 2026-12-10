import type { ReactElement, Ref } from 'react'

export function PinnedCardList({ listRef, pinnedCount, columns = 'grid-cols-1', children }: {
  listRef: Ref<HTMLDivElement>
  pinnedCount: number
  columns?: string
  children: ReactElement[]
}) {
  const mixed = pinnedCount > 0 && pinnedCount < children.length
  // 两组卡片始终是同一层的 keyed 节点，跨组移动时保留卡片状态和位移动效。
  const cards = mixed
    ? children.toSpliced(pinnedCount, 0, <div key="pin-group-gap" aria-hidden className="col-span-full h-4" />)
    : children

  return (
    <section className="isolate [overflow-anchor:none]">
      {pinnedCount > 0 && <h2 className="mb-2 text-xs font-medium text-ink-3">已置顶</h2>}
      <div ref={listRef} className={`grid gap-4 ${columns}`}>{cards}</div>
    </section>
  )
}
