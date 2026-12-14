import { ArrowUpRight, Bell, ChartCandlestick, Wallet } from 'lucide-react'
import { Link } from '@/components/ui/nav'
import { signalFunctions } from '@/features/account/useAccountNavigation'

export function SignalFunctionLink({ id, section, configured, detail }: {
  id: number
  section: keyof typeof signalFunctions
  configured: boolean
  detail?: string
}) {
  const { label, value, docs } = signalFunctions[section]
  const Icon = { quotes: ChartCandlestick, assets: Wallet, notification: Bell }[section]
  const button = 'inline-flex h-8 items-center gap-1 rounded-lg px-3 text-sm font-medium focus-visible:outline-2 focus-visible:outline-accent'
  return <div className="flex flex-col items-center px-2 pt-[clamp(2rem,8vh,5rem)] pb-6 text-center">
    <svg aria-hidden viewBox="0 0 80 72" className="h-[64px] w-auto text-ink-2" fill="none" stroke="currentColor"
      strokeWidth={1.8} strokeLinecap="round" strokeLinejoin="round">
      <g transform="rotate(-7 34 34)">
        <path d="M40 59H19a5 5 0 0 1-5-5V11a5 5 0 0 1 5-5h24l13 13v18" />
        <path d="M43 6v10a3 3 0 0 0 3 3h10" />
        <path d="m28 24-6 5 6 5m12-10 6 5-6 5m-4-13-4 16" />
        {configured && <path d="M23 44h16m-16 7h10" />}
      </g>
      <Icon x={42} y={35} size={32} strokeWidth={1.45} className="text-ink-1" />
    </svg>
    <p className="mt-4 text-[15px] text-ink-2">{configured ? '已启用自定义' : '尚未配置'}{label}</p>
    {configured && detail && <p className="mt-1 text-sm text-ink-3">{detail}</p>}
    <div className="mt-4 flex flex-wrap justify-center gap-2.5">
      <Link to={`/accounts/${id}/${value}`} state={{ fromSignalSettings: true }}
        className={`${button} bg-ink-1 text-surface hover:opacity-90`}>
        {configured ? '打开编辑器' : '配置函数'}
      </Link>
      <a href={docs} target="_blank" rel="noopener" className={`${button} bg-ink-1/10 text-ink-1 hover:bg-ink-1/15`}>
        开发文档<ArrowUpRight size={15} aria-hidden />
      </a>
    </div>
  </div>
}
