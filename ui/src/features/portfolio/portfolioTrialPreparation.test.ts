import { expect, test } from 'bun:test'
import { spawnSync } from 'node:child_process'

const ui = new URL('../../', import.meta.url).pathname
const hooks = `
  import { mock, expect } from 'bun:test';
  const slots = []; let at = 0;
  mock.module('react', () => ({
    useState(initial) { const i = at++; if (!(i in slots)) slots[i] = typeof initial === 'function' ? initial() : initial;
      return [slots[i], value => { slots[i] = typeof value === 'function' ? value(slots[i]) : value }]; },
    useRef(initial) { const i = at++; return slots[i] ??= { current: initial }; },
    useCallback: fn => fn, useEffect() {}, useId: () => 'leverage',
  }));
  const simulation = { account: { total_asset: 1000000, available_cash: 900000, market_value: 100000, currency: 'CNY', positions: [] }, quotes: [], long_leverage: 1, short_leverage: 1 };
  const simulationState = { accounts: {}, save(channel, value) { this.accounts = { ...this.accounts, [channel]: value }; } };
  mock.module(${JSON.stringify(ui + 'stores/simulationAccounts.ts')}, () => ({ useSimulationAccounts: select => select(simulationState) }));
  mock.module(${JSON.stringify(ui + 'features/portfolio/SimulationAccountModal.tsx')}, () => ({ SimulationAccountModal: 'SimulationAccountModal' }));
`
function check(script: string) {
  const result = spawnSync(process.execPath, ['-e', script], { cwd: new URL('../../../', import.meta.url), encoding: 'utf8', timeout: 10_000 })
  if (result.status !== 0) throw new Error(result.stderr || String(result.error))
  expect(result.status).toBe(0)
}

