"""股票委托归属和可卖数量核对。"""

from __future__ import annotations

from datetime import UTC, datetime
from functools import partial
from typing import Literal

from axile.common.china_stock import SHANGHAI, stock_phase
from axile.common.serialization import encode_fields
from axile.executor import market_data_validation
from axile.executor.algorithms.utils.clock import clock_monotonic, clock_now_iso, get_default_clock
from axile.executor.constants.trading import OrderDirection
from axile.executor.gm.broker import _is_gm_ashare_symbol
from axile.executor.market_data_validation import MarketDataPurpose
from axile.executor.quota import dispatch
from axile.executor.termination_cleanup import cleanup_timeout
from axile.server._native._trading import (
    AccountAssets,
    Order,
    Trade,
)


def get_account_assets(runtime, *, positions: Literal["local", "broker"] = "broker") -> AccountAssets:
    """获取账户资产，持仓与资金查询共用执行剩余时间。"""
    pump = runtime.executor
    return _assets(
        runtime.broker,
        runtime.ledger,
        partial(dispatch, runtime),
        positions,
        pump.execution_id if pump else None,
        pump.controller.deadline if pump else None,
    )


def probe(broker, ledger, send):
    """登录后使用与生产相同的资金和持仓核对。"""
    from axile.executor.gm import bind_reports

    bind_reports(broker, ledger)
    broker.connect(request=send)
    broker.connection.step("account_assets", "running")
    return _assets(broker, ledger, send, "broker", None, None)


def _assets(broker, ledger, send, positions, execution, deadline):
    from zoneinfo import ZoneInfo

    from axile.executor.algorithms.utils.clock import clock_now

    if not broker.account_id:
        raise ValueError("账户ID未初始化")

    def query_timeout() -> float:
        if deadline is None:
            return 10.0
        remaining = deadline - clock_monotonic()
        if remaining <= 0:
            raise TimeoutError("GM 资产查询已到截止时间")
        return min(10.0, remaining)

    if positions == "local":
        revision = ledger.revision
        total, available, diagnostics = send("query_account", lambda: broker._query_cash(query_timeout()))
        return ledger.apply_cash(
            revision,
            total,
            available,
            cash_balance=(diagnostics["order_frozen"], diagnostics["market_value"]),
            raw=encode_fields(diagnostics),
        )

    if ledger.execution is not None:
        return ledger.read_assets(None, execution=ledger.execution)
    ledger.trading_day(clock_now(tz=ZoneInfo("Asia/Shanghai")).strftime("%Y%m%d"))

    if not ledger.complete:
        watermark = ledger.order_version
        orders = send("query_order", lambda: broker._query_order_records(timeout=query_timeout()))
        ledger.accept_orders(_reports(ledger, orders), watermark, drop_missing=True)
    revision = ledger.revision
    fills = send("query_trades", lambda: broker._query_trade_records(timeout=query_timeout()))
    fills = _reports(ledger, fills)
    positions_raw = send("query_positions", lambda: broker._query_positions(query_timeout()))
    cash = send("query_account", lambda: broker._query_cash(query_timeout()))
    assets = broker._assets(positions_raw, cash)
    ledger.remember_assets(assets, execution, revision=revision, confirmed=fills)
    return assets


def _identify[T: (Order, Trade)](runtime, row: T) -> T:
    fact, effects = runtime.ledger.stock_report(row)
    runtime.ledger.deliver_effects(effects)
    return fact


def on_order(broker, ledger, order: Order) -> None:
    """只向账本提交本账户委托。"""
    if order.account_id == broker.account_id:
        _, effects = ledger.stock_report(order, clock_now_iso(tz=UTC))
        ledger.deliver_effects(effects)


def record_trade(broker, ledger, trade: Trade) -> bool:
    """提交本账户的逐笔成交。"""
    if trade.account_id != broker.account_id:
        return False
    accepted, effects = ledger.stock_report(trade, clock_now_iso(tz=UTC))
    ledger.deliver_effects(effects)
    return accepted is not None


def _reports(ledger, rows, key=None):
    facts, effects = ledger.stock_reports(rows, key)
    ledger.deliver_effects(effects)
    return facts


def check_sell(runtime, symbol, direction, volume):
    """卖出前按需核对可卖数量。"""
    if direction == OrderDirection.SELL and _is_gm_ashare_symbol(symbol):
        available = None
        if runtime.ledger.sell_requires_query():
            available = dispatch(runtime, "query_positions", lambda: runtime.broker._get_available_long_volume(symbol))
        runtime.ledger.check_sell(symbol, int(volume), available)


def query_recent_orders(runtime, symbol=None):
    """关联柜台委托身份。"""
    return _reports(runtime.ledger, runtime.broker.query_recent_orders(symbol))


def get_pending_orders(runtime, symbol=None):
    """关联未完成委托。"""
    return _reports(runtime.ledger, runtime.broker.get_pending_orders(symbol, timeout=cleanup_timeout() or 10.0))


def query_recent_trades(runtime, symbol=None):
    """关联柜台成交身份。"""
    return _reports(runtime.ledger, runtime.broker.query_recent_trades(symbol))


def query_trades(runtime, symbol, order_id):
    """按统一委托编号筛选成交。"""
    return _reports(runtime.ledger, runtime.broker.query_recent_trades(symbol), (symbol, order_id))


def reconcile_terminal_order(runtime, symbol, order_id):
    """只采纳柜台返回的委托终态。"""
    return next((o for o in query_recent_orders(runtime, symbol) if o.order_id == order_id), None)


def market_data_error(runtime, quote, *, purpose: MarketDataPurpose = "order", now=None):
    """竞价行情必须来自本交易日、本阶段，再检查公共时效和所需价格。"""
    if runtime.broker.market_data_status() == "disconnected":
        return "掘金行情通道已断开"
    now = get_default_clock().time() if now is None else now
    error = market_data_validation._default_market_data_error(runtime, quote, purpose=purpose, now=now)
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
