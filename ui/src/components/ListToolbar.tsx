import type { ReactNode } from 'react'
import { createPortal } from 'react-dom'
import { useOutletContext, useSearchParams } from 'react-router'
import { Segmented } from '@/components/ui/Segmented'

/** 账户和组合列表共用顶栏，归档视图只保留范围切换。 */
export function ListToolbar({ kind, children }: { kind: '账户' | '组合'; children?: ReactNode }) {
  const header = useOutletContext<HTMLDivElement | null>()
  const [params, setParams] = useSearchParams()
  if (!header) return null
  return createPortal(
    <nav aria-label={`${kind}列表工具栏`}
      className="order-last flex w-full min-w-0 items-center gap-2 sm:gap-3 md:order-none md:w-auto md:flex-1">
      <Segmented value={params.get('archived') === '1' ? 'archived' : 'current'}
        size="sm" className="shrink-0" ariaLabel={`${kind}范围`}
        options={[{ value: 'current', label: '当前' }, { value: 'archived', label: '已归档' }]}
        onChange={value => {
          if ((value === 'archived') === (params.get('archived') === '1')) return
          // 范围控件自身已有滑块动效，文档级过渡会拦住连续点击。
          const next = new URLSearchParams(params)
          if (value === 'archived') next.set('archived', '1')
          else next.delete('archived')
          setParams(next)
        }} />
      {children}
    </nav>, header,
  )
}
