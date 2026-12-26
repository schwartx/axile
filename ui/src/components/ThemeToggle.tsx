import { ChevronLeft } from 'lucide-react'
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react'
import type { ReactElement, RefObject } from 'react'
import { AccessibilitySettings } from '@/components/AccessibilitySettings'
import { trackPanel } from '@/components/ui/panelPosition'
import { Tooltip } from '@/components/ui/Tooltip'
import { useAccessibilityStore } from '@/stores/accessibility'
import { useThemeStore, type ThemeMode } from '@/stores/theme'

const SunIcon = () => (
  <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
    <circle cx="12" cy="12" r="4" />
    <path d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4" />
  </svg>
)
const MoonIcon = () => (
  <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
    <path d="M21 12.8A9 9 0 1 1 11.2 3a7 7 0 0 0 9.8 9.8z" />
  </svg>
)
const AutoIcon = () => (
  <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
    <rect x="3" y="4" width="18" height="12" rx="2" />
    <path d="M8 20h8M12 16v4" />
  </svg>
)
const CheckIcon = () => (
  <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.4" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
    <path d="M20 6 9 17l-5-5" />
  </svg>
)

const PALETTES = [
  { value: 'cyan', label: '信号青' },
  { value: 'wheat', label: '麦穗金' },
  { value: 'mauve', label: '雾紫' },
] as const

const OPTIONS: { mode: ThemeMode; label: string; Icon: () => ReactElement }[] = [
  { mode: 'light', label: '浅色', Icon: SunIcon },
  { mode: 'dark', label: '深色', Icon: MoonIcon },
  { mode: 'system', label: '跟随系统', Icon: AutoIcon },
]

const menuItem = 'flex min-h-7 w-full items-center gap-2.5 rounded-lg px-2.5 py-1 text-left text-sm text-ink-1 hover:bg-option-hover focus-visible:bg-option-hover focus-visible:outline-2 focus-visible:outline-accent'
const menuPanel = 'fixed overflow-y-auto overscroll-contain rounded-xl border border-line bg-popover p-1 shadow-popover'

function useThemeMenu(open: boolean, trigger: RefObject<HTMLButtonElement | null>, submenu = false) {
  const ref = useRef<HTMLDivElement>(null)
  useLayoutEffect(() => {
    const anchor = trigger.current
    const menu = ref.current
    if (!open || !anchor || !menu) return
    return trackPanel(anchor, menu, submenu ? 'left' : 'below')
  }, [open, submenu, trigger])
  return ref
}

function PaletteMenu({ onSelect }: { onSelect: () => void }) {
  const palette = useAccessibilityStore((s) => s.themePalette)
  const update = useAccessibilityStore((s) => s.update)
  const storageAvailable = useAccessibilityStore((s) => s.storageAvailable)
  const [expanded, setExpanded] = useState(false)
  const trigger = useRef<HTMLButtonElement>(null)
  const menu = useThemeMenu(expanded, trigger, true)
  const closeTimer = useRef<number | undefined>(undefined)
  const cancelClose = useCallback(() => {
    window.clearTimeout(closeTimer.current)
    closeTimer.current = undefined
  }, [])
  const deferClose = useCallback(() => {
    cancelClose()
    closeTimer.current = window.setTimeout(() => {
      closeTimer.current = undefined
      if (!menu.current?.contains(document.activeElement)) setExpanded(false)
    }, 250)
  }, [cancelClose, menu])
  useEffect(() => {
    if (!expanded) return
    // 斜向经过相邻行时，只在指针仍向左侧子菜单靠近时延续等待。
    const follow = (event: PointerEvent) => {
      if (closeTimer.current === undefined || event.movementX >= 0 || event.pointerType !== 'mouse') return
      const box = menu.current?.getBoundingClientRect()
      if (box && event.clientX >= box.right && event.clientY >= box.top && event.clientY <= box.bottom) deferClose()
    }
    document.addEventListener('pointermove', follow)
    return () => {
      document.removeEventListener('pointermove', follow)
      cancelClose()
    }
  }, [expanded, menu, deferClose, cancelClose])
  const openFromKeyboard = () => {
    cancelClose()
    setExpanded(true)
    requestAnimationFrame(() => menu.current?.querySelector<HTMLButtonElement>('[aria-checked="true"]')?.focus())
  }

  return <div className="relative" onPointerEnter={(event) => {
    if (event.pointerType !== 'mouse') return
    cancelClose()
    setExpanded(true)
  }} onPointerLeave={(event) => {
    if (event.pointerType === 'mouse') deferClose()
  }} onBlur={(event) => {
    if (!event.currentTarget.contains(event.relatedTarget)) setExpanded(false)
  }} onKeyDown={(event) => {
    if (expanded && (event.key === 'Escape' || event.key === 'ArrowLeft')) {
      event.stopPropagation()
      event.preventDefault()
      setExpanded(false)
      trigger.current?.focus()
    }
  }}>
    <button ref={trigger} type="button" role="menuitem" aria-haspopup="menu" aria-expanded={expanded}
      className={`${menuItem} aria-expanded:bg-option-hover`}
      onClick={openFromKeyboard} onKeyDown={(event) => {
        if (event.key === 'ArrowRight') { event.preventDefault(); openFromKeyboard() }
      }}>
      <ChevronLeft size={15} className="shrink-0 text-ink-3" aria-hidden="true" />
      <span className="flex-1">主题色</span>
    </button>
    {expanded && <div ref={menu} role="menu" aria-label="主题色"
      className={`${menuPanel} z-10 w-32`}
      onKeyDown={(event) => {
        if (event.key !== 'ArrowDown' && event.key !== 'ArrowUp') return
        event.preventDefault()
        const buttons = Array.from(event.currentTarget.querySelectorAll('button'))
        const index = buttons.indexOf(document.activeElement as HTMLButtonElement)
        buttons[(index + (event.key === 'ArrowDown' ? 1 : -1) + buttons.length) % buttons.length]?.focus()
      }}>
      {PALETTES.map(({ value, label }) => (
        <button key={value} type="button" role="menuitemradio" aria-checked={palette === value}
          className={menuItem}
          onClick={() => {
            update({ themePalette: value })
            if (useAccessibilityStore.getState().storageAvailable) onSelect()
          }}>
          <span aria-hidden="true" className="mx-px size-3 rounded-full" style={{ backgroundColor: `var(--palette-${value})` }} />
          <span className="flex-1">{label}</span>
          {palette === value && <span className="text-accent"><CheckIcon /></span>}
        </button>
      ))}
      {!storageAvailable && <p role="status" className="px-2.5 py-1 text-xs text-warn">当前浏览器无法保存配色</p>}
    </div>}
  </div>
}

