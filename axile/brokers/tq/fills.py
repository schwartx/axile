"""天勤逐笔与持仓的同批核对。"""

from __future__ import annotations

from contextlib import contextmanager
from functools import partial
from typing import Literal

from axile.brokers.tq.converters import to_order
from axile.shared._native import Instrument
from axile.shared._native._trading import AccountAssets, Trade, dispatch


def get_account_assets(
    runtime, *, execution=None, valuation_cache_only=False, positions: Literal["local", "broker"] = "broker"
) -> AccountAssets:
    """执行期复用本轮持仓，单独更新资金时核对查询版本。"""
    if positions == "local":
        revision = runtime.broker.reports.revision
        sdk = runtime.broker._require_runtime()
        cash = dispatch(runtime, "query_account", sdk.query_cash)
        return runtime.broker.reports.on_cash(revision, cash.total_asset, cash.available_cash)
    return _observe(
        runtime.broker,
        runtime.broker.reports,
        partial(dispatch, runtime),
        runtime.broker.instruments,
        execution,
        valuation_cache_only,
    )


def probe(broker, sink, guard):
    """登录并核对本次持仓的在市代码。"""
    send = guard.dispatch
    from axile.brokers.tq import bind_reports

    bind_reports(broker, sink)
    broker.connect(request=send)

    broker.connection.step("account_assets", "running")

    def ensure(symbols):
        if symbols:
            keys = broker._require_runtime().query_keys(symbols, send=send)
            Instrument.resolve_keys(symbols, keys)
        return {}

    return _observe(broker, sink, send, ensure, None, False)


@contextmanager
def _order_set(sink, *, reset=False):
    """委托截面读取中断时，撤销该截面的完整性。"""
    if sink.complete and not reset:
        yield None
        return
    try:
        yield sink.order_version
    except (ValueError, TypeError, KeyError, RuntimeError):
        sink.orders_uncertain("委托截面不完整，等待重新同步")
        raise


def _observe(broker, sink, send, ensure, execution, valuation_cache_only):
    def read(api):
        with _order_set(sink) as watermark:
            account, positions, fills, orders = broker.query_account(api, include_orders=watermark is not None)
            if watermark is not None:
                sink.on_orders(orders, watermark, drop_missing=True)
        return account, positions, fills, sink.revision

    sdk = broker._require_runtime()
    account, positions, fills, revision = send("query_account", lambda: sdk.call(read))
    instruments = ensure(list(positions))
    assets = broker.value_positions(account, positions, instruments, valuation_cache_only=valuation_cache_only)
    return sink.on_assets(assets, execution, revision=revision, confirmed=fills)


def record_trade(broker, sink, trade: Trade) -> bool:
    """用合约乘数将当日成交写入账户账本。"""
    return sink.on_trade(trade, require_close_split=True)


def on_order(broker, sink, report, *, reset=False, cancel_error=None):
    """处理委托、重连后的完整委托集合和撤单拒绝。"""
    if cancel_error is not None:
        sink.report_failure(
            "cancel_order",
            report["symbol"],
            str(report["order_id"]) if report.get("order_id") else None,
            cancel_error,
            outcome="rejected",
            event_id=f"tq-notify-{report.get('notification_id')}",
        )
    elif reset:
        with _order_set(sink, reset=True) as watermark:
            orders = [to_order(value) for value in report]
            sink.on_orders(orders, watermark, drop_missing=True)
    else:
        sink.on_order(report)
