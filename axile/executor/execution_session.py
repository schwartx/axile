"""按 symbol 绑定的执行代理.

`ExecutionSession` 自身只保留 symbol 局部的临时 memory / audit_context；
账户控制、审计落库、终止状态和 execution 共享查询都委托给 owner runtime。
"""

from __future__ import annotations

import threading
from collections.abc import Callable, Iterator
from contextlib import contextmanager, nullcontext
from contextvars import ContextVar
from typing import TYPE_CHECKING, Literal, cast

from axile.common.logging import LogComponent, bind_log_context
from axile.common.order_param_model import OrderParamModel
from axile.domain.execution import ExecutionEventStatus, ExecutionEventType, ExecutionReasonFamily
from axile.executor.futures_order_intent import is_close_intent, validate_futures_order
from axile.executor.market_data_validation import MarketDataPurpose, MarketDataUnavailableError
from axile.executor.models.order_channel_health import OrderChannelHealth
from axile.executor.models.unified_account_assets import PositionDirection, UnifiedAccountAssets
from axile.executor.models.unified_callback import OrderUpdateCallback, PriceDataCallback, TradeRecordCallback
from axile.executor.models.unified_order import OrderDirection, OrderType, TradeRecord, UnifiedOrder
from axile.executor.models.unified_price import UnifiedPriceData, clone_price_data
from axile.executor.order_cancellation import CancelRequestStatus, cancel_orders
from axile.executor.order_submission_context import order_submission_context
from axile.executor.termination import ExecutionTerminated, wait_or_terminate
from axile.executor.termination_cleanup import (
    TerminationCleanupResult,
    cleanup_query_allowed,
    termination_cleanup_scope,
)

if TYPE_CHECKING:
    from axile.executor.abstract_executor.base import AbstractExecutor
    from axile.executor.algorithms.utils.order_tracker import OrderTracker
    from axile.executor.continuous import ContinuousTask
    from axile.executor.execution_runtime import ExecutionRuntime
    from axile.executor.futures_close_runtime import FuturesCloseRuntimeMixin


type ObjectDict = dict[str, object]
type AuditContext = ObjectDict
type OrderAuditMetadata = ObjectDict


