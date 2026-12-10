import type { CSSProperties, ReactNode } from 'react'

/** 卡面靠底色分层，可点击卡片悬停时改变底色。 */
export function Card({
  children,
  className = '',
  onClick,
}: {
  children: ReactNode
  className?: string
  onClick?: () => void
}) {
  return (
    <div
      className={`rounded-card bg-card ${onClick ? 'cursor-pointer hover:bg-card-hover' : ''} ${className}`}
      onClick={onClick}
    >
      {children}
    </div>
  )
}

/** 小节标题（灰、字号 12、字距）。 */
export function SectionLabel({ children }: { children: ReactNode }) {
  return (
    <div className="mx-0.5 mt-2 mb-1 text-xs font-semibold tracking-wide text-ink-3">
      {children}
    </div>
  )
}

/** 圆角小胶囊标签。 */
export function Chip({
  children,
  className = '',
  style,
}: {
  children: ReactNode
  className?: string
  /** 共享元素 FLIP 等场景的直挂样式（viewTransitionName 由调用方按身份协议门控）。 */
  style?: CSSProperties
}) {
  return (
    <span
      className={`rounded-chip bg-fill px-2.5 py-[3px] text-xs text-ink-2 ${className}`}
      style={style}
    >
      {children}
    </span>
  )
}
