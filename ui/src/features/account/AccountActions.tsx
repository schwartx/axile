import type { ReactNode } from 'react'
import { useEffect, useRef, useState } from 'react'
import { Copy, History, Pencil, Trash2 } from 'lucide-react'
import { TerminateDialog } from '@/features/account/TerminateDialog'
import type { ExecutionTerminateMode } from '@/lib/api/executions'
import { ConfirmModal, type ConfirmSpec } from '@/components/ui/ConfirmModal'
import { InkRewrite } from '@/components/ui/InkRewrite'
import { Tooltip } from '@/components/ui/Tooltip'
import { topModal } from '@/components/ui/modalContext'

interface AccountActionsProps {
  strategy?: boolean
  name: string
  runDisabledReason?: string
  archiveAction?: (className: string) => ReactNode
  isStarted: boolean
  running: boolean
  hasPendingSupplement?: boolean
  /** 终止请求在途：按钮切「终止中…」并禁用，防连点；由 useTerminateAction 驱动。 */
  terminating?: boolean
  onExec: () => void
  onClear?: () => void
  onTerminate?: (mode: ExecutionTerminateMode) => void
  toggling?: boolean
  onToggleStarted: () => void
  onEdit: () => void
  onHistory: () => void
  onCopy: () => void
  onDelete: () => void
}

const BTN = 'cursor-pointer whitespace-nowrap rounded-lg border px-3 py-1.5 text-[14px] max-[380px]:w-full'

/** 主操作说明气泡：hover 满 2s 才出，压制掠过噪音；不弹窗。 */
const ACTION_TIP_MS = 2000

/**
 * 账户操作。
 *
 * 主操作槽（立即执行↔终止）：同一按钮随 ``running`` 切壳/提示/动作，标签走日记式换字；
 *   立即执行单击即行动；终止先弹窗确认挂单处理方式。
 * 启停：单击即行动（无弹窗），hover 2s 出说明；标签同走日记式换字。
 * 清仓：hover 2s 出说明气泡；点击走确认弹窗（不可逆）。执行中禁用时提示原因。
 * 删除：菜单内确认弹窗（不可逆）。
 * 执行中时以「终止」替代「立即执行」并禁用清仓。
 */
