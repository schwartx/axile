"""只读调仓规划：复用交易渠道和常驻账本，不启动执行状态机。"""

from dataclasses import replace
from decimal import Decimal

from axile.common.china_stock import SHANGHAI
from axile.common.market_calendar import evaluate_channel_calendar_moment
from axile.common.serialization import to_payload
from axile.executor import pricing
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.catalog_execution import preview_frozen, resolve_plan_symbols
from axile.executor.models.execution_result import TargetSizingDecision
from axile.executor.models.portfolio_target import PortfolioTarget, normalize_target_weights
from axile.executor.planning import market_window
from axile.executor.pricing import ConvertedPricing
from axile.server._native._trading import position_targets, product_deadlines
from axile.server.context import Context
from axile.server.execution.inputs import resolve_account_leverages


class PreviewContext(Context):
    """组合公开接口只提供查询；与普通试跑一样，受信任的 Python 代码不是沙箱。"""

    @property
    def executor(self):
        """避免把真实委托和撤单入口暴露给预览函数。"""
        return self

    def get_account_assets(self):
        """读取已核对的常驻账本。"""
        return self._executor.ledger.read_assets(None, execution=None)

    def get_market_data(self, symbols):
        """按需查询行情。"""
        return self._executor.get_market_data(symbols)

    def get_pending_orders(self, symbol=None):
        """只查询委托。"""
        return self._executor.get_pending_orders(symbol)

    def query_trades(self, symbol, order_id):
        """只查询成交。"""
        return self._executor.query_trades(symbol, order_id)


def _rows(owner, assets, target, channel, rules, forbidden, risk):
    held = owner.ledger.held_symbols()
    values = position_targets(target.targets, held, forbidden, risk, channel)
    closed = set(target.closed_symbols)
    if channel in ("ctp", "tq"):
        now = clock_now(tz=SHANGHAI)
        market = evaluate_channel_calendar_moment(channel, now)
        closed.update(
            values.keys() - product_deadlines(market_window(market, now), list(values.keys() - closed)).keys()
        )
    blocks = {s: ("COMMON.SESSION.CLOSED", "休市，保留原仓") if s in closed else None for s in values}
    symbols = [s for s, value in values.items() if value and not blocks[s]]
    quotes = owner.get_market_data(symbols) if symbols else {}
    inputs = []
    decisions = {}
    for symbol, value in values.items():
        if blocks[symbol]:
            continue
        rule = dict(rules.get(symbol, {}))
        if target.mode == "quantity":
            rule["sizing_mode"] = "quantity"
        spec = pricing.pricing(owner, symbol, value, assets, quotes.get(symbol), rule)
        if isinstance(spec, TargetSizingDecision):
            decisions[symbol] = spec
        else:
            inputs.append((symbol, value, spec))
    decisions.update(owner.ledger.preview_weights(inputs))
    if held != owner.ledger.held_symbols():
        raise ValueError("预览期间持仓品种发生变化，请重新预览")
    for symbol, _, spec in inputs:
        if isinstance(spec, ConvertedPricing):
            spec.annotate(decisions[symbol])
    rows = [_row(s, decisions.get(s), blocks[s], channel) for s in values]
    for symbol in sorted((held | target.targets.keys() | set(target.closed_symbols)) - values.keys()):
        reason = "休市，保留原仓" if symbol in target.closed_symbols else "禁止交易，保留原仓"
        rows.append(dict(symbol=symbol, error=reason, delta=None))
    return rows


def _row(symbol, decision, block, channel):
    if block:
        return dict(symbol=symbol, reason_code=block[0], error=block[1], delta=None)
    current, target = decision.current_quantity, decision.target_quantity
    if channel == "gm" and ((target or 0) < 0 or (current or 0) < 0):
        return dict(symbol=symbol, current_quantity=current, error="股票多头账户不能持有或建立空仓", delta=None)
    delta = None if current is None or target is None else float(Decimal(str(target)) - Decimal(str(current)))
    return {**to_payload(decision, mode="json"), "delta": delta}


def plan_rebalance(owner, account, portfolio, request):
    """以组合原始结果计算目标净仓；不拆单、不撤单、不写执行快照。"""
    target = PortfolioTarget.from_result({"mode": portfolio.mode, "targets": dict(portfolio.targets)})
    target.closed_symbols = list(portfolio.closed_symbols)
    if target.mode == "weight":
        long, short = resolve_account_leverages(account)
        target = replace(
            target,
            targets=normalize_target_weights(
                target.targets,
                request.long_leverage if request.HasField("long_leverage") else long,
                request.short_leverage if request.HasField("short_leverage") else short,
                account.weight_precision,
            ),
        )
    normalized, rules, forbidden, risk, _ = resolve_plan_symbols(
        owner,
        target,
        account,
        account.forbidden_symbols or [],
        account.risk_symbols or [],
        {},
    )
    token = preview_frozen.set(account.trade_channel in ("ctp", "tq"))
    try:
        return _rows(
            owner,
            owner.ledger.read_assets(None, execution=None),
            normalized,
            account.trade_channel,
            rules,
            forbidden,
            risk,
        )
    finally:
        preview_frozen.reset(token)
