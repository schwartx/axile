"""股票委托归属和可卖数量核对。"""

from __future__ import annotations

from datetime import UTC, datetime
from typing import Literal

from axile.common.china_stock import SHANGHAI, stock_phase
from axile.common.serialization import encode_fields
from axile.executor.account_orders import AccountEvent
from axile.executor.algorithms.utils.clock import clock_monotonic, clock_now_iso
from axile.executor.constants.trading import OrderDirection
from axile.executor.gm.broker import _is_gm_ashare_symbol
from axile.executor.market_data_validation import MarketDataPurpose
from axile.executor.order_submission_context import get_order_submission_context, validate_order_submission
from axile.executor.quota import dispatch
from axile.executor.termination_cleanup import cleanup_timeout
from axile.server._native._trading import (
    AccountAssets,
    Order,
    Trade,
)


def get_account_assets(executor, *, positions: Literal["local", "broker"] = "broker") -> AccountAssets:
    """获取账户资产，持仓与资金查询共用执行剩余时间。"""
    if not executor.broker.account_id:
        raise ValueError("账户ID未初始化")

    deadline = executor.controller.deadline if executor.controller else None

    def query_timeout() -> float:
        if deadline is None:
            return 10.0
        remaining = deadline - clock_monotonic()
        if remaining <= 0:
            raise TimeoutError("GM 资产查询已到截止时间")
        return min(10.0, remaining)

    if positions == "local":
        revision = executor.ledger.revision
        total, available, diagnostics = dispatch(
            executor, "query_account", lambda: executor.broker._query_cash(query_timeout())
        )
        return executor.refresh_cash(
            revision,
            total,
            available,
            cash_balance=(diagnostics["order_frozen"], diagnostics["market_value"]),
            raw=encode_fields(diagnostics),
        )

    if executor.ledger.execution is not None:
        return executor.read_execution_assets(executor.account_execution_id or executor.ledger.execution)
    execution = executor.account_execution_id
    if not executor.ledger.complete:
        watermark = executor.ledger.order_version
        orders = dispatch(
            executor, "query_order", lambda: executor.broker._query_order_records(timeout=query_timeout())
        )
        executor.reconcile_orders([_identify(executor, row) for row in orders], watermark, drop_missing=True)
    revision = executor.ledger.revision
    fills = dispatch(executor, "query_trades", lambda: executor.broker._query_trade_records(timeout=query_timeout()))
    fills = [_identify(executor, row) for row in fills]
    positions_raw = dispatch(executor, "query_positions", lambda: executor.broker._query_positions(query_timeout()))
    cash = dispatch(executor, "query_account", lambda: executor.broker._query_cash(query_timeout()))
    assets = executor.broker._assets(positions_raw, cash)
    executor.remember_assets(assets, execution, revision=revision, confirmed=fills)
    return assets


def _identify[T: (Order, Trade)](executor, row: T) -> T:
    fact, effects = executor.ledger.stock_report(row)
    executor.deliver_effects(effects)
    return fact


def dispatch_order_update(executor, order: Order) -> None:
    """只接收本账户委托，先关联回报再通知监听者。"""
    if order.account_id != executor.broker.account_id:
        return
    try:
        order, effects = executor.ledger.stock_report(order, clock_now_iso(tz=UTC))
        executor.deliver_effects(effects)
    except Exception:
        executor.logger.exception("内部订单观察者执行失败")
    executor._callback_dispatcher.dispatch_order_update(order)


def accept_trade(executor, trade: Trade) -> Trade | None:
    """将同一份规范化成交交给账本及外部回调。"""
    if trade.account_id != executor.broker.account_id:
        return None
    trade, effects = executor.ledger.stock_report(trade, clock_now_iso(tz=UTC))
    executor.deliver_effects(effects)
    if trade is not None:
        executor.account_changed(AccountEvent.TRADE)
    return trade


def trades_for_order(executor, rows, symbol: str, order_id: str) -> list[Trade]:
    """获取指定订单的成交明细."""
    canonical = executor.ledger.client_order_id(symbol, "", order_id)
    return [trade for trade in rows if trade.symbol == symbol and trade.order_id == canonical]


def record_trade(executor, trade):
    """仅交付本账户的新成交。"""
    return accept_trade(executor, trade) is not None


def on_trade(executor, trade):
    """只分发本账户新成交。"""
    if (accepted := accept_trade(executor, trade)) is not None:
        executor._callback_dispatcher.dispatch_trade_record(accepted)


def place_order(executor, symbol, direction, order_type, volume, price, **kwargs):
    """卖出按需核对可卖数量，登记柜台返回的委托身份。"""
    if direction == OrderDirection.SELL and _is_gm_ashare_symbol(symbol):
        available = None
        if executor.ledger.sell_requires_query():
            available = dispatch(
                executor, "query_positions", lambda: executor.broker._get_available_long_volume(symbol)
            )
        executor.ledger.check_sell(symbol, int(volume), available)
    context = get_order_submission_context() or executor.execution_context
    validate_order_submission()
    order = _identify(
        executor,
        executor.broker.place_order(
            symbol, direction, order_type, volume, price, session=executor._gm_session, **kwargs
        ),
    )
    executor.order_submitting(symbol, order.order_id, context)
    return order


def query_recent_orders(executor, symbol=None):
    """关联柜台委托身份。"""
    return [_identify(executor, row) for row in executor.broker.query_recent_orders(symbol)]


def get_pending_orders(executor, symbol=None):
    """关联未完成委托。"""
    return [
        _identify(executor, row)
        for row in executor.broker.get_pending_orders(symbol, timeout=cleanup_timeout() or 10.0)
    ]


def query_recent_trades(executor, symbol=None):
    """关联柜台成交身份。"""
    return [_identify(executor, row) for row in executor.broker.query_recent_trades(symbol)]


def query_trades(executor, symbol, order_id):
    """按统一委托编号筛选成交。"""
    return trades_for_order(executor, query_recent_trades(executor), symbol, order_id)


def reconcile_terminal_order(executor, symbol, order_id):
    """只采纳柜台返回的委托终态。"""
    return next((o for o in query_recent_orders(executor, symbol) if o.order_id == order_id), None)


def market_data_error(executor, quote, *, purpose: MarketDataPurpose = "order", now=None):
    """竞价行情必须来自本交易日、本阶段，再检查公共时效和所需价格。"""
    if executor.broker.market_data_status() == "disconnected":
        return "掘金行情通道已断开"
    now = executor.market_data_now() if now is None else now
    error = executor._default_market_data_error(quote, purpose=purpose, now=now)
    if error or quote is None:
        return error
    current = datetime.fromtimestamp(now, SHANGHAI)
    quoted = datetime.fromtimestamp(quote.timestamp / 1000, SHANGHAI)
    if quoted.date() != current.date():
        return "行情不属于当前交易日"
    if stock_phase(current) in {"opening_cancelable", "opening_locked", "closing_auction"}:
        if stock_phase(quoted) != stock_phase(current):
            return "行情不属于当前竞价阶段"
    return None