/** 当前是否呈深色（用于触发按钮图标）。 */
function effectiveDark(mode: ThemeMode): boolean {
  return mode === 'dark' || (mode === 'system' && window.matchMedia('(prefers-color-scheme: dark)').matches)
}

/** 主题切换及无障碍设置的唯一入口。 */
export function ThemeToggle() {
  const mode = useThemeStore((s) => s.mode)
  const setMode = useThemeStore((s) => s.setMode)
  const [open, setOpen] = useState(false)
  const [settingsOpen, setSettingsOpen] = useState(false)
  const triggerRef = useRef<HTMLButtonElement>(null)
  const menu = useThemeMenu(open, triggerRef)
  const ref = useRef<HTMLDivElement>(null)

  useEffect(() => {
    if (!open) return
    const onDoc = (e: MouseEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node)) setOpen(false)
    }
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') { setOpen(false); triggerRef.current?.focus() }
    }
    document.addEventListener('click', onDoc)
    document.addEventListener('keydown', onKey)
    return () => {
      document.removeEventListener('click', onDoc)
      document.removeEventListener('keydown', onKey)
    }
  }, [open])

  const Trigger = effectiveDark(mode) ? MoonIcon : SunIcon

  return (
    <div className="relative" ref={ref} onBlur={(event) => {
      if (!event.currentTarget.contains(event.relatedTarget)) setOpen(false)
    }}>
      <Tooltip content="主题" open={open || settingsOpen ? false : undefined}><button
        ref={triggerRef}
        type="button"
        className="grid size-8 place-items-center rounded-chip text-ink-2 hover:bg-fill hover:text-ink-1 aria-expanded:bg-selection focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent"
        onClick={(e) => {
          e.stopPropagation()
          setOpen((v) => !v)
          if (!open && e.detail === 0) requestAnimationFrame(() => ref.current?.querySelector<HTMLButtonElement>('[role="menuitemradio"][aria-checked="true"]')?.focus())
        }}
        aria-haspopup="menu"
        aria-expanded={open}
        aria-label="切换主题"
      >
        <Trigger />
      </button></Tooltip>

      {open && (
        <div
          ref={menu}
          role="menu"
          className={`${menuPanel} z-[37] w-[150px]`}
          onKeyDown={(event) => {
            if (event.key !== 'ArrowUp' && event.key !== 'ArrowDown') return
            if ((event.target as HTMLElement).closest('[role="menu"]') !== event.currentTarget) return
            event.preventDefault()
            const items = Array.from(event.currentTarget.querySelectorAll<HTMLButtonElement>('button')).filter(item => item.closest('[role="menu"]') === event.currentTarget)
            const next = items.indexOf(document.activeElement as HTMLButtonElement) + (event.key === 'ArrowDown' ? 1 : -1)
            items[(next + items.length) % items.length]?.focus()
          }}
        >
          {OPTIONS.map((o) => (
            <button
              key={o.mode}
              role="menuitemradio"
              aria-checked={mode === o.mode}
              className={menuItem}
              onClick={() => {
                setMode(o.mode)
                setOpen(false)
                triggerRef.current?.focus()
              }}
            >
              <span className="text-ink-2">
                <o.Icon />
              </span>
              <span className="flex-1">{o.label}</span>
              {mode === o.mode && (
                <span className="text-accent">
                  <CheckIcon />
                </span>
              )}
            </button>
          ))}
          <div role="separator" className="my-1 border-t border-line" />
          <PaletteMenu onSelect={() => { setOpen(false); triggerRef.current?.focus() }} />
          <div role="separator" className="my-1 border-t border-line" />
          <button type="button" role="menuitem"
            className={menuItem}
            onClick={() => {
              // 菜单项即将卸载，弹窗记录常驻主题按钮作为返回焦点。
              triggerRef.current?.focus({ preventScroll: true })
              setOpen(false)
              setSettingsOpen(true)
            }}>无障碍设置…</button>
        </div>
      )}
      <AccessibilitySettings open={settingsOpen} onClose={() => setSettingsOpen(false)} />
    </div>
  )
}