test('杠杆只写改动字段，重复点击不重复提交，取消和失败保留正确状态，天勤试跑可选行情来源', () => {
  check(hooks + `
    const ui = ${JSON.stringify(ui)};
    const jsx = (type, props) => ({ type, props });
    mock.module('lucide-react', () => ({ Settings: 'Settings' }));
    mock.module('react/jsx-runtime', () => ({ jsx, jsxs: jsx, Fragment: 'Fragment' }));
    mock.module('react/jsx-dev-runtime', () => ({ jsxDEV: jsx, Fragment: 'Fragment' }));
    for (const [path, name] of [
      ['components/ui/ErrorNotice.tsx', 'ErrorNotice'],
      ['components/ui/OverflowText.tsx', 'OverflowText'], ['components/ui/InkRewrite.tsx', 'InkRewrite'],
      ['components/ui/Select.tsx', 'Select'], ['features/account/LeverageInput.tsx', 'LeverageInput'],
      ['features/account/AccountConnectionStatus.tsx', 'AccountConnectionStatus'],
    ]) mock.module(ui + path, () => ({ [name]: name }));
    const channel = { ui: { show_short_leverage: true }, leverage: { min: 0, max: 5, step: 0.5 }, defaults: { long_leverage: 1, short_leverage: 1 } };
    const ctp = { ...channel, channel: 'ctp', independent_market_data: true };
    const tq = { ...channel, channel: 'tq', independent_market_data: true };
    mock.module(ui + 'stores/channels.ts', () => ({
      useChannelDescriptor: () => channel, useChannelCatalogStore: select => select({ channels: [ctp, tq] }),
    }));
    const domain = { accounts: [{ account_id: 7, name: 'demo', long_leverage: 3, short_leverage: 2 }] };
    const useDomainStore = select => select(domain);
    useDomainStore.setState = update => Object.assign(domain, update(domain));
    useDomainStore.getState = () => ({ ...domain, refreshAccounts: async () => {} });
    mock.module(ui + 'stores/domain.ts', () => ({ useDomainStore }));
    mock.module(ui + 'stores/liveConnection.ts', () => ({ useAccountConnection() {}, useLiveConnection() {} }));
    mock.module(ui + 'stores/connectionAlerts.ts', () => ({ useConnectionAlerts: {} }));
    mock.module(ui + 'features/account/useConnectionFeedback.ts', () => ({ useConnectionFeedback() {} }));
    mock.module(ui + 'features/dashboard/display.ts', () => ({ channelLabel() {} }));
    const patches = []; let finish; let fail = false;
    mock.module(ui + 'lib/api/accounts.ts', () => ({ updateAccount: async (id, patch) => {
      expect(id).toBe(7); patches.push(patch);
      if (fail) throw new Error('保存失败');
      await new Promise(resolve => { finish = resolve });
      return { ...domain.accounts[0], ...patch, algorithm: null, empty_positions_algorithm: null };
    } }));
    const { AccountLeverageControl, PortfolioTrialAccounts } = await import(ui + 'features/portfolio/PortfolioTrialAccounts.tsx');
    const changes = [];
    let selectedAccount = domain.accounts[0];
    const render = () => { at = 0; return AccountLeverageControl({ account: selectedAccount === null ? null : domain.accounts[0], disabled: false, onLeverageChange: (id, value, invalid) => changes.push([id, value, invalid]) }) };
    function all(node) { return Array.isArray(node) ? node.flatMap(all) : node?.props ? [node, ...all(node.props.children), ...all(node.props.footer)] : [] }
    let nodes;
    const refresh = () => { nodes = all(render()) };
    const button = label => nodes.find(n => n.type === 'button' && (n.props.children === label || n.props['aria-label'] === label || n.props.children?.props?.text === label));
    const input = suffix => nodes.find(n => n.type === 'LeverageInput' && n.props.id.endsWith(suffix));
    refresh();
    expect(input('-long').props.value).toBe('3');
    expect(nodes.some(n => n.type === 'CenteredModal')).toBe(false);
    input('-long').props.onChange('-1'); refresh();
    expect(button('保存到账户').props.disabled).toBe(true);
    button('保存到账户').props.onClick(); await new Promise(setImmediate); expect(patches).toHaveLength(0);
    input('-long').props.onChange('4'); refresh(); input('-short').props.onChange('0'); refresh();
    expect(patches).toHaveLength(0);
    expect(changes.at(-1)).toEqual([7, { long_leverage: 4, short_leverage: 0 }, false]);
    button('保存到账户').props.onClick(); button('保存到账户').props.onClick(); refresh();
    expect(patches).toEqual([{ long_leverage: 4, short_leverage: 0 }]);
    expect(nodes.find(n => n.type === 'fieldset').props.disabled).toBe(true);
    finish(); await new Promise(setImmediate); refresh();
    expect(domain.accounts[0].long_leverage).toBe(4); expect(domain.accounts[0].short_leverage).toBe(0);
    expect(input('-long').props.value).toBe('4');
    expect(changes.at(-1)).toEqual([7, null, false]);
    input('-long').props.onChange('2'); refresh();
    button('还原').props.onClick(); refresh(); expect(patches).toHaveLength(1);
    expect(input('-long').props.value).toBe('4');
    input('-long').props.onChange('3.5'); refresh(); fail = true;
    button('保存到账户').props.onClick(); await new Promise(setImmediate); refresh();
    expect(input('-long').props.value).toBe('3.5');
    expect(changes.at(-1)).toEqual([7, { long_leverage: 3.5, short_leverage: 0 }, false]);
    expect(nodes.find(n => n.type === 'ErrorNotice').props.error.message).toBe('保存失败');
    button('还原').props.onClick(); refresh(); fail = false; channel.ui.show_short_leverage = false;
    input('-long').props.onChange('2'); refresh();
    expect(nodes.filter(n => n.type === 'LeverageInput')).toHaveLength(1);
    button('保存到账户').props.onClick(); finish(); await new Promise(setImmediate); refresh();
    expect(patches.at(-1)).toEqual({ long_leverage: 2 });
    const savedCount = patches.length;
    selectedAccount = null; channel.ui.show_short_leverage = true; refresh();
    expect(input('-long').props.value).toBe('1'); expect(input('-short').props.value).toBe('1');
    expect(button('保存到账户')).toBeUndefined();
    input('-long').props.onChange('2.5'); refresh(); input('-short').props.onChange('0'); refresh();
    expect(changes.at(-1)).toEqual([null, { long_leverage: 2.5, short_leverage: 0 }, false]);
    button('还原').props.onClick(); refresh();
    expect(input('-long').props.value).toBe('1'); expect(input('-short').props.value).toBe('1');
    expect(changes.at(-1)).toEqual([null, null, false]);
    expect(patches).toHaveLength(savedCount);

    slots.length = 0;
    const ctpAccount = { account_id: 41, name: 'CTP', trade_channel: 'ctp' };
    const tqAccount = { account_id: 42, name: '天勤', trade_channel: 'tq' };
    const props = { accounts: [ctpAccount, { ...tqAccount, archived_at: '2026-11-01' }],
      accountId: null, simulationChannel: tq, simulationAccount: simulation };
    const renderTrial = () => { at = 0; return PortfolioTrialAccounts(props); };
    const find = (node, predicate) => Array.isArray(node) ? node.flatMap(child => find(child, predicate))
      : node?.props ? [...(predicate(node) ? [node] : []), ...find(node.props.children, predicate)] : [];
    find(renderTrial(), node => node.type === 'button')[0].props.onClick();
    const sources = () => find(renderTrial(), node => node.type === 'SimulationAccountModal')[0].props.sources;
    expect(sources()).toEqual([ctpAccount]);
    props.accounts = [ctpAccount, tqAccount];
    expect(sources()).toEqual([tqAccount]);
    tq.independent_market_data = false;
    expect(sources()).toEqual([ctpAccount]);

  `)
})

