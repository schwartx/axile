"""股票委托归属和可卖数量核对。"""

from __future__ import annotations

from datetime import datetime
from functools import partial
from typing import Literal

from axile.algorithms.utils.clock import get_default_clock
from axile.brokers.orders import sync_orders
from axile.shared import market_data_validation
from axile.shared._native._trading import (
    AccountAssets,
    Order,
    Trade,
    dispatch,
)
from axile.shared.china_stock import AUCTION_PHASES, SHANGHAI, stock_phase
from axile.shared.market_data_validation import MarketDataPurpose
from axile.shared.serialization import copy_data, encode_fields


def _identify_all(ledger, rows):
    ids = ledger.resolve_order_ids([(row.symbol, row.client_order_id, row.exchange_order_id) for row in rows])
    return [
        copy_data(row, update={"order_id": key}) if key and key != row.order_id else row
        for row, key in zip(rows, ids, strict=True)
    ]


def identify(ledger, row: Order | Trade) -> Order | Trade:
    """GM 优先使用客户委托号，早到的柜台号交给账本合并。"""
    return _identify_all(ledger, [row])[0]


def get_account_assets(runtime, *, execution, positions: Literal["local", "broker"] = "broker") -> AccountAssets:
    """按账本版本核对账户资产。"""
    return _assets(
        runtime.broker,
        runtime.ledger,
        partial(dispatch, runtime),
        positions,
        execution,
    )


def probe(broker, ledger, guard):
    """登录后使用与生产相同的资金和持仓核对。"""
    send = guard.dispatch
    from axile.brokers.gm import bind_reports

    bind_reports(broker, ledger)
    broker.connect(request=send)
    broker.connection.step("account_assets", "running")
    return _assets(broker, ledger, send, "broker", None)


def _assets(broker, ledger, send, positions, execution):
    if not broker.account_id:
        raise ValueError("账户ID未初始化")

    if positions == "local":
        revision = ledger.revision
        total, available, diagnostics = send("query_account", broker._query_cash)
        return ledger.apply_cash(
            revision,
            total,
            available,
            cash_balance=(diagnostics["order_frozen"], diagnostics["market_value"]),
            raw=encode_fields(diagnostics),
        )

    sync_orders(
        ledger,
        send,
        lambda: _identify_all(ledger, broker.query_recent_orders()),
        drop_missing=True,
    )
    revision = ledger.revision
    fills = send("query_trades", broker.query_recent_trades)
    fills = _identify_all(ledger, fills)
    positions_raw = send("query_positions", broker._query_positions)
    cash = send("query_account", broker._query_cash)
    assets = broker._assets(positions_raw, cash)
    ledger.remember_assets(assets, execution, revision=revision, confirmed=fills, cash_stock=True)
    return assets


def check_sell(runtime, symbol: str, volume: float) -> None:
    """核对 A 股可卖量，查询柜台期间也可能开始新一轮执行。"""
    if not symbol.endswith((".SH", ".SZ", ".BJ")):
        return
    ledger = runtime.ledger
    available = None
    if ledger.execution is None:
        available = dispatch(runtime, "query_positions", partial(runtime.broker._get_available_long_volume, symbol))
    if (execution := ledger.execution) is not None:
        position = ledger.execution_position(symbol, execution)
        available = position.available_long if position is not None else None
    if available is None:
        raise RuntimeError("卖平前账户执行已结束或持仓未核清，请重新查询可平数量")
    if available + 1e-9 >= volume:
        return
    raise ValueError(
        f"GM A股账户不支持空仓卖平或超出可平数量: symbol={symbol}, requested={volume}, available={available}"
    )


def on_order(broker, ledger, order: Order) -> None:
    """只向账本提交本账户委托。"""
    if order.account_id == broker.account_id:
        ledger.accept_order(identify(ledger, order))


def record_trade(broker, ledger, trade: Trade) -> bool:
    """提交本账户的逐笔成交。"""
    if trade.account_id != broker.account_id:
        return False
    return ledger.apply_trade(identify(ledger, trade), 1.0, cash_stock=True, require_close_split=False)


def query_recent_orders(runtime, symbol=None):
    """关联柜台委托身份。"""
    return _identify_all(runtime.ledger, runtime.broker.query_recent_orders(symbol))


def get_pending_orders(runtime, symbol=None):
    """关联未完成委托。"""
    return _identify_all(runtime.ledger, runtime.broker.get_pending_orders(symbol))


def query_recent_trades(runtime, symbol=None):
    """关联柜台成交身份。"""
    return _identify_all(runtime.ledger, runtime.broker.query_recent_trades(symbol))


def query_trades(runtime, symbol, order_id):
    """按统一委托编号筛选成交。"""
    rows = query_recent_trades(runtime, symbol)
    (canonical,) = runtime.ledger.resolve_order_ids([(symbol, "", order_id)])
    return [row for row in rows if row.symbol == symbol and row.order_id == canonical]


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
    phase = stock_phase(current)
    if phase in AUCTION_PHASES and stock_phase(quoted) != phase:
        return "行情不属于当前竞价阶段"
    return None
