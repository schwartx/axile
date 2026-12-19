"""期货账户的执行门禁、跨会话成交关联和资产核对。"""

from __future__ import annotations

from contextlib import contextmanager
from math import isfinite
from typing import Any, Literal, cast, override
from uuid import uuid4

from axile.executor.abstract_executor.base import Broker
from axile.executor.account_orders import AccountRevisionChanged
from axile.executor.accounts.ctp_equity import EquityBasis
from axile.executor.algorithms.utils.clock import clock_now_iso, clock_now_ms
from axile.executor.asset_observations import is_degraded_snapshot_source
from axile.executor.catalog_execution import CatalogExecutionMixin
from axile.executor.constants.order_status import OrderStatus
from axile.executor.ctp.accounting import turnover
from axile.executor.ctp.converters import account_fields, value_positions
from axile.executor.ctp.errors import CtpRequestError, CtpSessionRecoveryRequired, _TradeAssociationPending
from axile.executor.order_submission_context import get_order_submission_context
from axile.executor.replay import capture_command_receipt
from axile.server._native._trading import AccountAssets, Order, Trade


class CTPAccount(CatalogExecutionMixin, Broker):
    """所有涉及原生发送和回报顺序的判断均在调用线程同步执行。"""

    def __init__(self, channel_type):
        super().__init__(channel_type)
        self._valuation = EquityBasis(self.account_orders)
        self.account_orders.on_order_snapshot = self._accepted_orders

    def _session_starting(self):
        self.ledger.error = None

    def _trader_logged_in(self):
        if recorder := self.order_submission_recorder:
            recorder.restore(self._trading_day, self.ledger)

    def _market_lost(self):
        if self.ledger.execution is not None:
            self.account_orders.invalidate_assets()

    def _request_rejected(self, key, code):
        if key is not None:
            self.ledger.not_sent(key)
        if code == -3:
            self.ledger.broker_limit("ctp_second", clock_now_ms())

    def _before_insert(self, symbol, order_id, volume):
        if not self.ledger.submit((symbol, order_id), volume):
            raise CtpRequestError("原委托不属于本轮或未核清、补单额度不足或报单编号重复，禁止下单")
        self.order_submitting(symbol, order_id, get_order_submission_context() or self.execution_context)

    def _assets_uncertain(self):
        self.account_orders.invalidate_assets()

    def _account_closed(self):
        self.account_orders.disconnect("CTP 连接已关闭")

    def _close_offset(self, symbol, sell, volume):
        if self.ledger.execution is None:
            self.get_account_assets()
        return self._single_close_offset(symbol, sell, volume)

    def _idle_position_version(self, *, reconciling: bool = False) -> tuple[int, int] | None:
        """登记账户无挂单时的回报水位，报撤请求从发送时起即使旧快照失效。"""
        with self._lock:
            if not self._verify_connection() or self._logout_in_progress:
                return None
            return self.ledger.idle_version(reconciling)

    def _require_new_order_ready(self, symbol=None):
        """未归属成交只阻止新增委托，不阻止健康会话撤销已知订单。"""
        self._require_session_ready()
        controller = self.controller
        if controller is not None:
            controller.checkpoint(self.ledger)
        context = get_order_submission_context() or {}
        bound = context.get("execution_id")
        try:
            self.ledger.require_order_session(bound or self.execution_context.get("execution_id"), bool(bound))
        except ValueError as exc:
            raise CtpRequestError(f"CTP {exc}") from exc
        except RuntimeError as exc:
            raise CtpSessionRecoveryRequired("本轮持仓账本失效，禁止新单") from exc
        if symbol:
            self._require_session_ready(symbol)

    def _index_order_identities(self, orders: list[Order]) -> None:
        """历史查询只补充成交关联，不覆盖实时委托状态。"""
        with self._lock:
            try:
                self.ledger.index_order_identities(orders)
            except RuntimeError as exc:
                raise CtpRequestError(str(exc)) from exc
        self._replay_unassociated_trades()

    orders_prechecked = True

    @override
    def _check_orders(self) -> None:
        self.handle_termination_checkpoint()
        if self._idle_position_version() is None:
            raise CtpRequestError("规划后出现未决委托或成交，请重新执行")

    @override
    def get_account_assets(self, *, positions: Literal["local", "broker"] = "broker") -> AccountAssets:
        """读取虚拟交易所当前资金和持仓观测。"""
        if positions == "local":
            return self.read_execution_assets(self.account_execution_id or self.ledger.execution, refresh_cash=True)
        if self.execution_context.get("execution_id") and self.execution_context.get("trigger_source") in {
            "portfolio_calculation",
            "empty_positions",
        }:
            return self.initial_account_assets()
        if self.ledger.execution is not None:
            return self.read_execution_assets(self.account_execution_id or self.ledger.execution)
        return self._sync_account()

    @override
    def initial_account_assets(self, *, require_positions=False, quantity=False) -> AccountAssets:
        """资金链、独立清仓和规划共用本轮唯一一次柜台持仓查询。"""
        self._require_session_ready()
        try:
            return super().initial_account_assets(require_positions=require_positions, quantity=quantity)
        except RuntimeError as exc:
            if require_positions and not isinstance(exc, CtpRequestError):
                raise CtpRequestError(str(exc)) from exc
            raise

    def _load_initial_assets(self, quantity: bool) -> AccountAssets:
        execution = self.account_execution_id or uuid4().hex
        version = self._idle_position_version(reconciling=True)
        if version is None:
            self.cancel_all_orders()
            version = self._idle_position_version(reconciling=True)
        if version is None:
            raise CtpRequestError("上轮委托或成交尚未核清，已阻断本次下单")
        return self._sync_account(execution=execution, version=version)

    def _sync_account(self, *, execution: str | None = None, version: tuple[int, int] | None = None) -> AccountAssets:
        """只有完整且未跨越交易回报的柜台快照可以重置权益基准。"""
        if not self.ledger.complete:
            self.get_pending_orders()
        capture_command_receipt(self)
        revision = self.ledger.revision
        accounts = self._query_cash()
        positions = self._query_positions()
        assets = self._convert_assets(accounts[-1], positions)
        totals = turnover(assets)
        confirmed = None
        if totals is not None and self.ledger.needs_fills(totals):
            confirmed = self._query_recent_trades_impl()
        with self._lock:
            if execution is not None:
                if version != self._idle_position_version(reconciling=True):
                    raise CtpRequestError("读取初始持仓期间委托或成交发生变化，请重新执行")
                if is_degraded_snapshot_source(assets.source) or any(
                    not isfinite(p.volume)
                    or p.combination_origin
                    or (p.trading_day or self._trading_day) != self._trading_day
                    for p in assets.positions
                ):
                    raise CtpRequestError("初始持仓不完整或有组合仓位，无法建立本轮持仓账本")
            self._require_session_ready()
            try:
                return self._valuation.observe_snapshot(
                    assets,
                    self._trading_day,
                    totals=totals,
                    confirmed=confirmed,
                    execution=execution,
                    revision=revision,
                )
            except AccountRevisionChanged as exc:
                raise CtpRequestError("柜台持仓与委托或逐笔成交尚未对齐，已阻断本次下单") from exc

    def _require_execution_ledger(self, execution: str | None) -> int:
        self._require_session_ready()
        try:
            return self.ledger.execution_revision(execution)
        except RuntimeError as exc:
            raise CtpSessionRecoveryRequired(str(exc)) from exc

    @contextmanager
    def _execution_book(self, execution: str | None):
        book = self.account_orders
        with self._lock:
            self._require_execution_ledger(execution)
            try:
                yield book
            except AccountRevisionChanged as exc:
                raise CtpRequestError(str(exc)) from exc
            except RuntimeError as exc:
                self.account_orders.invalidate_assets()
                raise CtpSessionRecoveryRequired(str(exc)) from exc

    @override
    def read_execution_assets(
        self, execution: str | None, symbol: str | None = None, *, refresh_cash: bool = False
    ) -> AccountAssets:
        """柜台身份和交易日由 CTP 核对，持仓与资金由公共账本读取。"""
        account = None
        if refresh_cash:
            revision = self._require_execution_ledger(execution)
            account = cast(Any, self._query_cash()[-1])
        with self._execution_book(execution) as book:
            if account is None:
                assets = book.ledger.read_assets(symbol, execution)
                if book.ledger.basis_current:
                    return assets
            else:
                assets = book.refresh_cash(revision, account.Balance, account.Available, **account_fields(account))
        local = (self._trading_day, clock_now_iso() if account is None else None)
        symbols = list(dict.fromkeys(pos.symbol for pos in assets.positions))
        if not self._validation_catalog:
            self._ensure_instrument_symbols(symbols)
        quotes, errors = self._valuation_for_symbols(symbols, cache_only=True)
        return value_positions(assets, self._instruments, quotes, errors, local=local)

    def estimate_equity(self, *, subscribed: bool = True) -> dict[str, object] | None:
        """按事件读取行情和持仓，估值不取交易锁。"""
        if not self._trader_ready():
            return {"status": "refresh"}
        cache = self._valuation_quotes
        result = self._valuation.estimate(
            subscribed,
            self._trading_day,
            self._instruments,
            cache,
            self._fresh_valuation_quote_error,
            self._market_status == "ready",
        )
        if not self._trader_ready() or cache is not self._valuation_quotes:
            return {"status": "quotes"}
        return result

    def _hold_trade(self, row):
        self.ledger.ctp_hold(self._trade_identity(row), self._trade_order_key(row), row)

    def _record_trade(self, row):
        """关联、去重、记账与原生发送共用会话锁，交付回调时已释放。"""
        try:
            trade = self._convert_trade(row)
        except _TradeAssociationPending:
            return None
        except CtpRequestError as exc:
            self._invalidate_connection(str(exc))
            return None
        return trade if self.record_trade(trade) else None

    def record_trade(self, trade: Trade) -> bool:
        """按柜台关联的订单、交易所和成交编号记账。"""
        with self._lock:
            if not trade.exchange_id:
                self.account_orders.invalidate_assets()
                return False
            return self.account_orders.trade(
                trade,
                getattr(self._instruments.get(trade.symbol), "VolumeMultiple", None),
                cash_stock=False,
                require_close_split=True,
            )

    def _replay_unassociated_trades(self):
        with self._lock:
            trades = []
            for row, order_id in self.ledger.ctp_ready_trades(self._trading_day):
                trade = self._mapped_trade(row, order_id)
                if self.record_trade(trade):
                    trades.append(trade)
        for trade in trades:
            self._dispatch_trade(trade)

    def _order_fields(self, symbol, order_id):
        fields = self.ledger.ctp_order_fields((symbol, order_id))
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

    def _checkpoint(self, controller):
        controller.checkpoint(self.ledger)

    def _synchronized(self):
        return self.ledger.complete

    def _session_orders(self, query):
        watermark = self.ledger.order_version
        orders = query()
        self.account_orders.replace(orders, watermark)

    def _resolve_trade(self, identity, key, retain):
        with self._lock:
            order_id, ambiguous = self.ledger.ctp_resolve(key)
            if order_id is None or ambiguous:
                self.ledger.ctp_hold(identity, key, retain())
        if ambiguous:
            raise CtpRequestError(f"CTP 成交缺少唯一可验证的订单关联: {key}")
        if order_id is None:
            raise _TradeAssociationPending(f"CTP 成交缺少唯一可验证的订单关联: {key}")
        return order_id

    def _reconcile_trade_keys(self, keys, symbol):
        if self.ledger.missing_order_identities(keys):
            self._index_order_identities(self._query_recent_orders_impl(symbol))

    def _position_quotes(self, symbols):
        return self._valuation_for_symbols(symbols, cache_only=self.ledger.execution is not None)

    def _accepted_orders(self, orders: list[Order]) -> None:
        """快照水位过滤完成后，才向持久化记录器交付委托事实。"""
        recorder = self.order_submission_recorder
        for order in orders:
            if recorder is not None and order.status != OrderStatus.UNKNOWN:
                recorder.broker_result(
                    order.order_id, rejected=order.status == OrderStatus.REJECTED, terminal=order.is_completed()
                )
        if orders and self._ready:
            self._replay_unassociated_trades()