test('连接和草稿状态约束全部试跑入口，连接就绪不自动运行，杠杆改动使旧结果过期', () => {
  check(hooks + `
    const ui = ${JSON.stringify(ui)};
    const domain = { accounts: [{ account_id: 7, market: '期货', long_leverage: 3, short_leverage: 2 }] };
    const channels = [{ channel: 'ctp', market: 'ctp', portfolio: { market_label: '期货' }, simulation_account: simulation }];
    const connection = { status: 'unknown' }; const operation = { pending: null };
    mock.module(ui + 'stores/domain.ts', () => ({ useDomainStore: select => select(domain) }));
    mock.module(ui + 'stores/channels.ts', () => ({ useChannelCatalogStore: select => select({ channels }) }));
    mock.module(ui + 'stores/liveConnection.ts', () => ({ useAccountConnection: () => connection }));
    mock.module(ui + 'stores/connectionOperations.ts', () => ({ useConnectionOperation: () => operation }));
    const requests = [];
    mock.module(ui + 'lib/api/portfolios.ts', () => ({ validateCustomCalc: async body => { requests.push(body); return { valid: true, target: { A: body.leverage_overrides?.long_leverage ?? 1 } } } }));
    const { useCustomCalcValidation } = await import(ui + 'features/portfolio/useCustomCalcValidation.ts');
    const render = () => { at = 0; return useCustomCalcValidation('return {}', 'ctp') };
    let trial = render(); let calls = 0;
    const execute = async () => { calls++; return { valid: true, target: { A: 1 } } };
    expect(trial.accountId).toBe(7);
    expect(trial.canRun).toBe(false); await trial.run(execute); expect(calls).toBe(0);
    connection.status = 'disconnected'; trial = render();
    expect(trial.canRun).toBe(false); await trial.run(execute); expect(calls).toBe(0);
    connection.status = 'ready'; trial = render(); expect(calls).toBe(0);
    expect(trial.canRun).toBe(true); await trial.run(execute); trial = render();
    expect(calls).toBe(1); expect(trial.stale).toBe(false);
    domain.accounts[0].long_leverage = 4; trial = render(); expect(trial.stale).toBe(true);
    trial.setLeverageDraft(7, { long_leverage: 4, short_leverage: 0 }, false); trial = render();
    expect(trial.canRun).toBe(true); await trial.run(); trial = render();
    expect(requests).toHaveLength(1); expect(requests[0].leverage_overrides).toEqual({ long_leverage: 4, short_leverage: 0 });
    expect(trial.stale).toBe(false);
    domain.accounts[0].short_leverage = 0; trial.setLeverageDraft(7, null, false); trial = render();
    expect(trial.stale).toBe(false);
    trial.setLeverageDraft(7, { long_leverage: 5, short_leverage: 0 }, false); trial = render(); expect(trial.stale).toBe(true);
    trial.setLeverageDraft(7, null, true); trial = render();
    expect(trial.canRun).toBe(false); await trial.run(execute); expect(calls).toBe(1);
    trial.setAccountId(null); trial = render(); expect(trial.canRun).toBe(true);
    trial.setLeverageDraft(null, { long_leverage: 2.5, short_leverage: 0 }, false); trial = render();
    await trial.run(); trial = render();
    expect(requests.at(-1).account_id).toBeNull();
    expect(requests.at(-1).simulation_channel).toBe('ctp');
    expect(requests.at(-1).simulation_account).toEqual(simulation);
    expect(requests.at(-1).leverage_overrides).toBeUndefined();
    expect(trial.stale).toBe(false);
    simulationState.save('ctp', { ...simulation, account: { ...simulation.account, total_asset: 2000000 } });
    trial = render(); expect(trial.stale).toBe(true);
    await trial.run(); trial = render(); expect(trial.stale).toBe(false);
    channels.push({ channel: 'tq', market: 'ctp', portfolio: { market_label: '期货' }, simulation_account: simulation });
    trial.setSimulationChannel('tq'); trial = render(); expect(trial.stale).toBe(true);
    await trial.run(); expect(requests.at(-1).simulation_channel).toBe('tq');
    trial.setSimulationChannel('ctp'); trial = render();
    expect(trial.simulationAccount.account.total_asset).toBe(2000000);
    trial.setAccountId(7); trial = render(); expect(trial.canRun).toBe(false);
    trial.setLeverageDraft(7, null, false); operation.pending = 'reconnect'; trial = render();
    expect(trial.canRun).toBe(false); await trial.run(execute); expect(calls).toBe(1);
    operation.pending = null; trial = render(); expect(trial.canRun).toBe(true);
  `)
})

