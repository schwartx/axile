import { Activity, useState, type ReactNode } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'

type ModalSection<Key extends string> = {
  id: Key
  label: string
  icon: ReactNode
  content: ReactNode
}

/** active 为空时关闭；由弹窗壳保留淡出中的栏目及切换前的草稿。 */
export function SidebarModal<Key extends string>({ title, sections, active, onSelect, onClose }: {
  title: string
  sections: readonly ModalSection<Key>[]
  active: Key | null
  onSelect: (id: Key) => void
  onClose: () => void
}) {
  const [lastActive, setLastActive] = useState(active)
  if (active !== null && active !== lastActive) setLastActive(active)
  const selected = active ?? lastActive
  return (
    <CenteredModal open={active !== null} title={title} onClose={onClose} scrollBody={false} bodyPadding={false} fadeOnly
      widthClassName="w-[1024px] h-[min(78dvh,760px)]">
      <div className="flex min-h-0 flex-1">
        <nav aria-label={title} className="w-1/5 shrink-0 space-y-1 overflow-y-auto rounded-bl-2xl border-r border-line bg-bg p-3">
          {sections.map(({ id, label, icon }) => (
            <button key={id} type="button" aria-current={selected === id ? 'page' : undefined}
              className="flex w-full cursor-pointer items-center gap-2.5 rounded-lg px-3 py-2 text-left text-sm text-ink-2 hover:bg-fill aria-[current=page]:bg-selection aria-[current=page]:text-ink-1"
              onClick={() => onSelect(id)}>
              {icon}{label}
            </button>
          ))}
        </nav>
        {sections.map(({ id, label, content }) => (
          <Activity key={id} mode={selected === id ? 'visible' : 'hidden'}>
            <section aria-label={label} className="min-w-0 flex-1 overflow-y-auto overscroll-contain p-5">{content}</section>
          </Activity>
        ))}
      </div>
    </CenteredModal>
  )
}
