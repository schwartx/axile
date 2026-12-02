import { apiGet, apiSend } from '@/lib/api/client'

export interface Product { code: string; name: string }
export interface ContractSpec {
  exchange: string
  symbol: string
  product_code: string
  product_name: string
  kind: string
  multiplier: number
  tick: number
  expiry: string
  source: string
}

export interface CatalogPage { rows: ContractSpec[]; page: number; page_size: number; total: number; group_total: number }
export interface CatalogSearch { data: Pick<ContractSpec, 'symbol' | 'exchange'>[]; download_product: Product | null }
type Download = { source: 'ctp' | 'tq'; account_id: number; products: string[] }

const path = '/instrument-catalog'
export const getProducts = (signal: AbortSignal) => apiGet<Product[]>(`${path}/products`, signal)
export const getCatalogPage = (search: string, page: number, signal: AbortSignal) =>
  apiGet<CatalogPage>(`${path}/entries?${new URLSearchParams({ search, page: String(page) })}`, signal)
export const searchSavedFutures = (prefix: string, signal: AbortSignal) =>
  apiGet<CatalogSearch>(`${path}/search?${new URLSearchParams({ prefix })}`, signal)
export const deleteCatalogEntry = (row: ContractSpec) =>
  apiSend<{ deleted: boolean }>('DELETE', `${path}/entries/${encodeURIComponent(row.exchange)}/${encodeURIComponent(row.symbol)}`)
export const downloadSpecs = (request: Download) =>
  apiSend<{ added: number; updated: number; kept: number; missing: string[] }>('POST', `${path}/download`, request)

export const contractKey = (row: ContractSpec) => `${row.exchange}.${row.symbol}`
