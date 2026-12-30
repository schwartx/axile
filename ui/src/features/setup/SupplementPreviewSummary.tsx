import NumberFlow from '@number-flow/react'
import { InkRewrite } from '@/components/ui/InkRewrite'
import { MOTION_LAYOUT } from '@/lib/viewTransition'

export interface SupplementPreviewValue {
  count: number
  configuredCount: number
}

const NUMBER_PROPS = {
  locales: 'zh-CN',
  format: { useGrouping: false },
  spinTiming: { duration: 220, easing: 'cubic-bezier(0.32, 0.72, 0, 1)' },
  respectMotionPreference: true,
}

/** 正常轮次留白，仅提示被交易时段或下一轮基础触发裁剪的补发。 */
export function SupplementPreviewSummary({ value, unrestricted }: { value?: SupplementPreviewValue; unrestricted: boolean }) {
  if (!value) return null
  const { count, configuredCount } = value
  const clipped = count < configuredCount
  const reason = unrestricted ? '距下次调仓时间不足，无法补发' : '剩余时间不足，无法补发'
  const label = clipped ? (count > 0 ? '仅补' : reason) : ''
  const text = clipped && count > 0 ? `${label} ${count} 次` : label
  return (
    <span aria-label={text || undefined} title={text || undefined} className="inline-flex min-w-0 items-baseline align-bottom">
      <span className="inline-flex h-[1lh] max-w-full items-center">
        <span aria-hidden="true"><InkRewrite text={label} /></span>
        <span aria-hidden="true" className={`grid transition-[grid-template-columns] ${MOTION_LAYOUT} ${clipped && count > 0 ? 'grid-cols-[1fr]' : 'grid-cols-[0fr]'}`}>
          <span className="min-w-0 overflow-hidden">
            <span className="inline-flex w-max items-baseline whitespace-pre">
              <NumberFlow {...NUMBER_PROPS} value={count} prefix=" " suffix=" 次" animated={clipped && count > 0} />
            </span>
          </span>
        </span>
      </span>
    </span>
  )
}
