import { useAccountNavigation } from '@/features/account/useAccountNavigation'
import { AccountNavigation } from '@/features/account/AccountNavigation'
import { ToolsButton } from '@/features/tools/ToolsButton'
import { TimeCheckButton } from '@/features/system/timeCheck/TimeCheckButton'
import { useState, type Ref, type RefObject } from 'react'
import { Link } from '@/components/ui/nav'
import { useDomainStore } from '@/stores/domain'
import { needsAdjustmentAttention } from '@/lib/derive'
import { ThemeToggle } from '@/components/ThemeToggle'
import { Menu, PanelLeft, TriangleAlert } from 'lucide-react'
import { ServiceConnectionStatus } from '@/components/ServiceConnectionStatus'
import { BrandWordmark } from '@/components/brand/BrandWordmark'

/** 连接角标跟随品牌，异常详情留在工具区。 */
export function TopBar({
  pageHeaderRef,
  navigationTriggerRef,
  onOpenNavigation,
  sidebarCollapsed,
  onToggleSidebar,
}: {
  pageHeaderRef: Ref<HTMLDivElement>
  navigationTriggerRef?: RefObject<HTMLButtonElement | null>
  onOpenNavigation?: () => void
  sidebarCollapsed: boolean
  onToggleSidebar: () => void
}) {
  const [badgeTarget, setBadgeTarget] = useState<HTMLSpanElement | null>(null)
  const navigation = useAccountNavigation()
  const accounts = useDomainStore((s) => s.accounts)
  // 全舰队「偏离」计数（风险轴）：常驻顶栏、跟着翻页；随 5s 轮询自动增减，账户对回目标即清零。
  // 主动暂停的持仓偏离属于预期状态，不计入调仓提醒。
  const offCount = (accounts ?? []).filter(needsAdjustmentAttention).length
  const sidebarLabel = sidebarCollapsed ? '展开侧栏' : '收起侧栏'

  return (
    <header data-app-navigation="" className={`md:[&:has(nav)>.topbar-spacer]:hidden flex flex-none flex-wrap items-center gap-x-2 gap-y-1 px-3 py-1 transition-[padding-left] duration-200 motion-reduce:transition-none ${sidebarCollapsed ? 'md:pl-[76px]' : 'md:pl-5'}`}>
      <div className={`flex shrink-0 items-center gap-2 transition-[gap] duration-200 motion-reduce:transition-none md:absolute md:top-1 md:left-3 md:z-20 ${sidebarCollapsed ? 'md:gap-6' : ''}`}>
        <button
          ref={navigationTriggerRef}
          type="button"
          id="mobile-navigation-trigger"
          aria-label="打开主导航" aria-haspopup="dialog" aria-controls="app-sidebar"
          className="grid size-8 place-items-center rounded-md text-ink-2 hover:bg-fill hover:text-ink-1 md:hidden"
          onClick={onOpenNavigation}
        >
          <Menu size={22} aria-hidden />
        </button>
        <button type="button" aria-label={sidebarLabel} aria-controls="desktop-account-navigation" aria-expanded={!sidebarCollapsed}
          className={`hidden shrink-0 cursor-pointer place-items-center rounded-[9px] text-ink-2 hover:bg-fill hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent md:grid ${sidebarCollapsed ? '-mx-[5px] -my-px size-[42px]' : '-m-0.5 size-9'}`}
          onClick={onToggleSidebar}>
          <PanelLeft size={sidebarCollapsed ? 42 : 24} strokeWidth={1.6} className={sidebarCollapsed ? 'p-1.5' : undefined} aria-hidden />
        </button>
        <span className="relative flex items-center pr-3">
          <Link to="/" aria-label="axile 首页">
            <BrandWordmark />
          </Link>
          <span ref={setBadgeTarget} className="absolute -top-1 -right-1" />
        </span>
      </div>
      {navigation && <AccountNavigation key={navigation.account.account_id} navigation={navigation} />}
      <div ref={pageHeaderRef} className="contents" />
      <ServiceConnectionStatus badgeTarget={badgeTarget} />
      {/* 偏离计数：风险从单页抬到全局。琥珀（偏离色）、仅 N>0 才现身（安静即好），点击回舰队。 */}
      {accounts != null && offCount > 0 && (
        <Link
          to="/"
          title={`${offCount} 个账户偏离目标 · 需要看看`}
          className="inline-flex items-center gap-1.5 rounded-chip border border-warn/45 bg-warn-tint px-2.5 py-1 text-[14px] font-medium text-warn hover:border-warn/70"
        >
          <TriangleAlert size={13} aria-hidden /> {offCount} 个偏离
        </Link>
      )}
      <span className="topbar-spacer flex-1" />
      <ToolsButton />
      <TimeCheckButton />
      <ThemeToggle />
    </header>
  )
}
