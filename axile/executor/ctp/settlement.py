"""CTP 成交归属、持仓核对和结算。"""

from __future__ import annotations

from contextlib import contextmanager
from math import isfinite
from typing import Any, Literal, cast
from uuid import uuid4
from zoneinfo import ZoneInfo

from axile.executor import catalog_execution
from axile.executor.account_orders import AccountRevisionChanged
from axile.executor.algorithms.utils.clock import (
    clock_now,
    clock_now_iso,
)
from axile.executor.asset_observations import is_degraded_snapshot_source
from axile.executor.constants.order_status import OrderStatus
from axile.executor.ctp import queries
from axile.executor.ctp.accounting import turnover
from axile.executor.ctp.converters import (
    account_fields,
    value_positions,
)
from axile.executor.ctp.equity import estimate
from axile.executor.ctp.errors import (
    CtpRequestError,
    CtpSessionRecoveryRequired,
    _TradeAssociationPending,
)
from axile.executor.replay import capture_command_receipt
from axile.server._native._trading import AccountAssets, Order, Trade


def _session_changed(executor, state: Literal["starting", "logged_in", "market_lost", "closed"]):
    match state:
        case "starting":
            executor.ledger.error = None
        case "logged_in":
            if recorder := executor.order_submission_recorder:
                recorder.restore(executor.broker._trading_day, executor.ledger)
        case "market_lost":
            if executor.ledger.execution is not None:
                executor.invalidate_assets()
        case "closed":
            executor.disconnect_ledger("CTP 连接已关闭")


def _close_offset(executor, symbol, sell, volume):
    if executor.ledger.execution is None:
        executor.get_account_assets()
    return executor.single_close_offset(symbol, sell, volume, executor._futures_close_policy)


def _idle_position_version(executor, *, reconciling: bool = False) -> tuple[int, int] | None:
    """登记账户无挂单时的回报水位，报撤请求从发送时起即使旧快照失效。"""
    with executor.broker._lock:
        if not executor.broker.is_connected():
            return None
        return executor.ledger.idle_version(reconciling)


def _index_order_identities(executor, orders: list[Order]) -> None:
    """历史查询只补充成交关联，不覆盖实时委托状态。"""
    with executor.broker._lock:
        try:
            executor.ledger.index_order_identities(orders)
        except RuntimeError as exc:
            raise CtpRequestError(str(exc)) from exc
    _replay_unassociated_trades(executor)


def get_account_assets(executor, *, positions: Literal["local", "broker"] = "broker") -> AccountAssets:
    """读取虚拟交易所当前资金和持仓观测。"""
    if positions == "local":
        return read_execution_assets(
            executor, executor.account_execution_id or executor.ledger.execution, refresh_cash=True
        )
    if executor.execution_context.get("execution_id") and executor.execution_context.get("trigger_source") in {
        "portfolio_calculation",
        "empty_positions",
    }:
        return executor.initial_account_assets()
    if executor.ledger.execution is not None:
        return read_execution_assets(executor, executor.account_execution_id or executor.ledger.execution)
    return _sync_account(executor)


def _sync_account(executor, *, execution: str | None = None, version: tuple[int, int] | None = None) -> AccountAssets:
    """只有完整且未跨越交易回报的柜台快照可以重置权益基准。"""
    if not executor.ledger.complete:
        executor.get_pending_orders()
    capture_command_receipt(executor)
    revision = executor.ledger.revision
    accounts = queries._query_cash(
        executor,
    )
    positions = queries._query_positions(
        executor,
    )
    assets = queries._convert_assets(executor, accounts[-1], positions)
    totals = turnover(assets)
    confirmed = None
    if totals is not None and executor.ledger.needs_fills(totals):
        confirmed = queries.query_recent_trades(
            executor,
        )
    with executor.broker._lock:
        if execution is not None:
            if version != _idle_position_version(executor, reconciling=True):
                raise CtpRequestError("读取初始持仓期间委托或成交发生变化，请重新执行")
            if is_degraded_snapshot_source(assets.source) or any(
                not isfinite(p.volume)
                or p.combination_origin
                or (p.trading_day or executor.broker._trading_day) != executor.broker._trading_day
                for p in assets.positions
            ):
                raise CtpRequestError("初始持仓不完整或有组合仓位，无法建立本轮持仓账本")
        executor.broker._require_session_ready()
        try:
            return executor.remember_assets(
                assets,
                trading_day=executor.broker._trading_day,
                ctp=(totals, clock_now(tz=_SHANGHAI).timestamp() * 1000),
                confirmed=confirmed,
                execution=execution,
                revision=revision,
            )
        except AccountRevisionChanged as exc:
            raise CtpRequestError("柜台持仓与委托或逐笔成交尚未对齐，已阻断本次下单") from exc


