import CodeMirror from '@uiw/react-codemirror'
import { python } from '@codemirror/lang-python'
import { EditorView } from '@codemirror/view'
import { pythonEditorTheme } from '@/components/ui/pythonEditorTheme'

const extensions = [python(), pythonEditorTheme, EditorView.lineWrapping]

export default function PythonErrorLine({ code }: { code: string }) {
  return <CodeMirror value={code} theme="none" readOnly editable={false} basicSetup={false} extensions={extensions} />
}
