// 历史技术详情有时在说明之后附带一个 Python 字典。只转换能无歧义读作 JSON 的字面量。
export function historicalDiagnostic(text: string) {
  const source = text.trimStart()
  let start = 0
  if (!source.startsWith('{') && !source.startsWith('[')) {
    const match = /[;；:：]\s*(?=\{)/.exec(source)
    if (!match) return
    start = match.index + match[0].length
  }
  const literal = source.slice(start)
  const tokens = /"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|\b(?:True|False|None)\b/g
  try {
    const normalized = literal.replace(tokens, token => {
      if (token.startsWith('"')) return token
      if (token.startsWith("'")) {
        // 遇到 Python 专有转义时保留整段原文。
        if (token.includes('\\')) throw new Error('escaped Python string')
        return JSON.stringify(token.slice(1, -1))
      }
      return token === 'True' ? 'true' : token === 'False' ? 'false' : 'null'
    })
    const structured: unknown = JSON.parse(normalized)
    if (structured && typeof structured === 'object') {
      return { structured, prefix: source.slice(0, start).trim().replace(/[;；:：]$/, '').trim() }
    }
  } catch { /* 普通文本、不完整或非 JSON 字面量沿用原文。 */ }
}