def _require_execution_ledger(executor, execution: str | None) -> int:
    executor.broker._require_session_ready()
    try:
        return executor.ledger.execution_revision(execution)
    except RuntimeError as exc:
        raise CtpSessionRecoveryRequired(str(exc)) from exc


@contextmanager
def _execution_book(executor, execution: str | None):
    with executor.broker._lock:
        _require_execution_ledger(executor, execution)
        try:
            yield
        except AccountRevisionChanged as exc:
            raise CtpRequestError(str(exc)) from exc
        except RuntimeError as exc:
            executor.invalidate_assets()
            raise CtpSessionRecoveryRequired(str(exc)) from exc


def read_execution_assets(
    executor, execution: str | None, symbol: str | None = None, *, refresh_cash: bool = False
) -> AccountAssets:
    """柜台身份和交易日由 CTP 核对，持仓与资金由公共账本读取。"""
    account = None
    if refresh_cash:
        revision = _require_execution_ledger(executor, execution)
        account = cast(
            Any,
            queries._query_cash(
                executor,
            )[-1],
        )
    with _execution_book(executor, execution):
        if account is None:
            assets = executor.ledger.read_assets(symbol, execution)
            if executor.ledger.basis_current:
                return assets
        else:
            assets = executor.refresh_cash(revision, account.Balance, account.Available, **account_fields(account))
    local = (executor.broker._trading_day, clock_now_iso() if account is None else None)
    symbols = list(dict.fromkeys(pos.symbol for pos in assets.positions))
    if not executor._validation_catalog:
        catalog_execution.ensure_instrument_symbols(executor, symbols)
    quotes, errors = queries._valuation_for_symbols(executor, symbols, cache_only=True)
    return value_positions(assets, executor.broker._instruments, quotes, errors, local=local)


def estimate_equity(executor, *, subscribed: bool = True) -> dict[str, object] | None:
    """按事件读取行情和持仓，估值不取交易锁。"""
    if not executor.broker._trader_ready():
        return {"status": "refresh"}
    cache = executor.broker._valuation_quotes
    result = estimate(
        executor.ledger,
        subscribed,
        executor.broker._trading_day,
        executor.broker._instruments,
        cache,
        executor.broker._fresh_valuation_quote_error,
        executor.broker._market_status == "ready",
    )
    if not executor.broker._trader_ready() or cache is not executor.broker._valuation_quotes:
        return {"status": "quotes"}
    return result


def _hold_trade(executor, row):
    executor.ledger.ctp_hold(executor.broker._trade_identity(row), executor.broker._trade_order_key(row), row)


def _record_trade(executor, row):
    """关联、去重、记账与原生发送共用会话锁，交付回调时已释放。"""
    try:
        trade = queries._convert_trade(executor, row)
    except _TradeAssociationPending:
        return None
    except CtpRequestError as exc:
        executor.broker._invalidate_connection(str(exc))
        return None
    return trade if executor.record_trade(trade) else None


def record_trade(executor, trade: Trade) -> bool:
    """按柜台关联的订单、交易所和成交编号记账。"""
    with executor.broker._lock:
        if not trade.exchange_id:
            executor.invalidate_assets()
            return False
        return executor.apply_trade(
            trade,
            getattr(executor.broker._instruments.get(trade.symbol), "VolumeMultiple", None),
            cash_stock=False,
            require_close_split=True,
        )


