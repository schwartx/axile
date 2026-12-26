import { Activity, useEffect, useRef, useState, type ReactNode, type Ref } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { SidebarModalSearch } from '@/components/ui/SidebarModalSearch'
import { useToastStore } from '@/stores/ui'

function revealSelected(button: HTMLButtonElement | null) {
  if (!button?.parentElement) return
  // 首次渲染时 portal 可能还未挂到文档中。等导航有实际尺寸再定位。
  const observer = new ResizeObserver(() => button.scrollIntoView({ block: 'nearest', inline: 'nearest' }))
  observer.observe(button.parentElement)
  return () => observer.disconnect()
}

type ModalSection<Key extends string> = {
  id: Key
  label: string
  icon: ReactNode
  searchLabel?: string
  searchItems?: readonly string[]
  content: ReactNode
}

/** 首次进入才挂载编辑器；之后切栏保留草稿，隐藏期间暂停副作用。 */
function SidebarPanel({ visible, label, panelRef, children }: {
  visible: boolean; label: string; panelRef?: Ref<HTMLElement>; children: ReactNode
}) {
  const [visited, setVisited] = useState(visible)
  if (visible && !visited) setVisited(true)
  if (!visible && !visited) return null
  return <Activity mode={visible ? 'visible' : 'hidden'}>
    <section ref={panelRef} aria-label={label} className="min-h-0 min-w-0 flex-1 overflow-y-auto overscroll-contain p-3 md:p-5">{children}</section>
  </Activity>
}

/** active 为空时关闭；由弹窗壳保留淡出中的栏目及切换前的草稿。 */
export function SidebarModal<Key extends string>({ title, sections, active, onSelect, onClose, large = false, saving = false }: {
  title: string
  large?: boolean
  saving?: boolean
  sections: readonly ModalSection<Key>[]
  active: Key | null
  onSelect: (id: Key, item?: string) => void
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
    const timeout = window.setTimeout(() => {
      setTarget(null)
      useToastStore.getState().toast(`暂时无法定位「${target.item}」，请稍后重试`)
    }, 5000)
    return () => { observer.disconnect(); window.clearTimeout(timeout) }
  }, [active, target])
  return (
    <CenteredModal compactHeader={large} open={active !== null} title={title} closeDisabled={saving} onClose={() => { setTarget(null); onClose() }} scrollBody={false} bodyPadding={false} fadeOnly
      widthClassName={large ? 'w-[1400px] h-[min(90dvh,960px)]' : 'w-[1024px] h-[min(78dvh,760px)]'}>
      <div className="flex min-h-0 flex-1 flex-col md:flex-row">
        <nav aria-label={title} className="flex min-h-0 w-full shrink-0 flex-col border-b border-line bg-bg px-3 py-2 md:w-1/5 md:min-w-44 md:max-w-52 md:rounded-bl-2xl md:border-r md:border-b-0 md:py-3">
          <fieldset disabled={saving} className="flex min-h-0 min-w-0 flex-col">
            {sections.some(s => s.searchItems) && <SidebarModalSearch sections={sections} onChoose={(section, item) => {
              setTarget({ section, item })
              onSelect(section, item)
            }} />}
            <div className="flex gap-1 overflow-x-auto overscroll-contain md:flex-col md:overflow-x-hidden md:overflow-y-auto">
              {sections.map(({ id, label, icon }) => (
                <button key={id} type="button" aria-current={selected === id ? 'page' : undefined} ref={selected === id ? revealSelected : undefined}
                  className="flex shrink-0 cursor-pointer items-center gap-2.5 rounded-lg px-3 py-2 text-left text-sm whitespace-nowrap text-ink-2 hover:bg-fill aria-[current=page]:bg-selection aria-[current=page]:text-ink-1 md:w-full"
                  onClick={() => { setTarget(null); onSelect(id) }}>
                  {icon}{label}
                </button>
              ))}
            </div>
          </fieldset>
        </nav>
        {sections.map(({ id, label, content }) => (
          <SidebarPanel key={id} visible={selected === id} label={label} panelRef={active === id ? panelRef : undefined}>
            {content}
          </SidebarPanel>
        ))}
      </div>
    </CenteredModal>
  )
}
