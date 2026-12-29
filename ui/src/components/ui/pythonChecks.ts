import { StateEffect } from '@codemirror/state'
import type { Diagnostic } from 'vscode-languageserver-protocol'
import type { ContractDiagnostic } from '@/components/ui/pythonEditorContract'
import { pythonRequestError } from '@/components/ui/pythonQuickFixRequests'

export function diagnosticParts(item: Diagnostic | ContractDiagnostic) {
  const text = typeof item.message === 'string' ? item.message : item.message.value
  const [summary = '', ...details] = text.split('\n\n')
  return { summary, details: details.join('\n\n') }
}

export type CodeProblem = ReturnType<typeof codeProblems>[number]

export function codeProblems(checks: PythonChecks, previous: { key: string; open: boolean }[]) {
  const expanded = new Set(previous.filter(problem => problem.open).map(problem => problem.key))
  // 在错误上方增删代码会改变行号，同一文档内的重复诊断按出现顺序区分。
  const occurrences = new Map<string, number>()
  return [...checks.lsp.diagnostics, ...checks.contract.diagnostics].map(item => {
    const { summary, details } = diagnosticParts(item)
    const line = item.range.start.line + 1
    const source = item.source ?? 'ty'
    const identity = `${source}:${item.code}:${summary}`
    const occurrence = occurrences.get(identity) ?? 0
    occurrences.set(identity, occurrence + 1)
    const key = `${identity}:${occurrence}`
    return { key, line, source, summary, details: details.replace(/^info:[ \t]*/gm, ''), open: !!details && expanded.has(key) }
  })
}

export interface PythonCheckSource {
  status: 'disabled' | 'checking' | 'succeeded' | 'failed'
  diagnostics: (Diagnostic | ContractDiagnostic)[]
  error: Error | null
}
export interface PythonChecks {
  document: string
  version: number
  generation: number
  lsp: PythonCheckSource
  contract: PythonCheckSource
  quickFixError: Error | null
}
/** 快捷键、悬停按钮与后台修复能力查询共用持久错误槽。 */
export const setPythonQuickFixError = StateEffect.define<Error | null>()
export const disabledSource = (): PythonCheckSource => ({ status: 'disabled', diagnostics: [], error: null })
export const checkingSource = (): PythonCheckSource => ({ status: 'checking', diagnostics: [], error: null })
export function checkSource(result: PromiseSettledResult<(Diagnostic | ContractDiagnostic)[]>): PythonCheckSource {
  return result.status === 'fulfilled' ? { status: 'succeeded', diagnostics: result.value, error: null }
    : { status: 'failed', diagnostics: [], error: pythonRequestError(result.reason) }
}
export function checksAreEmpty(checks: PythonChecks | null): boolean {
  return !!checks && (checks.lsp.status === 'succeeded' || checks.lsp.status === 'disabled') && checks.contract.status === 'succeeded' && !checks.lsp.diagnostics.length && !checks.contract.diagnostics.length
}