class ExecutionSession:
    """
    单品种执行会话.

    Notes
    -----
    这个对象不是新的执行器实现，而是算法层看到的 symbol 级代理：

    - symbol 局部状态放在 session 上，例如 `memory` 与 `audit_context`
    - execution 共享状态仍然放在 runtime 上
    - 真正的渠道能力最终仍委托给 owner executor
    """

    def __init__(
        self,
        owner: AbstractExecutor,
        symbol: str,
        runtime: ExecutionRuntime | None = None,
        audit_context: AuditContext | None = None,
    ) -> None:
        # session 只保存当前 symbol 的局部视图，避免算法直接接触整场 execution 的可变状态。
        self._owner = owner
        self._runtime = runtime
        self.symbol = symbol
        self.continuous: ContinuousTask | None = None
        self.channel_type = owner.channel_type
        self.logger = bind_log_context(owner.logger, component=LogComponent.ALGORITHM, symbol=symbol)
        self.memory: ObjectDict = {}
        self.trade_rule: ObjectDict = {}
        self.defer_final_position = False
        self.read_local_position_assets: Callable[[], UnifiedAccountAssets] | None = None
        self.cached_position_assets: Callable[[], UnifiedAccountAssets | None] | None = None
        self.futures_order: tuple[OrderDirection, str, bool] | None = None
        self.audit_context: AuditContext = {}
        self._market_data: ContextVar[UnifiedPriceData | None] = ContextVar("session_market_data", default=None)
        self._callbacks: dict[tuple[Callable, Callable], Callable] = {}
        self._audit_seq = 0
        self._audit_seq_lock = threading.Lock()

        if audit_context:
            self.set_audit_context(audit_context)

    def _get_runtime(self) -> ExecutionRuntime | None:
        """返回当前会话绑定的 execution runtime."""
        if self._runtime is not None:
            return self._runtime

        # 某些会话会延迟绑定 runtime，这里回退到 owner 当前 active runtime。
        get_active_runtime = getattr(self._owner, "get_active_execution_runtime", None)
        if callable(get_active_runtime):
            active_runtime = cast("ExecutionRuntime | None", get_active_runtime())
            if active_runtime is not None:
                self._runtime = active_runtime
                return self._runtime
        return None

    def get_current_volume(self, account_assets: UnifiedAccountAssets) -> float:
        """获取当前 symbol 的净持仓数量."""
        return self._owner.get_current_volume(self.symbol, account_assets)

    @property
    def order_param_model(self) -> OrderParamModel:
        """
        当前渠道的订单参数模型.

        Returns
        -------
        OrderParamModel
            owner 声明的模型；owner 未提供（如轻量测试替身）时回退
            ``UNKNOWN``,由算法层按"歧义即失败"处理。
        """
        raw = getattr(self._owner, "order_param_model", None)
        if isinstance(raw, OrderParamModel):
            return raw
        try:
            return OrderParamModel(str(raw)) if raw is not None else OrderParamModel.UNKNOWN
        except ValueError:
            return OrderParamModel.UNKNOWN

    def get_positions(self, account_assets: UnifiedAccountAssets) -> list[tuple[float, PositionDirection]]:
        """获取当前 symbol 的全部方向持仓."""
        return self._owner.get_positions_for_symbol(self.symbol, account_assets)

    def plan_close_orders(
        self, direction: OrderDirection, volume: float, account_assets: UnifiedAccountAssets
    ) -> list[tuple[float, dict[str, object]]]:
        """转发渠道平仓拆单计划；未提供该能力的渠道保持单笔意图。"""
        if self.futures_order is not None:
            expected_direction, offset, protect_today = self.futures_order
            if direction != expected_direction:
                raise ValueError("订单方向与期货执行计划不一致")
            return cast("FuturesCloseRuntimeMixin", self._owner).plan_futures_order(
                self.symbol, direction, volume, account_assets, offset=offset, protect_today=protect_today
            )
        planner = getattr(self._owner, "plan_close_orders", None)
        if callable(planner):
            return cast(
                "list[tuple[float, dict[str, object]]]", planner(self.symbol, direction, volume, account_assets)
            )
        return [(volume, {})]

    @property
    def supports_quote_at_send(self) -> bool:
        """只有在原生发送点校验和定价的执行器才能接收延后报价。"""
        return getattr(self._owner, "supports_quote_at_send", False) is True

    def place_order(
        self,
        direction: OrderDirection,
        order_type: OrderType,
        volume: float,
        price: float = 0,
        *,
        market_data: UnifiedPriceData | None = None,
        market_data_purpose: MarketDataPurpose | None = None,
        quote_price: Callable[[UnifiedPriceData], float] | None = None,
        **kwargs: object,
    ) -> UnifiedOrder:
        """按消费时的行情快照下单，并在账户限流等待后重新校验同一证据。"""
        self.handle_termination_checkpoint()
        if self.trade_rule and self.order_param_model == OrderParamModel.OFFSET:
            kwargs.setdefault("trade_rule", self.trade_rule)
        intent = self.futures_order
        raw = str(kwargs.get("offset_flag", kwargs.get("offset", "")))
        if self.continuous and self.trade_rule.get("avoid_close_today"):
            if not raw:
                raise ValueError("锁今模式需要明确开平意图")
            intent = direction, "open" if raw in {"open", "0"} else "close", True
        if intent is not None:
            expected_direction, offset, protect_today = intent
            if not raw and not is_close_intent(direction, kwargs.get("position_side")):
                raw = "open"
                kwargs["offset_flag"] = raw
            is_open = raw in {"0", "open"}
            if direction != expected_direction or not raw or is_open != (offset == "open"):
                raise ValueError("订单开平意图与期货执行计划不一致")
            validate_futures_order(
                self.symbol, direction, volume, self.get_account_assets(), offset=offset, protect_today=protect_today
            )
        if quote_price is not None:
            if not self.supports_quote_at_send or order_type != OrderType.LIMIT:
                raise ValueError("当前执行器或订单类型不支持发送前定价")
            with self._submission():
                return self._owner.place_order(
                    self.symbol, direction, order_type, volume, 0, quote_price=quote_price, **kwargs
                )
        quote = clone_price_data(market_data if market_data is not None else self._market_data.get())
        purpose: MarketDataPurpose = (
            "order" if order_type != OrderType.MARKET or market_data_purpose == "order" else "sizing"
        )

        def validate() -> None:
            self._require_market_data(quote, purpose=purpose)

        validate()
        with self._submission(validate):
            return self._owner.place_order(self.symbol, direction, order_type, volume, price, **kwargs)

    @contextmanager
    def _submission(self, validate: Callable[[], None] | None = None) -> Iterator[None]:
        task = self.continuous
        with (
            task.lock if task else nullcontext(),
            task.scope() if task else nullcontext(),
            order_submission_context(self.audit_context, validate=validate),
        ):
            if task:
                self.handle_termination_checkpoint()
            yield

    def get_pending_orders(self, *, timeout: float | None = None) -> list[UnifiedOrder]:
        """获取当前 symbol 的未完成订单."""
        if self.continuous:
            self.continuous.runtime.get_execution_query_runtime().invalidate_orders(self.symbol)
        with self._cleanup_on_termination():
            if timeout is None:
                return self._owner._get_pending_orders_for_execution(self.symbol)
            return self._owner._get_pending_orders_for_execution(self.symbol, timeout=timeout)

    def query_trades(self, order_id: str) -> list[TradeRecord]:
        """获取当前 symbol 下指定订单的成交明细."""
        if self.continuous:
            self.continuous.runtime.get_execution_query_runtime().invalidate_trades(self.symbol, order_id)
        return self._owner._query_trades_for_execution(self.symbol, order_id)

    def is_termination_requested(self) -> bool:
        """当前 execution 是否已收到 terminate 请求."""
        runtime = self._get_runtime()
        if runtime is not None:
            return runtime.is_termination_requested()
        return self._owner.is_termination_requested()

    def get_termination_mode(self) -> str | None:
        """读取当前 terminate 模式."""
        runtime = self._get_runtime()
        if runtime is not None:
            return runtime.get_termination_mode()
        return self._owner.get_termination_mode()

    def handle_termination_checkpoint(self) -> None:
        """在当前 symbol 作用域内处理 terminate 检查点."""
        runtime = self._get_runtime()
        if runtime is not None:
            if not runtime.is_termination_requested():
                return
        elif not self._owner.is_termination_requested():
            return

        with self._cleanup_on_termination():
            if runtime is not None:
                runtime.handle_termination_checkpoint(self.symbol)
            else:
                self._owner.handle_termination_checkpoint(self.symbol)

    @contextmanager
    def _cleanup_on_termination(self) -> Iterator[None]:
        """渠道抛出终止后，退出渠道及查询锁再清理当前品种。"""
        try:
            yield
        except ExecutionTerminated as exc:
            target = self._get_runtime() or self._owner
            # 先记录 ACK，再进入有界清理；重入的终止检查点直接抛出，不能递归清理。
            if exc.mode == "cancel_pending" and not cleanup_query_allowed(target):
                getter = getattr(self._owner, "get_account_control_guard", None)
                guard = getter() if callable(getter) else None
                with termination_cleanup_scope(target, guard, self.symbol):
                    result = self._cancel_pending_orders_before_termination()
                exc.cancel_failed_order_ids = result.failed_order_ids
                exc.cancel_attempted = result.attempted
                exc.cancel_details = result.details
                exc.cancel_outcomes = result.cancel_outcomes
                exc.cancel_unconfirmed = not result.query_complete or result.unconfirmed
            raise

    def deadline_remaining_seconds(self) -> float | None:
        """读取整轮执行剩余时间，未设置截止时间时返回 None。"""
        runtime = self._get_runtime()
        return runtime.deadline_remaining_seconds() if runtime is not None else None

    def sleep_or_terminate(self, seconds: float) -> None:
        """协作式片间等待：睡满 ``seconds``，或收到 terminate 请求 / 触及总超时时立即中断.

        替代算法片间的纯阻塞 ``clock.sleep``。等待期间若 ``cancel_event`` 被置位，
        立即唤醒并交由本会话的 :meth:`handle_termination_checkpoint` 走 symbol 维度
        的 ``cancel_pending`` 收尾与抛出，从而让终止在片间即时生效。

        启用 deadline 时，等待时长会被钳到剩余额度以内，并在醒来后重新过一次检查点。
        这是算法真正调用的那份实现（切片类算法拿到的是 ``ExecutionSession``），因此
        总超时能不能在片间及时生效，取决于这里而非 runtime 上的同名方法。

        Parameters
        ----------
        seconds : float
            期望等待的秒数；``<= 0`` 时不等待。

        Raises
        ------
        ExecutionTerminated
            调用时已收到 terminate 请求或已超时，或在等待期间发生上述任一情况。
        """
        runtime = self._get_runtime()
        controller = runtime.termination_controller if runtime is not None else None
        wait_or_terminate(
            seconds,
            deadline_remaining=runtime.deadline_remaining_seconds() if runtime is not None else None,
            cancel_event=None if controller is None else controller.cancel_event,
            # 必须传本会话的检查点：它才会先清理当前 symbol 挂单、再把撤单和终态证据挂到异常上。
            checkpoint=self.handle_termination_checkpoint,
        )

    def position_after_close(
        self,
        tracker: OrderTracker,
        direction: OrderDirection,
        current: float,
        target: float,
        assets: UnifiedAccountAssets,
    ) -> float | None:
        """由渠道确认平仓后的持仓，证据不足时交回调用方查询。"""
        confirm = getattr(self._owner, "position_after_close", None)
        return None if confirm is None else confirm(self, tracker, direction, current, target, assets)

    def get_account_assets(
        self, *, force_refresh: bool = False, positions: Literal["local", "broker"] | None = None
    ) -> UnifiedAccountAssets:
        """获取账户资产快照."""
        if positions == "local" and self.read_local_position_assets is not None:
            return self.read_local_position_assets()
        if positions is None and not force_refresh and self.cached_position_assets is not None:
            assets = self.cached_position_assets()
            if assets is not None:
                return assets
            if self.read_local_position_assets is not None:
                return self.read_local_position_assets()
        return self._owner.get_account_assets()

    def get_market_data(self) -> UnifiedPriceData | None:
        """获取当前 symbol 的行情快照."""
        quote = self._owner.get_market_data([self.symbol]).get(self.symbol)
        self._require_market_data(quote, purpose="sizing")
        self._market_data.set(clone_price_data(quote))
        return quote

    def _require_market_data(self, quote: UnifiedPriceData | None, *, purpose: MarketDataPurpose) -> None:
        error = self.market_data_error(quote, purpose=purpose)
        if error is None:
            return
        self.emit_audit_event(
            event_type=ExecutionEventType.SYMBOL_SKIPPED,
            status=ExecutionEventStatus.WARNING,
            reason_family=ExecutionReasonFamily.MARKET_RULE,
            reason_code=MarketDataUnavailableError.reason_code,
            details={
                "reason": error,
                "quote_timestamp": None if quote is None else quote.timestamp,
                "checked_at": self._owner.market_data_now(),
                "source": None if quote is None else quote.extra.get("source"),
                "time_basis": None if quote is None else quote.extra.get("time_basis", "exchange"),
            },
        )
        raise MarketDataUnavailableError(self.symbol, error)

    def market_data_error(
        self, quote: UnifiedPriceData | None, *, purpose: MarketDataPurpose = "order", now: float | None = None
    ) -> str | None:
        """转发渠道规则，并拒绝其他品种的行情证据。"""
        if quote is not None and quote.symbol != self.symbol:
            return "行情品种不匹配"
        return self._owner.market_data_error(quote, purpose=purpose, now=now)

    def get_tick_size(self) -> float | None:
        """获取当前 symbol 的最小价格变动单位."""
        return self._owner.get_tick_size(self.symbol)

    def get_order_volume_bounds(
        self, order_type: OrderType = OrderType.LIMIT, trade_rule: dict[str, object] | None = None
    ) -> tuple[int | None, int | None] | None:
        """获取当前品种数量边界；渠道不支持时返回 None，保留小数数量语义。"""
        if trade_rule is None:
            trade_rule = self.trade_rule
        getter = getattr(self._owner, "get_order_volume_bounds", None)
        return (
            cast("tuple[int | None, int | None] | None", getter(self.symbol, order_type, trade_rule))
            if callable(getter)
            else None
        )

    def get_min_notional(self) -> float | None:
        """获取当前 symbol 下单的最小名义价值."""
        return self._owner.get_min_notional(self.symbol)

    def _register(
        self, register: Callable, unregister: Callable, callback: Callable, handler: Callable | None = None
    ) -> None:
        task = self.continuous
        key = unregister, callback
        if key in self._callbacks:
            return
        invoke = handler or callback

        def bound(value):
            if task is not None and not task.stop.is_set() and value.symbol == self.symbol:
                with task.scope():
                    invoke(value)

        wrapped = bound if task else invoke
        self._callbacks[key] = wrapped
        register(wrapped, self.symbol)

    def _unregister(self, unregister: Callable, callback: Callable) -> None:
        wrapped = self._callbacks.pop((unregister, callback), None)
        if wrapped is not None:
            unregister(wrapped, self.symbol)

    def clear_callbacks(self) -> None:
        """退出时移除该会话尚未注销的订阅。"""
        for unregister, callback in list(self._callbacks):
            self._unregister(unregister, callback)

    def register_order_callback(self, callback: OrderUpdateCallback) -> None:
        """注册当前 symbol 的订单回调."""
        self._register(
            self._owner.register_order_callback_for_symbol, self._owner.unregister_order_callback_for_symbol, callback
        )

    def register_price_callback(self, callback: PriceDataCallback, *, bind_order_context: bool = True) -> None:
        """注册当前 symbol 的行情回调。

        Parameters
        ----------
        callback : PriceDataCallback
            接收原始行情的回调函数。
        bind_order_context : bool, default True
            是否冻结盘口并绑定回调内下单的隐式报价证据。纯统计回调可关闭；
            关闭后若需下单，必须显式提供行情证据。
        """

        def on_price(price_data: UnifiedPriceData) -> None:
            # 回调只能为自身的同步下单提供证据，不能替换另一个调用正在使用的报价。
            token = self._market_data.set(clone_price_data(price_data) if bind_order_context else None)
            try:
                callback(price_data)
            finally:
                self._market_data.reset(token)

        self._register(
            self._owner.register_price_callback_for_symbol,
            self._owner.unregister_price_callback_for_symbol,
            callback,
            on_price,
        )

    def register_trade_callback(self, callback: TradeRecordCallback) -> None:
        """注册当前 symbol 的成交回调."""
        self._register(
            self._owner.register_trade_callback_for_symbol, self._owner.unregister_trade_callback_for_symbol, callback
        )

    def unregister_order_callback(self, callback: OrderUpdateCallback) -> None:
        """注销当前 symbol 的订单回调."""
        self._unregister(self._owner.unregister_order_callback_for_symbol, callback)

    def unregister_price_callback(self, callback: PriceDataCallback) -> None:
        """注销当前 symbol 的价格回调."""
        self._unregister(self._owner.unregister_price_callback_for_symbol, callback)

    def unregister_trade_callback(self, callback: TradeRecordCallback) -> None:
        """注销当前 symbol 的成交回调."""
        self._unregister(self._owner.unregister_trade_callback_for_symbol, callback)

    def is_monitoring(self) -> bool:
        """检查共享 runtime 是否正在监控."""
        return self._owner.is_monitoring()

    def cancel_order(self, order_id: str) -> bool:
        """撤销当前 symbol 的指定订单."""
        with self._cleanup_on_termination():
            return self._owner.cancel_order(self.symbol, order_id)

    def reconcile_terminal_order(
        self, symbol: str, order_id: str, *, timeout: float | None = None
    ) -> UnifiedOrder | None:
        """
        REST 对账兜底：查询单个订单的真实终态，若已终态则补发终态事件.

        WebSocket 订单回报丢帧时，``OrderTracker`` 会对“本地仍视为 pending、但已从
        交易所挂单列表消失”的订单调用本方法做 REST 单查收敛。能力由底层 owner 提供
        owner 未提供时返回 ``None``，行为等价于跳过对账，
        保持 CTP / GM 等渠道原有语义不变。

        Parameters
        ----------
        symbol : str
            交易对代码。
        order_id : str
            订单 ID。
        timeout : float | None
            撤单确认阶段传给 CTP / TQ 的查询剩余时间。

        Returns
        -------
        UnifiedOrder | None
            已终态订单；owner 不支持、未终态或查询失败时返回 ``None``。
        """
        owner_reconcile = getattr(self._owner, "reconcile_terminal_order", None)
        if not callable(owner_reconcile):
            return None
        with self._cleanup_on_termination():
            terminal = cast(
                "UnifiedOrder | None",
                owner_reconcile(symbol, order_id)
                if timeout is None
                else owner_reconcile(symbol, order_id, timeout=timeout),
            )
        if terminal is not None and terminal.is_completed():
            book = getattr(self._owner, "account_orders", None)
            if book is not None:
                book.apply(terminal)
        return terminal

    def get_order_channel_health(self) -> OrderChannelHealth:
        """
        查询订单回报通道（WebSocket）健康度，供 tracker 调节 REST 对账频率.

        能力由底层 owner 提供；owner 未提供时返回
        ``OrderChannelHealth.UNKNOWN``，令 tracker 保持无 WS 渠道的默认对账节奏。

        Returns
        -------
        OrderChannelHealth
            当前订单回报通道健康度。
        """
        owner_health = getattr(self._owner, "get_order_channel_health", None)
        if not callable(owner_health):
            return OrderChannelHealth.UNKNOWN
        return cast("OrderChannelHealth", owner_health())

    def expect_order_ack(self, order_id: str) -> None:
        """
        为刚下达的订单登记 WebSocket 回报探针（能力由 owner 提供）.

        owner 未实现时静默跳过，保持无 WebSocket 概念渠道的行为不变。

        Parameters
        ----------
        order_id : str
            刚下单返回的订单 ID。
        """
        owner_expect = getattr(self._owner, "expect_order_ack", None)
        if callable(owner_expect):
            owner_expect(order_id)

    def _cancel_pending_orders_before_termination(self) -> TerminationCleanupResult:
        """在 terminate(cancel_pending) 模式下查询并逐笔撤销当前 symbol 挂单."""
        try:
            pending_orders = self.get_pending_orders()
        except Exception as exc:
            if isinstance(exc, (MemoryError, ExecutionTerminated)) or getattr(exc, "requires_session_recovery", False):
                raise
            self.logger.warning(f"terminate 查询挂单失败: {exc}")
            return TerminationCleanupResult(unconfirmed=True)

        # 查询缺失不代表终态，终止清理还须覆盖账本中保留的本品种旧单。
        book = getattr(self._owner, "account_orders", None)
        if book is not None:
            retained = {(order.symbol, order.order_id): order for order in pending_orders}
            retained.update(
                ((order.symbol, order.order_id), order)
                for order in book.snapshot()["data"]
                if order.symbol == self.symbol
            )
            pending_orders = list(retained.values())

        result = cancel_orders(
            pending_orders,
            cancel=lambda _symbol, order_id: self.cancel_order(order_id),
            reconcile=self.reconcile_terminal_order,
        )
        return TerminationCleanupResult(
            query_complete=True,
            attempted=result.attempted,
            failed_order_ids=[
                order_id
                for (_, order_id), item in result.orders.items()
                if item.request_status == CancelRequestStatus.FAILED
            ],
            unconfirmed=bool(result.unconfirmed),
            details=result.details,
            cancel_outcomes=result.outcomes,
        )

    def set_audit_context(self, context: AuditContext) -> None:
        """设置当前 symbol 会话的审计上下文."""
        self.audit_context = dict(context)
        with self._audit_seq_lock:
            self._audit_seq = 0

    def next_audit_seq(self) -> int:
        """获取当前 symbol 会话内递增的审计序号."""
        with self._audit_seq_lock:
            self._audit_seq += 1
            return self._audit_seq

    def register_order_audit_metadata(self, order_id: str, metadata: OrderAuditMetadata) -> None:
        """将订单元数据注册到共享 runtime."""
        stored_metadata = dict(metadata)
        if self.audit_context:
            stored_metadata.setdefault("audit_context", dict(self.audit_context))
        self._owner.register_order_audit_metadata(order_id, stored_metadata)

    def get_order_audit_metadata(self, order_id: str) -> OrderAuditMetadata:
        """读取共享 runtime 中的订单元数据."""
        return self._owner.get_order_audit_metadata(order_id)

    @property
    def has_audit_sink(self) -> bool:
        """运行中的执行可写入审计时启用查仓前的持久保护。"""
        runtime = self._get_runtime()
        return runtime is not None and runtime.audit_sink is not None

    def emit_audit_event(
        self,
        *,
        event_type: object,
        status: object,
        reason_family: object,
        reason_code: str,
        symbol: str | None = None,
        intent_id: str | None = None,
        order_id: str | None = None,
        client_order_id: str | None = None,
        ts_exchange: str | None = None,
        seq: int | None = None,
        details: dict[str, object] | None = None,
        audit_context: AuditContext | None = None,
    ) -> bool:
        """写入当前 symbol 会话的审计事件."""
        runtime = self._get_runtime()
        if runtime is not None:
            return runtime.emit_audit_event(
                event_type=event_type,
                status=status,
                reason_family=reason_family,
                reason_code=reason_code,
                symbol=symbol or self.symbol,
                intent_id=intent_id,
                order_id=order_id,
                client_order_id=client_order_id,
                ts_exchange=ts_exchange,
                seq=seq,
                details=details,
                audit_context=audit_context or self.audit_context,
            )
        return self._owner.emit_audit_event(
            event_type=event_type,
            status=status,
            reason_family=reason_family,
            reason_code=reason_code,
            symbol=symbol or self.symbol,
            intent_id=intent_id,
            order_id=order_id,
            client_order_id=client_order_id,
            ts_exchange=ts_exchange,
            seq=seq if seq is not None else self.next_audit_seq(),
            details=details,
            audit_context=audit_context or self.audit_context,
        )

    def emit_audit_artifact(
        self,
        *,
        artifact_type: object,
        content: dict[str, object],
    ) -> bool:
        """写入当前 symbol 会话的审计附件."""
        runtime = self._get_runtime()
        if runtime is not None:
            return runtime.emit_audit_artifact(
                artifact_type=artifact_type,
                content=content,
                audit_context=self.audit_context,
            )
        return self._owner.emit_audit_artifact(
            artifact_type=artifact_type,
            content=content,
            audit_context=self.audit_context,
        )