export function AccountActions(props: AccountActionsProps) {
  // menuOpen=意图（决定 pop-in / pop-out），menuMounted=是否在 DOM。
  // 收起需先播退场再卸载，故两态分离：合上时先 setMenuOpen(false) 触发 pop-out，
  // 播完 onAnimationEnd 再 setMenuMounted(false)。
  const [menuOpen, setMenuOpen] = useState(false)
  const [menuMounted, setMenuMounted] = useState(false)
  const [confirm, setConfirm] = useState<ConfirmSpec | null>(null)
  const { onClear, onTerminate } = props
  const [terminateOpen, setTerminateOpen] = useState(false)
  const active = props.running || !!props.hasPendingSupplement
  const execLabel = props.terminating ? '终止中' : active ? '终止执行' : '立即执行'
  const execText = props.terminating ? '■ 终止中…' : active ? '■ 终止执行' : `▶ ${execLabel}`
  const execDisabled = props.terminating || !!props.runDisabledReason
  useEffect(() => { if (!active) setTerminateOpen(false) }, [active])
  const ref = useRef<HTMLDivElement>(null)
  const menuTrigger = useRef<HTMLButtonElement>(null)

  const openMenu = () => {
    setMenuMounted(true)
    setMenuOpen(true)
  }

  // reduce-motion 下 select-pop-out 动画为 none，onAnimationEnd 不触发，故此处即时卸载兜底。
  const closeMenu = () => {
    setMenuOpen(false)
    if (window.matchMedia?.('(prefers-reduced-motion: reduce)').matches) setMenuMounted(false)
  }

  useEffect(() => {
    if (!menuOpen) return
    // 归档确认挂在菜单子树，确认期间保持菜单挂载，先让内层处理焦点和 Escape。
    const outside = (event: Event) => {
      if (!topModal() && !ref.current?.contains(event.target as Node)) closeMenu()
    }
    const escape = (event: KeyboardEvent) => {
      if (event.key !== 'Escape' || event.defaultPrevented || topModal()) return
      event.preventDefault()
      closeMenu()
      menuTrigger.current?.focus({ preventScroll: true })
    }
    document.addEventListener('pointerdown', outside)
    document.addEventListener('focusin', outside)
    document.addEventListener('keydown', escape)
    return () => {
      document.removeEventListener('pointerdown', outside)
      document.removeEventListener('focusin', outside)
      document.removeEventListener('keydown', escape)
    }
  }, [menuOpen])

  const execTip = (
    <div className="flex flex-col gap-0.5">
      <span>现在按最新目标调一次仓。</span>
      <span className="text-ink-2">目标没变时多数空跑、几乎无成本。</span>
    </div>
  )

  const terminateTip = (
    <div className="flex flex-col gap-0.5">
      <span>停下正在进行的调仓。</span>
      <span className="text-ink-2">已成交的部分不会回滚。</span>
    </div>
  )

  const clearTip = (
    <div className="flex flex-col gap-0.5">
      <span>把所有持仓平掉、回到空仓。</span>
      <span className="text-ink-2">不可撤销；点击后仍会再确认一次。</span>
    </div>
  )

  const toggleTip = props.strategy
    ? props.isStarted ? '暂停插件报单，已提交的委托和保护继续生效' : '启动已启用的策略，待持仓与行情就绪后可报单'
    : props.isStarted ? (
    <div className="flex flex-col gap-0.5">
      <span>暂停后不再按计划自动调仓。</span>
      <span className="text-ink-2">手动执行不受影响。</span>
    </div>
  ) : (
    <div className="flex flex-col gap-0.5">
      <span>恢复按计划自动调仓。</span>
      <span className="text-ink-2">仍可随时手动执行。</span>
    </div>
  )

  const menuItem =
    'flex min-h-7 w-full cursor-pointer items-center gap-2.5 rounded-lg px-2.5 py-1 text-left text-sm text-ink-1 hover:bg-option-hover focus-visible:bg-option-hover'

  return (
    <div className="ml-auto flex max-w-full flex-wrap items-center justify-end gap-2 max-[380px]:grid max-[380px]:w-full max-[380px]:grid-cols-2">
      {/* 主操作槽：同一按钮跨 running 存活，壳/提示/动作随态切，标签走日记式换字。
          两态若拆成两个分支会各自挂载，InkRewrite 当首帧不播——必须合一。 */}
      {(!props.strategy || active) && <Tooltip content={props.terminating ? '终止请求已发出，正在停止…' : props.runDisabledReason ?? (active ? terminateTip : execTip)} delay={ACTION_TIP_MS} arrow>
        <span className="inline-flex rounded-lg focus-visible:outline-2 focus-visible:outline-accent" tabIndex={execDisabled ? 0 : undefined}>
          <button
            className={`${BTN} font-[550] disabled:pointer-events-none disabled:opacity-45 ${active
              ? 'border-warn/40 text-warn hover:bg-warn/10'
              : 'border-transparent bg-neutral-solid text-on-neutral hover:brightness-105'}`}
            onClick={active ? () => setTerminateOpen(true) : props.onExec}
            disabled={execDisabled}
            aria-label={execLabel}
          >
            <InkRewrite text={execText} tone="label" />
          </button>
        </span>
      </Tooltip>}

      <Tooltip content={toggleTip} delay={ACTION_TIP_MS} arrow>
        <button
          className={`${BTN} border-line text-ink-2 hover:border-ink-3/40 hover:text-ink-1`}
          disabled={props.toggling}
          onClick={props.onToggleStarted}
          aria-label={`${props.isStarted ? '暂停' : '启动'}${props.strategy ? '独立策略' : '自动执行'}`}
        >
          {/* 同槽日记式换字：启动↔暂停，纯 opacity crossfade，无 FLIP。 */}
          <InkRewrite text={props.isStarted ? '⏸ 暂停' : '▶ 启动'} tone="label" />
        </button>
      </Tooltip>

      {onClear && <Tooltip content={props.running ? '执行中，无法清仓' : clearTip} delay={ACTION_TIP_MS} arrow>
        <span className="inline-flex rounded-lg focus-visible:outline-2 focus-visible:outline-accent" tabIndex={props.running ? 0 : undefined}>
          <button
            className={`${BTN} border-line text-ink-2 hover:border-ink-3/40 hover:bg-fill hover:text-ink-1 disabled:pointer-events-none disabled:opacity-40`}
            onClick={() => setConfirm({
              title: '一键清仓',
              body: `把 ${props.name} 的所有持仓平掉、回到空仓。此操作不可撤销。`,
              okText: '确认清仓',
              danger: true,
              primary: true,
              onConfirm: onClear,
            })}
            disabled={props.running}
          >
            一键清仓
          </button>
        </span>
      </Tooltip>}

      {/* ⋯ 仅留罕见/不可逆的配置类动作 */}
      <div className="relative" ref={ref}>
        <button
          className="cursor-pointer rounded-md px-1.5 text-[23px] leading-none text-ink-3 hover:bg-fill hover:text-ink-1 max-[380px]:w-full max-[380px]:py-1.5 max-[380px]:text-sm"
          onClick={(e) => {
            e.stopPropagation()
            if (menuOpen) closeMenu()
            else openMenu()
          }}
          ref={menuTrigger}
          aria-label="更多操作"
          aria-expanded={menuOpen}
        >
          <span className="max-[380px]:hidden">⋯</span>
          <span className="min-[380px]:hidden">更多操作</span>
        </button>
        {menuMounted && (
          <div inert={!menuOpen}
            className={`${menuOpen ? 'select-pop-in' : 'select-pop-out'} absolute right-0 z-[37] mt-1.5 min-w-[170px] rounded-xl border border-line bg-popover p-1 shadow-popover`}
            onAnimationEnd={() => {
              if (!menuOpen) setMenuMounted(false)
            }}
          >
            <button className={menuItem} onClick={() => { closeMenu(); menuTrigger.current?.focus({ preventScroll: true }); props.onEdit() }}>
              <Pencil size={16} className="shrink-0" aria-hidden />
              <span>编辑账户</span>
            </button>
            <button className={menuItem} onClick={() => { closeMenu(); menuTrigger.current?.focus({ preventScroll: true }); props.onCopy() }}>
              <Copy size={16} className="shrink-0" aria-hidden />
              <span>复制账户</span>
            </button>
            <button className={menuItem} onClick={() => { closeMenu(); menuTrigger.current?.focus(); props.onHistory() }}>
              <History size={16} className="shrink-0" aria-hidden />
              <span>账户变更历史</span>
            </button>
            {props.archiveAction?.(menuItem)}
            <div className="mx-1.5 my-1.5 h-px bg-line" />
            <button
              className={menuItem}
              onClick={() => {
                closeMenu()
                menuTrigger.current?.focus({ preventScroll: true })
                setConfirm({
                  title: '删除账户',
                  body: `删除 ${props.name} 及其全部执行和配置变更记录。此操作不可撤销。`,
                  okText: '删除',
                  danger: true,
                  onConfirm: props.onDelete,
                })
              }}
            >
              <Trash2 size={16} className="shrink-0" aria-hidden />
              <span>删除账户</span>
            </button>
          </div>
        )}
      </div>

      {onTerminate && <TerminateDialog open={terminateOpen && active} running={props.running} name={props.name} disabled={!!props.terminating}
        onClose={() => setTerminateOpen(false)} onConfirm={(mode) => { setTerminateOpen(false); onTerminate(mode) }} />}
      <ConfirmModal spec={confirm} onClose={() => setConfirm(null)} />
    </div>
  )
}
