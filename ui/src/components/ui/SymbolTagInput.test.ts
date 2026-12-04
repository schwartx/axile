import { describe, expect, it } from 'bun:test'

import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'

import { SymbolTagInput } from './SymbolTagInput'
import { appendUniqueSymbols, splitSymbols } from './symbolTags'

describe('splitSymbols', () => {
  it('支持 Enter、逗号、中文逗号、空格与批量粘贴', () => {
    expect(splitSymbols('600000.SH, 000001.SZ，AAPL\nMSFT')).toEqual([
      '600000.SH',
      '000001.SZ',
      'AAPL',
      'MSFT',
    ])
  })

  it('忽略空白并保留用户输入的大小写', () => {
    expect(splitSymbols('  600000.SH ,,\n AAPL  ')).toEqual(['600000.SH', 'AAPL'])
  })
})

describe('appendUniqueSymbols', () => {
  it('按原顺序追加并去重', () => {
    expect(appendUniqueSymbols(['600000.SH'], ['AAPL', '600000.SH', 'AAPL'])).toEqual([
      '600000.SH',
      'AAPL',
    ])
  })
})

it('品种控制使用品种联想，普通标签输入框保持原样', () => {
  const props = { id: 'symbols', value: [], placeholder: '输入品种', onChange: () => {} }
  const render = (channel?: string) => renderToStaticMarkup(createElement(SymbolTagInput, { ...props, productControl: channel ? { channel, products: [], onEditing: () => {} } : undefined }))
  expect(render('ctp')).toContain('aria-autocomplete="list"')
  expect(render()).not.toContain('role="combobox"')
})
