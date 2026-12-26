/** 侧栏与工作台的布局偏好可选；禁用站点存储时，读取 localStorage 本身就可能抛错。 */
export function readLayoutPreference(key: string): string | null {
  if (typeof window === 'undefined') return null
  try { return window.localStorage.getItem(key) }
  catch { return null }
}

/** 布局由组件状态驱动，写入失败时本页仍可继续拖动或折叠。 */
export function saveLayoutPreference(key: string, value: number | boolean) {
  try { window.localStorage.setItem(key, String(value)) }
  catch { /* 仅保留本页的布局。 */ }
}
