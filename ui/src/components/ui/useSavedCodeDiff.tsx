import { Fragment, useState } from 'react'
import { diffWordsWithSpace, structuredPatch, type Change } from 'diff'
import { CenteredModal } from '@/components/ui/CenteredModal'

import { usePythonSave } from '@/components/ui/pythonWorkbenchState'
import { useToastStore } from '@/stores/ui'

function inlineChanges(lines: string[]) {
  const parts = new Map<number, Change[]>()
  let index = 0
  while (index < lines.length) {
    if (!lines[index].startsWith('-')) { index++; continue }
    const removed = index
    while (lines[index]?.startsWith('-')) index++
    const added = index
    while (lines[index]?.startsWith('+')) index++
    const pairs = Math.min(added - removed, index - added)
    for (let i = 0; i < pairs; i++) {
      const changes = diffWordsWithSpace(lines[removed + i].slice(1), lines[added + i].slice(1), { maxEditLength: 256 })
      if (!changes?.some(part => !part.added && !part.removed && part.value.trim())) continue
      parts.set(removed + i, changes.filter(part => !part.added))
      parts.set(added + i, changes.filter(part => !part.removed))
    }
  }
  return parts
}

export function savedCodeDiff(before: string | null | undefined, after: string) {
  if (!before?.trim() || before === after) return []
  return structuredPatch('', '', before, after, undefined, undefined, { context: 3 }).hunks
    .map(hunk => ({ ...hunk, inline: inlineChanges(hunk.lines) }))
}

export function useSavedCodeDiff() {
  const [change, setChange] = useState<{ hunks: ReturnType<typeof savedCodeDiff>; undo: () => Promise<void> } | null>(null)
  const operation = usePythonSave()
  const toast = useToastStore(state => state.toast)
  const show = (before: string | null | undefined, after: string, restore: (previous: string) => Promise<void>) => {
    const hunks = savedCodeDiff(before, after)
    operation.clearError()
    setChange(before && hunks.length ? { hunks, undo: () => restore(before) } : null)
  }
  const undo = () => operation.save(Boolean(change), async () => {
    await change!.undo()
    setChange(null)
    toast('已撤销本次代码保存')
  })
  const modal = <CenteredModal open={Boolean(change)} onClose={() => setChange(null)} closeDisabled={operation.saving}
    footer={<div className="flex items-center justify-between gap-3 border-t border-line px-5 py-3">
      {operation.error && <p role="alert" className="text-sm text-warn">{operation.error.message}</p>}
      <button type="button" onClick={() => void undo()} disabled={operation.saving}
        className="ml-auto shrink-0 cursor-pointer rounded-lg border border-line px-3 py-1.5 text-sm text-ink-2 hover:bg-fill focus-visible:outline-accent disabled:opacity-45">
        {operation.saving ? '正在撤销…' : '撤销保存'}
      </button>
    </div>}
    title="已保存的代码变更" widthClassName="w-[860px]" bodyPadding={false}>
    <table className="saved-code-diff w-full border-collapse font-mono text-[13px] leading-6">
      <thead className="sr-only"><tr>{['旧行号', '新行号', '变更', '代码'].map(label => <th key={label}>{label}</th>)}</tr></thead>
      <tbody>{change?.hunks.map(hunk => {
        let oldLine = hunk.oldStart
        let newLine = hunk.newStart
        return <Fragment key={hunk.oldStart}>
          <tr className="bg-fill text-ink-3"><td colSpan={4} className="px-4 py-1">@@ -{hunk.oldLines ? oldLine : oldLine - 1},{hunk.oldLines} +{hunk.newLines ? newLine : newLine - 1},{hunk.newLines} @@</td></tr>
          {hunk.lines.map((line, index) => {
            const sign = line[0]
            if (sign === '\\') return <tr key={index}><td colSpan={4} className="px-4 text-ink-3">文件末尾无换行</td></tr>
            const added = sign === '+'
            const removed = sign === '-'
            const gutter = 'w-[1%] select-none px-2 text-right align-top text-ink-3'
            return <tr key={index} className={added ? 'diff-added' : removed ? 'diff-removed' : ''}>
              <td className={gutter}>{added ? '' : oldLine++}</td>
              <td className={gutter}>{removed ? '' : newLine++}</td>
              <td className="w-[1%] select-none px-2 align-top">{sign}</td>
              <td className="whitespace-pre-wrap wrap-anywhere pr-4">{hunk.inline.get(index)?.map((part, i) => part.added || part.removed
                ? <span key={i} className="diff-edit">{part.value}</span> : part.value) ?? line.slice(1)}</td>
            </tr>
          })}
        </Fragment>
      })}</tbody>
    </table>
  </CenteredModal>
  return { show, modal }
}
