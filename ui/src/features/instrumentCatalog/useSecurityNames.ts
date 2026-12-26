import { useCallback, useEffect, useState } from 'react'
import { apiSend } from '@/lib/api/client'

export const securitiesPath = '/instrument-catalog/securities'
export const securitiesChanged = 'axile:securities-changed'

export interface Security {
  symbol: string
  sec_name: string
  sec_type1: number
  board: number
  price_tick: number
  trade_n: number
}

export function useSecurityNames(symbols: (string | null | undefined)[]) {
  const key = [...new Set(symbols.filter(s => s && /^\d{6}\.(SH|SZ|BJ)$/.test(s)))].sort().join(',')
  const [rows, setRows] = useState<Record<string, Security>>({})
  useEffect(() => {
    if (!key) return
    let request: AbortController | undefined
    const refresh = async () => {
      request?.abort()
      request = new AbortController()
      const { signal } = request
      const codes = key.split(',')
      const result: Record<string, Security> = {}
      try {
        for (let i = 0; i < codes.length; i += 1000) {
          Object.assign(result, await apiSend('POST', securitiesPath + '/lookup', { symbols: codes.slice(i, i + 1000) }, signal))
        }
        if (!signal.aborted) setRows(result)
      } catch {
        // 名称不可用时仍显示原始代码。
        if (!signal.aborted) setRows({})
      }
    }
    void refresh()
    window.addEventListener(securitiesChanged, refresh)
    return () => { request?.abort(); window.removeEventListener(securitiesChanged, refresh) }
  }, [key])
  return useCallback((code?: string | null) => {
    if (!code) return '—'
    return rows[code]?.sec_name ? code + ' ' + rows[code].sec_name : code
  }, [rows])
}
