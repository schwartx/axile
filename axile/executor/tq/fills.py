"""天勤逐笔与持仓的同批核对。"""

from __future__ import annotations

from contextlib import contextmanager
from functools import partial
from typing import Literal

from axile.executor import catalog_execution, planning
from axile.executor.account_estimate import estimate_last
from axile.executor.constants.trading import OrderDirection
from axile.executor.futures_order_intent import is_close_intent
from axile.executor.quota import dispatch, quota_wait_budget
from axile.executor.tq.converters import to_order
from axile.server._native._trading import AccountAssets, Trade


def estimate_equity(runtime, *, subscribed: bool = True):
    """只读已接收的行情。"""
    return estimate_last(runtime.ledger, runtime.broker._quotes) if subscribed else None


def get_account_assets(runtime, *, positions: Literal["local", "broker"] = "broker") -> AccountAssets:
    """执行期复用本轮持仓，单独更新资金时核对查询版本。"""
    if positions == "local":
        revision = runtime.ledger.revision
        sdk = runtime.broker._require_runtime()
        cash = dispatch(runtime, "query_account", sdk.query_cash)
        return runtime.ledger.apply_cash(revision, cash.total_asset, cash.available_cash)
    if runtime.ledger.execution is not None:
        return runtime.ledger.read_assets(None, execution=runtime.ledger.execution)
    return _get_account_assets(runtime, valuation_cache_only=False)


def _get_account_assets(runtime, *, valuation_cache_only):

    execution = runtime.executor.execution_id if runtime.executor else None

    return _observe(
        runtime.broker,
        runtime.ledger,
        partial(dispatch, runtime),
        partial(catalog_execution.ensure_instrument_symbols, runtime),
        execution,
        valuation_cache_only,
    )


def probe(broker, ledger, send):
    """登录并用本地目录核对本次持仓。"""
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
    from zoneinfo import ZoneInfo

    from axile.common.trading_calendar import trading_day
    from axile.executor.algorithms.utils.clock import clock_now

    local = clock_now(tz=ZoneInfo("Asia/Shanghai")).replace(tzinfo=None)
    ledger.trading_day(trading_day(local).strftime("%Y%m%d"))

    def read(api):
        if ledger.complete:
            account, positions, fills, _ = broker.query_account(api, include_orders=False)
        else:
            with _order_set(ledger) as watermark:
                account, positions, fills, orders = broker.query_account(api, include_orders=True)
                ledger.accept_orders(orders, watermark, drop_missing=True)
        return account, positions, fills, ledger.revision

    sdk = broker._require_runtime()
    account, positions, fills, revision = send("query_account", lambda: sdk.call(read))
    ensure(list(positions))
    assets = broker.value_positions(account, positions, valuation_cache_only=valuation_cache_only)
    return ledger.remember_assets(assets, execution, revision=revision, confirmed=fills)


@contextmanager
def _order_set(ledger):
    """读取或核对失败时撤销旧的委托状态。"""
    try:
        yield ledger.order_version
    except (ValueError, TypeError, KeyError, RuntimeError):
        ledger.orders_uncertain("天勤委托截面不完整，等待重新同步")
        raise


def close_offset(runtime, symbol, sell, volume):
    """独立平仓要求先取得持仓。"""
    if not runtime.ledger.has_basis:
        get_account_assets(runtime)
    return planning.single_close_offset(runtime, symbol, sell, volume)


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
        with quota_wait_budget(deadline):
            for row in send("query_instruments", request):
                records[row.key] = row
    return list(records.values())


def _catalog_related_symbols(runtime) -> list[str]:
    return dispatch(runtime, "query_positions", runtime.broker._require_runtime().catalog_related_symbols)


def _load_initial_assets(runtime, quantity: bool) -> AccountAssets:
    if quantity:
        return _get_account_assets(runtime, valuation_cache_only=True)
    return get_account_assets(runtime)


def prepare_order(runtime, symbol, direction, order_type, volume, kwargs):
    """确定天勤开平标志并检查单笔数量。"""
    if kwargs.get("offset_flag") is None:
        kwargs["offset_flag"] = (
            close_offset(runtime, symbol, direction == OrderDirection.SELL, volume)
            if is_close_intent(direction, kwargs.get("position_side"))
            else "0"
        )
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
            event_id=f"tq-notify-{report.get('notification_id')}",
        )
    elif reset:
        resolver = broker._require_runtime().resolver
        with _order_set(ledger) as watermark:
            orders = [to_order(value, resolver) for value in report]
            ledger.accept_orders(orders, watermark, drop_missing=True)
    else:
        ledger.accept_order(report)
