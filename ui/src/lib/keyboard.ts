/** 将浏览器的导航、缩放等组合键留给浏览器。Shift 仍可用于步进或扩展选区。 */
export function hasShortcutModifier(event: Pick<KeyboardEvent, 'altKey' | 'ctrlKey' | 'metaKey'>) {
  return event.altKey || event.ctrlKey || event.metaKey
}

/** 部分输入法在组字结束的按键上已清除 isComposing，但仍报告 229。 */
export function isCompositionKey(event: Pick<KeyboardEvent, 'isComposing' | 'keyCode'>) {
  return event.isComposing || event.keyCode === 229
}
