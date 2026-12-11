import { expect, test } from 'bun:test'
import { savedCodeDiff } from './useSavedCodeDiff'

test('first save and unchanged saves have no diff', () => {
  expect(savedCodeDiff(null, 'code')).toEqual([])
  expect(savedCodeDiff('code', 'code')).toEqual([])
})

test('distant edits have separate hunks and three context lines', () => {
  const old = Array.from({ length: 20 }, (_, i) => String(i)).join('\n') + '\n'
  const hunks = savedCodeDiff(old, old.replace('0\n', 'one\n').replace('19\n', 'end\n'))
  expect(hunks.map(h => h.oldStart)).toEqual([1, 17])
  expect(hunks[0].lines).toEqual(['-0', '+one', ' 1', ' 2', ' 3'])
})

test('replacement highlights only the changed words on each side', () => {
  const [hunk] = savedCodeDiff('return old_name\n', 'return new_name\n')
  expect(hunk.inline.get(0)?.filter(part => part.removed).map(part => part.value)).toEqual(['old_name'])
  expect(hunk.inline.get(1)?.filter(part => part.added).map(part => part.value)).toEqual(['new_name'])
})
