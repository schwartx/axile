import { ChevronLeft } from 'lucide-react'
import type { To } from 'react-router'
import { Link } from '@/components/ui/nav'
import { Tooltip } from '@/components/ui/Tooltip'

export interface BackLinkProps {
  to: To
  label: string
  state?: unknown
  viewTransition?: boolean
}

/** 页面返回上级路由，弹窗内返回同一会话的上层视图。 */
export function BackLink(props: BackLinkProps | { onClick: () => void; label: string; disabled?: boolean }) {
  if ('onClick' in props) return (
    <button type="button" onClick={props.onClick} disabled={props.disabled} aria-label={`返回${props.label}`}
      className="-ml-2 inline-flex min-h-8 shrink-0 items-center gap-1 rounded-lg px-2 text-sm font-medium text-accent enabled:hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent disabled:opacity-45">
      <ChevronLeft size={16} aria-hidden />{props.label}
    </button>
  )
  const { to, label, state } = props
  return (
    <Tooltip content={label}>
      <Link
        to={to}
        state={state}
        viewTransition={props.viewTransition}
        aria-label={label}
        className="inline-flex size-11 shrink-0 items-center justify-center rounded-chip text-ink-2 transition-colors duration-150 hover:bg-bg-subtle hover:text-ink-1 active:bg-fill focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent motion-reduce:transition-none md:size-9 [@media(pointer:coarse)]:size-11"
      >
        <ChevronLeft size={18} strokeWidth={2} aria-hidden="true" />
      </Link>
    </Tooltip>
  )
}
