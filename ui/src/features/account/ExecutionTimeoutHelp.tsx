import { Info } from 'lucide-react'
import { Tooltip } from '@/components/ui/Tooltip'

/** 账户执行超时的通用说明入口。 */
export function ExecutionTimeoutHelp({ label }: { label: string }) {
  return (
    <Tooltip
      arrow
      content={
        <div>
          <div className="font-medium text-ink-1">{label}</div>
          <div className="mt-1 text-ink-2">
            账户就绪后开始计时，{label === '清仓超时' ? '包括查询持仓和清仓下单' : '包括组合计算和调仓下单'}。各品种共用，到期停止发新单，已有挂单不会自动撤销。
          </div>
          <div className="mt-1 text-ink-3">
            已提交的柜台请求可能稍后才返回。
          </div>
        </div>
      }
    >
      <button
        type="button"
        aria-label={'查看' + label + '说明'}
        className="inline-flex size-6 shrink-0 items-center justify-center rounded-chip text-ink-3 hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent"
      >
        <Info size={14} aria-hidden />
      </button>
    </Tooltip>
  )
}