test('默认优先使用同市场的当前账户，其次使用绑定账户，保留用户手动选择', () => {
  check(hooks + `
    const ui = ${JSON.stringify(ui)};
    const domain = { accounts: null };
    const catalog = { channels: null };
    mock.module(ui + 'stores/domain.ts', () => ({ useDomainStore: select => select(domain) }));
    mock.module(ui + 'stores/channels.ts', () => ({ useChannelCatalogStore: select => select(catalog) }));
    mock.module(ui + 'stores/liveConnection.ts', () => ({ useAccountConnection: () => ({ status: 'ready' }) }));
    mock.module(ui + 'stores/connectionOperations.ts', () => ({ useConnectionOperation: () => ({ pending: null }) }));
    const requests = [];
    mock.module(ui + 'lib/api/portfolios.ts', () => ({ validateCustomCalc: async body => {
      requests.push(body); return { valid: true, target: { A: 1 } };
    } }));
    const { useCustomCalcValidation } = await import(ui + 'features/portfolio/useCustomCalcValidation.ts');
    let portfolioId = 9; let market; let activeAccountId = 9;
    const render = () => { at = 0; return useCustomCalcValidation('return {}', market, portfolioId, activeAccountId) };
    let trial = render(); expect(trial.accountId).toBeNull();
    market = '期货';
    catalog.channels = [{ channel: 'ctp', market: 'ctp', portfolio: { market_label: '期货' },
      simulation_account: simulation, defaults: { long_leverage: 1, short_leverage: 1 } }];
    trial = render(); expect(trial.canRun).toBe(false);
    domain.accounts = [
      { account_id: 6, market: 'stock', trade_channel: 'gm', portfolio_id: 9 },
      { account_id: 5, market: '期货', trade_channel: 'ctp', archived_at: '2026-11-01' },
      { account_id: 7, market: '期货', trade_channel: 'ctp', portfolio_id: null },
      { account_id: 8, market: 'ctp', trade_channel: 'ctp', portfolio_id: 9 },
      { account_id: 9, market: '期货', trade_channel: 'ctp', portfolio_id: 9 },
      { account_id: 10, market: '期货', trade_channel: 'ctp', portfolio_id: 10 },
    ];
    trial = render(); expect(trial.accountId).toBe(9);
    expect(requests).toHaveLength(0);
    await trial.run(); expect(requests.at(-1).account_id).toBe(9);
    activeAccountId = 6; trial = render(); expect(trial.accountId).toBe(8);
    activeAccountId = 5; trial = render(); expect(trial.accountId).toBe(8);
    activeAccountId = 7; trial = render(); expect(trial.accountId).toBe(7);
    activeAccountId = 9;
    trial.setSimulationChannel('ctp'); trial = render(); expect(trial.accountId).toBeNull();
    domain.accounts = domain.accounts.map(account => ({ ...account }));
    activeAccountId = 8;
    trial = render(); expect(trial.accountId).toBeNull();
    await trial.run(); expect(requests.at(-1).account_id).toBeNull();
    expect(requests.at(-1).simulation_channel).toBe('ctp');
    trial.setAccountId(7); trial = render(); expect(trial.accountId).toBe(7);
    trial = render(); expect(trial.accountId).toBe(7);
    activeAccountId = null;
    portfolioId = 10; trial = render(); expect(trial.accountId).toBe(10);
    portfolioId = 11; trial = render(); expect(trial.accountId).toBe(7);
    domain.accounts = domain.accounts.filter(account => account.account_id < 7);
    trial = render(); expect(trial.accountId).toBeNull();
    expect(trial.canRun).toBe(true);
    trial.setAccountId(null);
    domain.accounts.push({ account_id: 11, market: '期货', trade_channel: 'ctp', portfolio_id: 11 });
    trial = render(); expect(trial.accountId).toBeNull();
  `)
})

