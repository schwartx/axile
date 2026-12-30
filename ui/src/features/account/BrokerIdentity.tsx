import { Bird, Blocks, ChartCandlestick, Coins, Gem, Landmark, Monitor, Radio, RadioTower, type LucideIcon } from 'lucide-react'
import { OverflowText } from '@/components/ui/OverflowText'
import { brokerLabel } from '@/features/dashboard/display'
import { useBrokerDescriptor } from '@/stores/brokers'
import type { BrokerType } from '@/types/api'

const channels = new Map<string, LucideIcon>([
  ['rebalance_signal', Radio],
  ['tq', Bird],
  ['gm', Gem],
  ['ctp', ChartCandlestick],
])

// 外部插件按目录声明的图标识别，不依赖具体插件名称。
const icons = new Map<string, LucideIcon>([
  ['bitcoin', Coins],
  ['chart-candlestick', ChartCandlestick],
  ['landmark', Landmark],
  ['monitor', Monitor],
  ['radio-tower', RadioTower],
  ['signal', Radio],
])

export function BrokerIcon({ brokerType, icon, size = 20 }: { brokerType: BrokerType; icon?: string; size?: number }) {
  const Icon = channels.get(brokerType) ?? icons.get(icon ?? '') ?? Blocks
  return <Icon aria-hidden className="shrink-0" size={size} strokeWidth={1.8} />
}

export function BrokerIdentity({ brokerType, market = '', transitionName }: {
  brokerType: BrokerType
  market?: string
  transitionName?: string
}) {
  const broker = useBrokerDescriptor(brokerType)
  return <span className="inline-flex min-w-0 max-w-full items-center gap-1.5 text-xs font-normal text-ink-2 [view-transition-class:account-broker]"
    style={{ viewTransitionName: transitionName }}>
    <BrokerIcon brokerType={brokerType} icon={broker?.icon} />
    <OverflowText text={brokerLabel(brokerType, market)} />
  </span>
}
