// Native tracebacks also contain framework frames below the user's import.
// Extract only our virtual filenames. The complete traceback stays authoritative.
const scripts = {
  portfolio: '目标函数',
  notification: '通知函数',
  fetch_quotes: '行情函数',
}

export interface DiagnosticEditor {
  script: keyof typeof scripts
  revealLine: (line: number) => void
  errorLine?: number | null
}

export function pythonException(traceback: string) {
  const lines = traceback.trimEnd().split('\n')
  const start = lines.lastIndexOf('Traceback (most recent call last):')
  let frame
  for (let i = start + 1; i < lines.length; i++) {
    const match = /^  File "<(portfolio|notification|fetch_quotes)>", line (\d+)(?:, in .*)?$/.exec(lines[i])
    if (match) {
      const script = match[1] as keyof typeof scripts
      const code = lines[i + 1]?.startsWith('    ') ? lines[i + 1].slice(4) : ''
      frame = { script, label: scripts[script], line: Number(match[2]), code }
    }
    // Exception notes and multi-line messages follow the exception type.
    if (/^\S/.test(lines[i])) {
      const error = /^([\w.]+)(?:: (.*))?$/.exec(lines[i])
      if (error) return { traceback, frame, type: error[1], message: [error[2], ...lines.slice(i + 1)].join('\n').trim() }
      break
    }
  }
  return { traceback, frame, type: 'Python 异常', message: '' }
}