test('候选账户不撑开列表，模拟账户显示配置入口且不出现连接控件', () => {
  check(`
    import { mock, expect } from 'bun:test';
    import { createElement } from 'react';
    import { renderToStaticMarkup } from 'react-dom/server';
    const ui = ${JSON.stringify(ui)};
    const { useDomainStore } = await import(ui + 'stores/domain.ts');
    const { useChannelCatalogStore } = await import(ui + 'stores/channels.ts');
    const { useLiveConnection } = await import(ui + 'stores/liveConnection.ts');
    const accounts = Array.from({ length: 15 }, (_, i) => ({ account_id: i + 1, name: '候选账户' + i,
      market: '期货', trade_channel: 'ctp', portfolio_id: 9, long_leverage: 3, short_leverage: 0 }));
    accounts.push(
      { account_id: 16, name: '期货信号', market: '期货', trade_channel: 'rebalance_signal', portfolio_id: 9, long_leverage: 4, short_leverage: 2 },
      { account_id: 17, name: 'A股信号', market: 'A股', trade_channel: 'rebalance_signal', portfolio_id: 9, long_leverage: 3, short_leverage: 0 },
    );
    const channel = { channel: 'ctp', label: '天勤', market: 'ctp', portfolio: { market_label: '期货' },
      ui: { show_short_leverage: true }, defaults: { long_leverage: 1, short_leverage: 1 } };
    const stock = { channel: 'gm', market: 'ashare', portfolio: { market_label: 'A股' }, ui: { show_short_leverage: false } };
    const signal = { channel: 'rebalance_signal', label: '调仓信号', ui: { show_short_leverage: false },
      defaults: { long_leverage: 1, short_leverage: 1 }, leverage: { min: 0, max: 125, step: 0.1 } };
    function seed(store, data) { store.setState(data); Object.assign(store.getInitialState(), data) }
    seed(useDomainStore, { accounts });
    seed(useChannelCatalogStore, { channels: [channel, stock, signal] });
    seed(useLiveConnection, { connected: true, frames: { 1: { status: 'ready', observed_at: null, error: null } } });
    const { PortfolioTrialAccounts } = await import(ui + 'features/portfolio/PortfolioTrialAccounts.tsx');
    const simulation = { account: { total_asset: 1000000, currency: 'CNY', positions: [] }, quotes: [], long_leverage: 1, short_leverage: 1 };
    const render = accountId => renderToStaticMarkup(createElement(PortfolioTrialAccounts, {
      accounts, accountId, portfolioId: 9, onSelect() {}, onLeverageChange() {}, disabled: false,
      simulationChannels: [channel], simulationChannel: channel, simulationAccount: simulation, onSimulationSelect() {},
    }));
    const html = render(1);
    expect(html).toContain('候选账户0');
    expect(html).not.toContain('候选账户1');
    expect(html.match(/role="spinbutton"/g)).toHaveLength(2);
    expect(html).toContain('aria-valuenow="0"');
    expect(html).not.toContain('role="dialog"');
    expect(html).toContain('已连接');
    expect(html).toContain('rounded-chip bg-fill');
    expect(html).not.toContain('天勤 · 期货');
    expect(html).toContain('h-7 rounded-md');
    for (const action of ['减少 1 倍杠杆', '增加 1 倍杠杆', '减少 0.1 倍杠杆', '增加 0.1 倍杠杆']) {
      expect(html.split('aria-label="' + action + '"')).toHaveLength(3);
    }
    expect(html).toContain('role="switch"');
    expect(html).toContain('aria-checked="true"');
    expect(html).toContain('查看连接详情');
    const futuresSignal = render(16);
    expect(futuresSignal.match(/role="spinbutton"/g)).toHaveLength(2);
    expect(futuresSignal).toContain('aria-valuenow="4"');
    expect(futuresSignal).toContain('aria-valuenow="2"');
    expect(futuresSignal).not.toContain('role="switch"');
    const stockSignal = render(17);
    expect(stockSignal.match(/role="spinbutton"/g)).toHaveLength(1);
    expect(stockSignal).toContain('aria-valuenow="3"');
    channel.ui.show_short_leverage = false;
    expect(render(1).match(/role="spinbutton"/g)).toHaveLength(1);
    const sample = render(null);
    expect(sample).toContain('模拟 · 天勤');
    expect(sample).toContain('配置');
    expect(sample).not.toContain('固定快照，仅用于试跑');
    expect(sample).not.toContain('无账户试跑');
    expect(sample).not.toContain('role="switch"');
    expect(sample).not.toContain('role="spinbutton"');
    expect(sample).not.toContain('保存到账户');
    expect(sample).not.toContain('合约乘数 1');
  `)
})
