import { useLayoutEffect, useRef, useState } from 'react'
import { useLocation, useSearchParams } from 'react-router'

/** 输入框即时更新。停笔、移出输入框或切换其他条件时，用整组条件替换当前地址。 */
export function useJournalFilters() {
  const [params, setParams] = useSearchParams()
  const location = useLocation()
  const [draft, setDraft] = useState<URLSearchParams | null>(null)
  const submitted = useRef<URLSearchParams | null>(null)
  const timer = useRef<number | undefined>(undefined)

  useLayoutEffect(() => {
    const sent = submitted.current
    submitted.current = null
    if (sent && sent.toString() === params.toString()) {
      // 路由提交期间可能已经有了后续按键。
      setDraft(current => current === sent ? null : current)
    } else {
      window.clearTimeout(timer.current)
      timer.current = undefined
      setDraft(null)
    }
  }, [location.key, params])
  useLayoutEffect(() => () => window.clearTimeout(timer.current), [])

  const submit = (next: URLSearchParams) => {
    window.clearTimeout(timer.current)
    timer.current = undefined
    submitted.current = next
    setParams(next, { replace: true, preventScrollReset: true, viewTransition: false })
  }
  const change = (next: URLSearchParams, typing: boolean) => {
    setDraft(next)
    if (!typing) return submit(next)
    window.clearTimeout(timer.current)
    timer.current = window.setTimeout(() => submit(next), 200)
  }
  const flush = () => {
    if (draft && timer.current !== undefined) submit(draft)
  }
  return { params, input: draft ?? params, change, flush }
}
