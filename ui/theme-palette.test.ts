import { expect, test } from 'bun:test'
import { readFileSync } from 'node:fs'
import { runInNewContext } from 'node:vm'

const html = readFileSync(new URL('./index.html', import.meta.url), 'utf8')
const script = html.match(/<script>([\s\S]*?)<\/script>/)![1]

test.each([undefined, 'cyan', 'wheat', 'mauve', 'unknown'])('首屏独立恢复主题色 %s 和现有偏好', (themePalette) => {
  const localStorage = new Map([
    ['axile-theme', 'dark'],
    ['axile-accessibility', JSON.stringify({ themePalette, marketPalette: 'monochrome', enhancedContrast: true })],
  ])
  const enabled = new Set<string>()
  const classList = { toggle: (name: string, on: boolean) => on ? enabled.add(name) : enabled.delete(name) }
  runInNewContext(script, {
    location: new URL('http://localhost'),
    document: { documentElement: { classList } },
    localStorage: {
      getItem: localStorage.get.bind(localStorage),
      setItem: localStorage.set.bind(localStorage),
      removeItem: localStorage.delete.bind(localStorage),
    },
  })
  const expected = ['dark', 'contrast-more', 'market-monochrome', 'direction-markers']
  if (themePalette === 'wheat' || themePalette === 'mauve') expected.push(`palette-${themePalette}`)
  expect(enabled).toEqual(new Set(expected))
})
