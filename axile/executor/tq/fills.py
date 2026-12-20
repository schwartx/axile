"""天勤逐笔与持仓的同批核对。"""

from __future__ import annotations

from functools import partial
from typing import Literal

from axile.executor import catalog_execution, planning
from axile.executor.account_estimate import estimate_last
from axile.executor.algorithms.utils.clock import operation_budget
from axile.executor.quota import dispatch
from axile.executor.tq.converters import to_order
from axile.server._native._trading import AccountAssets, Trade


def estimate_equity(runtime, *, subscribed: bool = True):
    """只读已接收的行情。"""
    return estimate_last(runtime.ledger, runtime.broker._quotes) if subscribed else None


def get_account_assets(
    runtime, *, execution=None, valuation_cache_only=False, positions: Literal["local", "broker"] = "broker"
) -> AccountAssets:
    """执行期复用本轮持仓，单独更新资金时核对查询版本。"""
    if positions == "local":
        revision = runtime.ledger.revision
        sdk = runtime.broker._require_runtime()
        cash = dispatch(runtime, "query_account", sdk.query_cash)
        return runtime.ledger.apply_cash(revision, cash.total_asset, cash.available_cash)
    return _observe(
        runtime.broker,
        runtime.ledger,
        partial(dispatch, runtime),
        partial(catalog_execution.ensure_instrument_symbols, runtime),
        execution,
        valuation_cache_only,
    )


def probe(broker, ledger, guard):
    """登录并用本地目录核对本次持仓。"""
    send = guard.dispatch
    from axile.executor.instrument_catalog import LocalInstrumentCatalogProvider
    from axile.executor.tq import bind_reports

    bind_reports(broker, ledger)
    broker.connect(request=send)

    broker.connection.step("account_assets", "running")
    catalog = LocalInstrumentCatalogProvider()
    try:
        catalog.bind(partial(_query_catalog, broker, send), channel="tq")
        ensure = partial(catalog_execution.load_symbols, broker, catalog, check_catalog=broker._catalog_checkpoint)
        return _observe(broker, ledger, send, ensure, None, False)
    finally:
        catalog.close()


def _observe(broker, ledger, send, ensure, execution, valuation_cache_only):
    def read(api):
        with ledger.order_set() as watermark:
            account, positions, fills, orders = broker.query_account(api, include_orders=watermark is not None)
            if watermark is not None:
                ledger.accept_orders(orders, watermark, drop_missing=True)
        return account, positions, fills, ledger.revision

    sdk = broker._require_runtime()
    account, positions, fills, revision = send("query_account", lambda: sdk.call(read))
    ensure(list(positions))
    assets = broker.value_positions(account, positions, valuation_cache_only=valuation_cache_only)
    return ledger.remember_assets(assets, execution, revision=revision, confirmed=fills)


def record_trade(broker, ledger, trade: Trade) -> bool:
    """用合约乘数将当日成交写入账户账本。"""
    instrument = broker._catalog_records.get(trade.native_symbol)
    return ledger.apply_trade(
        trade,
        instrument.multiplier if instrument else None,
        cash_stock=False,
        require_close_split=True,
    )


def _query_catalog(broker, send, symbols, timeout):
    sdk = broker._require_runtime()
    records = {}
    for deadline, request in sdk.catalog_requests(symbols, timeout):
        with operation_budget(deadline):
            for row in send("query_instruments", request):
                records[row.key] = row
    return list(records.values())


def _catalog_related_symbols(runtime) -> list[str]:
    return dispatch(runtime, "query_positions", runtime.broker._require_runtime().catalog_related_symbols)


def prepare_order(runtime, symbol, order_type, volume, kwargs):
    """确定天勤开平标志并检查单笔数量。"""
    _, maximum = planning.get_order_volume_bounds(runtime, symbol, order_type, kwargs.pop("trade_rule", None))
    if maximum is not None and volume > maximum:
        raise ValueError(f"TqSdk 委托数量 {volume} 超过单笔上限 {maximum}")
    catalog_execution.ensure_instrument_symbols(runtime, [symbol])


def on_order(broker, ledger, report, *, reset=False, cancel_error=None):
    """处理委托、重连后的完整委托集合和撤单拒绝。"""
    if cancel_error is not None:
        ledger.report_failure(
            "cancel_order",
            str(report.get("instrument_id") or ""),
            str(report["order_id"]) if report.get("order_id") else None,
            cancel_error,
            outcome="rejected",
            event_id=f"tq-notify-{report.get('notification_id')}",
        )
    elif reset:
        resolver = broker._require_runtime().resolver
        with ledger.order_set(reset=True) as watermark:
            orders = [to_order(value, resolver) for value in report]
            ledger.accept_orders(orders, watermark, drop_missing=True)
    else:
        ledger.accept_order(report)
