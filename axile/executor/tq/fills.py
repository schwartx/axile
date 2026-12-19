"""天勤逐笔与持仓的同批核对。"""

from __future__ import annotations

from functools import partial
from typing import Literal
from uuid import uuid4

from axile.executor import catalog_execution
from axile.executor.account_estimate import estimate_last
from axile.executor.constants.trading import OrderDirection
from axile.executor.futures_order_intent import is_close_intent
from axile.executor.order_submission_context import get_order_submission_context, validate_order_submission
from axile.executor.quota import AccountControlBlockedError, dispatch, quota_wait_budget
from axile.executor.tq.broker import TQSessionClosedError
from axile.executor.tq.converters import to_order
from axile.server._native._trading import AccountAssets, Trade


def estimate_equity(executor, *, subscribed: bool = True):
    """只读已接收的行情。"""
    return estimate_last(executor.ledger, executor.broker._quotes) if subscribed else None


def get_account_assets(executor, *, positions: Literal["local", "broker"] = "broker") -> AccountAssets:
    """执行期复用本轮持仓，单独更新资金时核对查询版本。"""
    if positions == "local":
        revision = executor.ledger.revision
        runtime = executor.broker._require_runtime()
        cash = dispatch(executor, "query_account", runtime.query_cash)
        return executor.refresh_cash(revision, cash.total_asset, cash.available_cash)
    if executor.ledger.execution is not None:
        return executor.read_execution_assets(executor.account_execution_id or executor.ledger.execution)
    return _get_account_assets(executor, valuation_cache_only=False)


def _get_account_assets(executor, *, valuation_cache_only):

    execution = executor.account_execution_id

    def read(api):
        watermark = executor.ledger.order_version
        complete = executor.ledger.complete
        try:
            account, positions, fills, orders = executor.broker.query_account(api, include_orders=not complete)
            if orders is not None:
                executor.reconcile_orders(orders, watermark, drop_missing=True)
        except (ValueError, TypeError, KeyError, RuntimeError):
            if not complete:
                executor.invalidate_orders("天勤委托截面不完整，等待重新同步")
            raise
        return account, positions, fills, executor.ledger.revision

    runtime = executor.broker._require_runtime()
    account, positions, fills, revision = dispatch(executor, "query_account", lambda: runtime.call(read))
    catalog_execution.ensure_instrument_symbols(executor, list(positions))
    assets = executor.broker.value_positions(account, positions, valuation_cache_only=valuation_cache_only)
    return executor.remember_assets(assets, execution, revision=revision, confirmed=fills)


def accept_order_set(executor, read):
    """读到不完整的委托集合时同步撤销旧状态。"""
    watermark = executor.ledger.order_version
    try:
        orders = read()
        accepted = executor.reconcile_orders(orders, watermark, drop_missing=True)
        return orders, accepted
    except (ValueError, TypeError, KeyError, RuntimeError):
        executor.invalidate_orders("天勤委托截面不完整，等待重新同步")
        raise


def close_offset(executor, symbol, sell, volume):
    """独立平仓要求先取得持仓。"""
    if not executor.ledger.has_basis:
        executor.get_account_assets()
    return executor.single_close_offset(symbol, sell, volume, executor._futures_close_policy)


def record_trade(executor, trade: Trade) -> bool:
    """用合约乘数将当日成交写入账户账本。"""
    instrument = executor.broker._catalog_records.get(trade.native_symbol)
    return executor.apply_trade(
        trade,
        instrument.multiplier if instrument else None,
        cash_stock=False,
        require_close_split=True,
    )


def _query_catalog(executor, symbols, timeout):
    runtime = executor.broker._require_runtime()
    records = {}
    for deadline, request in runtime.catalog_requests(symbols, timeout):
        with quota_wait_budget(deadline):
            for row in dispatch(executor, "query_instruments", request):
                records[row.key] = row
    return list(records.values())


def _catalog_related_symbols(executor) -> list[str]:
    return dispatch(executor, "query_positions", executor.broker._require_runtime().catalog_related_symbols)


def _load_initial_assets(self, quantity: bool) -> AccountAssets:
    if quantity:
        return _get_account_assets(self, valuation_cache_only=True)
    return self.get_account_assets()


def connect(executor, config):
    """将合约目录请求放在执行侧的查询额度内。"""
    broker = executor.broker
    broker.connect()
    broker._require_runtime().install_catalog([])
    executor._instrument_provider.bind(partial(_query_catalog, executor), channel="tq")


def place_order(executor, symbol, direction, order_type, volume, price, **kwargs):
    """确认开平标志和额度后提交给天勤线程。"""
    if kwargs.get("offset_flag") is None:
        kwargs["offset_flag"] = (
            close_offset(executor, symbol, direction == OrderDirection.SELL, volume)
            if is_close_intent(direction, kwargs.get("position_side"))
            else "0"
        )
    _, maximum = executor.get_order_volume_bounds(symbol, order_type, kwargs.pop("trade_rule", None))
    if maximum is not None and volume > maximum:
        raise ValueError(f"TqSdk 委托数量 {volume} 超过单笔上限 {maximum}")
    catalog_execution.ensure_instrument_symbols(executor, [symbol])
    validate_order_submission()
    order_id = uuid4().hex
    executor.order_submitting(symbol, order_id, get_order_submission_context() or executor.execution_context)
    try:
        return executor.broker.place_order(
            symbol,
            direction,
            order_type,
            volume,
            price,
            order_id=order_id,
            **kwargs,
        )
    except TQSessionClosedError as exc:
        raise AccountControlBlockedError(
            str(exc),
            reason_code=exc.reason_code,
            account_id=guard.account_id if (guard := executor.get_control_session()) else None,
            execution_id=executor.account_execution_id,
            channel=executor.channel_type,
            operation="place_order",
            symbol=symbol,
        ) from exc


def on_order(executor, report, *, changed=None, cancel_error=None):
    """处理委托、重连后的完整委托集合和撤单拒绝。"""
    if cancel_error is not None:
        executor.record_failure(
            "cancel_order",
            str(report.get("instrument_id") or ""),
            str(report["order_id"]) if report.get("order_id") else None,
            cancel_error,
            event_id=f"tq-notify-{report.get('notification_id')}",
        )
    elif changed is not None:
        resolver = executor.broker._require_runtime().resolver
        orders, accepted = accept_order_set(executor, lambda: [to_order(value, resolver) for value in report])
        for index in accepted:
            if index in changed:
                executor._callback_dispatcher.dispatch_order_update(orders[index])
    elif executor.accept_order(report):
        executor._callback_dispatcher.dispatch_order_update(report)


def on_trade(executor, trade):
    """仅分发首次入账的成交。"""
    if executor.record_trade(trade):
        executor._callback_dispatcher.dispatch_trade_record(trade)
