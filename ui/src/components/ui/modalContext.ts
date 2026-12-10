import { createContext } from 'react'

/** 已有弹窗中的错误就地展开，避免叠加第二个焦点陷阱。 */
export const ModalContentContext = createContext(false)

/** 浮层挂在所属弹窗内以保留焦点顺序，同时避开正文滚动区的裁切。 */
export function popupHost(anchor: HTMLElement | null) {
  return anchor?.closest(':popover-open, dialog[open], [data-centered-modal]') ?? document.body
}