def _replay_unassociated_trades(executor):
    with executor.broker._lock:
        trades = []
        for row, order_id in executor.ledger.ctp_ready_trades(executor.broker._trading_day):
            trade = executor.broker._mapped_trade(row, order_id)
            if executor.record_trade(trade):
                trades.append(trade)
    for trade in trades:
        executor._callback_dispatcher.dispatch_trade_record(trade)


def _order_fields(executor, symbol, order_id, *, refresh=False):
    fields = executor.ledger.ctp_order_fields((symbol, order_id))
    if fields is None and refresh:
        executor.get_pending_orders(symbol)
        fields = executor.ledger.ctp_order_fields((symbol, order_id))
    if fields is None:
        return {}
    (front, session, ref, sys_id, offset), exchange = fields
    return {
        "front_id": front,
        "session_id": session,
        "order_ref": ref,
        "order_sys_id": sys_id,
        "exchange_id": exchange,
        "offset_flag": offset,
    }


def _startup_trades(executor, rows):
    for row in rows:
        _hold_trade(executor, row)
    return executor.ledger.complete


def _session_orders(executor, query):
    watermark = executor.ledger.order_version
    orders = query()
    executor.reconcile_orders(orders, watermark)


def _resolve_trade(executor, identity, key, retain):
    with executor.broker._lock:
        order_id, ambiguous = executor.ledger.ctp_resolve(key)
        if order_id is None or ambiguous:
            executor.ledger.ctp_hold(identity, key, retain())
    if ambiguous:
        raise CtpRequestError(f"CTP 成交缺少唯一可验证的订单关联: {key}")
    if order_id is None:
        raise _TradeAssociationPending(f"CTP 成交缺少唯一可验证的订单关联: {key}")
    return order_id


def _reconcile_trade_keys(executor, keys, symbol):
    if executor.ledger.missing_order_identities(keys):
        _index_order_identities(executor, queries.query_recent_orders(executor, symbol))


_SHANGHAI = ZoneInfo("Asia/Shanghai")


def initial_account_assets(self, *, require_positions=False, quantity=False) -> AccountAssets:
    """资金链、独立清仓和规划共用本轮唯一一次柜台持仓查询。"""
    self.broker._require_session_ready()
    try:
        return self._default_initial_account_assets(require_positions=require_positions, quantity=quantity)
    except RuntimeError as exc:
        if require_positions and not isinstance(exc, CtpRequestError):
            raise CtpRequestError(str(exc)) from exc
        raise


def load_initial_assets(self, quantity: bool) -> AccountAssets:
    """读取无挂单时的起始持仓。"""
    execution = self.account_execution_id or uuid4().hex
    version = _idle_position_version(self, reconciling=True)
    if version is None:
        self.cancel_all_orders()
        version = _idle_position_version(self, reconciling=True)
    if version is None:
        raise CtpRequestError("上轮委托或成交尚未核清，已阻断本次下单")
    return _sync_account(self, execution=execution, version=version)


def orders_accepted(self, orders: list[Order]) -> None:
    """快照水位过滤完成后，才向持久化记录器交付委托事实。"""
    recorder = self.order_submission_recorder
    for order in orders:
        if recorder is not None and order.status != OrderStatus.UNKNOWN:
            recorder.broker_result(
                order.order_id, rejected=order.status == OrderStatus.REJECTED, terminal=order.is_completed()
            )
    if orders and self.broker._ready:
        _replay_unassociated_trades(self)


def _check_planned_orders(executor):
    executor.handle_termination_checkpoint()
    if _idle_position_version(executor) is None:
        raise CtpRequestError("规划后出现未决委托或成交，请重新执行")


def on_trade(executor, row):
    """锁内核对成交，锁外交付策略。"""
    broker = executor.broker
    with broker._lock:
        if broker._closed or broker._invalid_reason:
            return
        if not broker._ready:
            from axile.executor.ctp.broker import _copy_native_row

            executor._startup_trades.append(_copy_native_row(row))
            return
        trade = _record_trade(executor, row)
    if trade is not None:
        executor._callback_dispatcher.dispatch_trade_record(trade)
