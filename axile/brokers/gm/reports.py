"""股票委托归属和可卖数量核对。"""

from __future__ import annotations

from functools import partial
from typing import Literal

from axile.brokers.orders import sync_orders
from axile.shared._native._trading import (
    AccountAssets,
    Order,
    Trade,
    dispatch,
)
from axile.shared.serialization import copy_data, encode_fields


def _identify_all(sink, rows):
    ids = sink.resolve_order_ids([(row.symbol, row.client_order_id, row.exchange_order_id) for row in rows])
    return [
        copy_data(row, update={"order_id": key}) if key and key != row.order_id else row
        for row, key in zip(rows, ids, strict=True)
    ]


def identify(sink, row: Order | Trade) -> Order | Trade:
    """GM 优先使用客户委托号，早到的柜台号交给账本合并。"""
    return _identify_all(sink, [row])[0]


def get_account_assets(runtime, *, execution, positions: Literal["local", "broker"] = "broker") -> AccountAssets:
    """按账本版本核对账户资产。"""
    return _assets(
        runtime.broker,
        runtime.broker.reports,
        partial(dispatch, runtime),
        positions,
        execution,
    )


def probe(broker, sink, guard):
    """登录后使用与生产相同的资金和持仓核对。"""
    send = guard.dispatch
    from axile.brokers.gm import bind_reports

    bind_reports(broker, sink)
    broker.connect(request=send)
    broker.connection.step("account_assets", "running")
    return _assets(broker, sink, send, "broker", None)


def _assets(broker, sink, send, positions, execution):
    if not broker.account_id:
        raise ValueError("账户ID未初始化")

    if positions == "local":
        revision = sink.revision
        total, available, diagnostics = send("query_account", broker._query_cash)
        return sink.on_cash(
            revision,
            total,
            available,
            cash_balance=(diagnostics["order_frozen"], diagnostics["market_value"]),
            raw=encode_fields(diagnostics),
        )

    sync_orders(
        sink,
        send,
        lambda: _identify_all(sink, broker.query_recent_orders()),
        drop_missing=True,
    )
    revision = sink.revision
    fills = send("query_trades", broker.query_recent_trades)
    fills = _identify_all(sink, fills)
    positions_raw = send("query_positions", broker._query_positions)
    cash = send("query_account", broker._query_cash)
    assets = broker._assets(positions_raw, cash)
    sink.on_assets(assets, execution, revision=revision, confirmed=fills, cash_stock=True)
    return assets


def check_sell(runtime, symbol: str, volume: float) -> None:
    """核对 A 股可卖量，查询柜台期间也可能开始新一轮执行。"""
    if not symbol.endswith((".SH", ".SZ", ".BJ")):
        return
    sink = runtime.broker.reports
    available = None
    if sink.execution is None:
        available = dispatch(runtime, "query_positions", partial(runtime.broker._get_available_long_volume, symbol))
    if (execution := sink.execution) is not None:
        position = sink.execution_position(symbol, execution)
        available = position.available_long if position is not None else None
    if available is None:
        raise RuntimeError("卖平前账户执行已结束或持仓未核清，请重新查询可平数量")
    if available + 1e-9 >= volume:
        return
    raise ValueError(
        f"GM A股账户不支持空仓卖平或超出可平数量: symbol={symbol}, requested={volume}, available={available}"
    )


def on_order(broker, sink, order: Order) -> None:
    """只向账本提交本账户委托。"""
    if order.account_id == broker.account_id:
        sink.on_order(identify(sink, order))


def record_trade(broker, sink, trade: Trade) -> bool:
    """提交本账户的逐笔成交。"""
    if trade.account_id != broker.account_id:
        return False
    return sink.on_trade(identify(sink, trade), unit=1.0, cash_stock=True)


def query_recent_orders(runtime, symbol=None):
    """关联柜台委托身份。"""
    return _identify_all(runtime.broker.reports, runtime.broker.query_recent_orders(symbol))


def get_pending_orders(runtime, symbol=None):
    """关联未完成委托。"""
    return _identify_all(runtime.broker.reports, runtime.broker.get_pending_orders(symbol))


def query_recent_trades(runtime, symbol=None):
    """关联柜台成交身份。"""
    return _identify_all(runtime.broker.reports, runtime.broker.query_recent_trades(symbol))


def query_trades(runtime, symbol, order_id):
    """按统一委托编号筛选成交。"""
    rows = query_recent_trades(runtime, symbol)
    (canonical,) = runtime.broker.reports.resolve_order_ids([(symbol, "", order_id)])
    return [row for row in rows if row.symbol == symbol and row.order_id == canonical]


def reconcile_terminal_order(runtime, symbol, order_id):
    """只采纳柜台返回的委托终态。"""
    return next((o for o in query_recent_orders(runtime, symbol) if o.order_id == order_id), None)
