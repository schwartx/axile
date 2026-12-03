import { expect, test } from 'bun:test'
import { forEachDiagnostic, setDiagnostics } from '@codemirror/lint'
import { Compartment, EditorState, type TransactionSpec } from '@codemirror/state'
import type { EditorView } from '@codemirror/view'
import { connectPython } from './pythonLanguageService'

test('an opted-out analysis session has no language server and keeps trial diagnostics on cleanup', () => {
  const slot = new Compartment()
  let state = EditorState.create({ doc: 'draft', extensions: slot.of([]) })
  const doc = state.doc
  state = state.update(setDiagnostics(state, [
    { from: 0, to: 1, severity: 'error', source: '试跑', message: 'trial error' },
    { from: 1, to: 2, severity: 'error', source: 'ty', message: 'type error' },
  ])).state
  const view = {
    get state() { return state },
    dispatch(...specs: TransactionSpec[]) { state = state.update(...specs).state },
    plugin: () => null,
  } as unknown as EditorView
  const statuses: string[] = []
  const stop = connectPython(view, slot, 'portfolio', status => statuses.push(status), async () => null, undefined, undefined, undefined, false, false)
  expect(statuses).toEqual(['disabled'])
  stop()

  const sources: (string | undefined)[] = []
  forEachDiagnostic(state, diagnostic => sources.push(diagnostic.source))
  expect(sources).toEqual(['试跑'])
  expect(state.doc).toBe(doc)
})
