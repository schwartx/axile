import { expect, test } from 'bun:test'
import { spawnSync } from 'node:child_process'

test('未添加的输入保持局部状态，校验气泡随修改收起，仅网络错误提供重试', () => {
  const script = `
    import { expect, mock } from 'bun:test';
    const ui = ${JSON.stringify(new URL('../../', import.meta.url).pathname)};
    const states = [], dependencies = [], cleanups = [], effects = []; let at = 0;
    globalThis.requestAnimationFrame = () => 0;
    globalThis.cancelAnimationFrame = () => {};
    mock.module('react', () => ({
      useState(initial) { const i = at++; if (!(i in states)) states[i] = initial;
        return [states[i], value => { states[i] = typeof value === 'function' ? value(states[i]) : value }]; },
      useRef: () => ({ current: null }),
      useEffect(effect, next) { const i = at++; const previous = dependencies[i];
        if (!previous || next.some((value, j) => value !== previous[j])) {
          effects.push(() => { cleanups[i]?.(); cleanups[i] = effect() }); dependencies[i] = next;
        }
      },
    }));
    const jsx = (type, props) => ({ type, props });
    mock.module('react/jsx-runtime', () => ({ jsx, jsxs: jsx }));
    mock.module('react/jsx-dev-runtime', () => ({ jsxDEV: jsx }));
    mock.module('lucide-react', () => ({ Check() {}, Plus() {}, Trash2() {}, LoaderCircle() {} }));
    mock.module(ui + 'components/ui/Tooltip.tsx', () => ({ Tooltip: 'Tooltip' }));
    const { ApiError } = await import(ui + 'lib/api/client.ts');
    let networkFailed = true;
    mock.module(ui + 'lib/api/system.ts', () => ({ validateAlgorithmScope: async (_, code) => {
      if (code === 'f') throw new ApiError(422, '未识别品种 f');
      if (code === 'rb' && networkFailed) throw new TypeError('Failed to fetch');
      return { code: 'SHFE.' + code };
    } }));
    const { AlgorithmScopePicker } = await import(ui + 'features/account/AlgorithmScopePicker.tsx');
    const added = [], products = []; let selected = '';
    function all(node) { return Array.isArray(node) ? node.flatMap(all) : node?.props
      ? [node, ...all(node.props.children), ...all(node.props.content), ...all(node.props.trailing)] : [] }
    let nodes;
    function render() { at = 0; nodes = all(AlgorithmScopePicker({ channel: 'ctp',
      capability: { pattern: '[a-z]+', example: 'ag', description: '期货品种代码' },
      products, value: selected, onAdd: code => { added.push(code); products.push(code); selected = code }, onChange() {},
    })); for (const effect of effects.splice(0)) effect(); }
    const input = () => nodes.find(n => n.type === 'input');
    const bubble = () => nodes.find(n => n.type === 'Tooltip');
    const add = () => nodes.find(n => n.type === 'button' && n.props['aria-label'] === '确认添加品种');
    const form = () => nodes.find(n => n.props.id === 'algorithm-product-form');
    const trigger = () => nodes.find(n => n.props['aria-controls'] === 'algorithm-product-form');
    const open = () => { nodes.find(n => n.props['aria-controls'] === 'algorithm-product-form').props.onClick(); render(); };
    const enter = value => { input().props.onChange({ target: { value } }); render(); };
    const settle = async () => { await Bun.sleep(350); render(); };
    render(); expect(form().props['aria-hidden']).toBe(true); open();
    expect(nodes.find(n => n.props['aria-label'] === '调仓算法范围').props.className).toContain('flex-wrap');
    expect(trigger()).toBeUndefined();
    expect(bubble().props.open).toBe(false);
    expect(nodes.find(n => n.props['aria-label'] === '删除 ag 的品种配置')).toBeUndefined();
    expect(form().props['aria-hidden']).toBe(false); enter('f');
    expect(bubble().props.open).toBe(false);
    expect(add().props['aria-busy']).toBe(true);
    expect(add().props.disabled).toBe(true);
    await settle();
    expect(bubble().props.open).toBe(true);
    expect(input().props['aria-invalid']).toBe(true);
    expect(nodes.find(n => n.props.id === 'algorithm-code-status').props.children).toBe('');
    expect(nodes.find(n => n.type === 'button' && n.props.children === '重试')).toBeUndefined();
    add().props.onClick(); expect(added).toEqual([]);
    enter('ag'); expect(bubble().props.open).toBe(false);
    await settle(); expect(add().props.disabled).toBe(false);
    add().props.onClick(); render();
    expect(added).toEqual(['SHFE.ag']); expect(input().props.value).toBe('');
    expect(form().props['aria-hidden']).toBe(true);
    const selectedButton = () => nodes.find(n => n.props['aria-pressed'] === true);
    expect(selectedButton().props.children[0].props.children).toBe('ag');
    open(); enter('rb'); await settle();
    expect(bubble().props.open).toBe(true);
    const retry = nodes.find(n => n.type === 'button' && n.props.children === '重试');
    expect(retry).toBeDefined(); networkFailed = false; retry.props.onClick(); render();
    await settle(); expect(bubble().props.open).toBe(false); expect(add().props.disabled).toBe(false);
    expect(added).toEqual(['SHFE.ag']);
    input().props.onKeyDown({ key: 'Escape', preventDefault() {}, stopPropagation() {} }); render();
    expect(form().props['aria-hidden']).toBe(true); expect(input().props.value).toBe('');
    expect(trigger().props['aria-expanded']).toBe(false); expect(added).toEqual(['SHFE.ag']);
    open(); enter('rb'); await settle(); add().props.onClick(); render();
    expect(added).toEqual(['SHFE.ag', 'SHFE.rb']); expect(trigger().props['aria-expanded']).toBe(false);
    expect(selectedButton().props.children[0].props.children).toBe('rb');
    for (const cleanup of cleanups) cleanup?.();
  `
  const result = spawnSync(process.execPath, ['-e', script], {
    cwd: new URL('../../../', import.meta.url), encoding: 'utf8', timeout: 10_000,
  })
  expect(result.status, result.stderr || String(result.error)).toBe(0)
})
