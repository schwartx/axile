import { Activity, useEffect, useRef, useState, type ReactNode } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { SidebarModalSearch } from '@/components/ui/SidebarModalSearch'

type ModalSection<Key extends string> = {
  id: Key
  label: string
  icon: ReactNode
  searchLabel?: string
  searchItems?: readonly string[]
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
  const [target, setTarget] = useState<{ section: Key; item?: string } | null>(null)
  const panelRef = useRef<HTMLElement>(null)
  useEffect(() => {
    const panel = panelRef.current
    if (!target || active !== target.section || !panel) return
    function locate() {
      const element = target?.item
        ? panel?.querySelector<HTMLElement>(`[data-setting="${CSS.escape(target.item)}"]`)
        : panel
      if (!element) return false
      if (element.tabIndex < 0) element.tabIndex = -1
      element.focus({ preventScroll: true })
      if (element === panel) panel.scrollTop = 0
      else element.scrollIntoView({ block: 'center' })
      setTarget(null)
      return true
    }
    if (locate()) return
    // 首次跨栏目查找时，配置可能仍在读取。
    const observer = new MutationObserver(() => { if (locate()) observer.disconnect() })
    observer.observe(panel, { childList: true, subtree: true })
    return () => observer.disconnect()
  }, [active, target])
  return (
    <CenteredModal open={active !== null} title={title} onClose={() => { setTarget(null); onClose() }} scrollBody={false} bodyPadding={false} fadeOnly
      widthClassName="w-[1024px] h-[min(78dvh,760px)]">
      <div className="flex min-h-0 flex-1">
        <nav aria-label={title} className="w-1/5 shrink-0 flex min-h-0 flex-col rounded-bl-2xl border-r border-line bg-bg p-3">
          {sections.some(s => s.searchItems) && <SidebarModalSearch sections={sections} onChoose={(section, item) => {
            setTarget({ section, item })
            onSelect(section)
          }} />}
          <div className="space-y-1 overflow-y-auto">
            {sections.map(({ id, label, icon }) => (
              <button key={id} type="button" aria-current={selected === id ? 'page' : undefined}
                className="flex w-full cursor-pointer items-center gap-2.5 rounded-lg px-3 py-2 text-left text-sm text-ink-2 hover:bg-fill aria-[current=page]:bg-selection aria-[current=page]:text-ink-1"
                onClick={() => { setTarget(null); onSelect(id) }}>
                {icon}{label}
              </button>
            ))}
          </div>
        </nav>
        {sections.map(({ id, label, content }) => (
          <Activity key={id} mode={selected === id ? 'visible' : 'hidden'}>
            <section ref={active === id ? panelRef : undefined} aria-label={label} className="min-w-0 flex-1 overflow-y-auto overscroll-contain p-5">{content}</section>
          </Activity>
        ))}
      </div>
    </CenteredModal>
  )
}
