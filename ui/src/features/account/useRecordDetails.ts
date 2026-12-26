import { useState } from 'react'

/** 第一次展开才生成明细。收起后保留内容，让退场动画和技术信息状态延续。 */
export function useRecordDetails() {
  const [open, setOpen] = useState<boolean>()
  return { expanded: open === true, mounted: open !== undefined, toggle: () => setOpen(value => !value) }
}
