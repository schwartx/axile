"""`AbstractExecutor` 的公开 facade 默认实现.

本文件承载公开下单/查单/撤单接口、symbol-scoped callback 包装，
以及 `empty_positions()` 这类面向调用方的薄入口逻辑。
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

from axile.common.order_param_model import OrderParamModel
from axile.common.serialization import parse_input
from axile.executor.abstract_executor.execution_runtime_host import _executor
from axile.executor.abstract_executor.support import _coerce_object_dict, _coerce_trade_rules
from axile.executor.account_control.transport import dispatch
from axile.executor.callbacks import OrderUpdateCallback, PriceDataCallback, TradeCallback
from axile.executor.constants.trading import OrderDirection, OrderType
from axile.executor.futures_close_policy import FuturesClosePolicy
from axile.executor.market_data_validation import MarketDataUnavailableError
from axile.executor.models.execution_result import ExecutionStatus
from axile.executor.models.value_conversion import PriceValueConversion
from axile.executor.order_cancellation import CancelNotAllowedError
from axile.executor.order_input_validation import normalize_order_enums
from axile.executor.order_submission_context import (
    get_order_submission_context,
    get_order_submission_validator,
    order_submission_context,
)
from axile.executor.replay_actions import replay_operation
from axile.executor.request import DEFAULT_EXECUTION_TIMEOUT_SECONDS, as_timeout_int
from axile.executor.termination import ExecutionTerminated
from axile.server._native._trading import AccountAssets, Order, StandardInput, StandardOutput, Trade

if TYPE_CHECKING:
    from axile.executor.models.account_config import AccountConfig

DEFAULT_CLEAR_TIMEOUT = 10 * DEFAULT_EXECUTION_TIMEOUT_SECONDS
"""清仓路径的默认总超时秒数（调用方未显式指定时使用）。.

Notes
-----
刻意比调仓的默认额度宽得多，故按 :data:`DEFAULT_EXECUTION_TIMEOUT_SECONDS` 的倍数表达：
两者是同一个概念的两档取值，写成独立字面量会让这个 10 倍差在各自的定义处都看不见。

清仓是应急去风险动作，**跑久了不如被截断一半糟糕**：
中途终止会把仓位留在账上，而这正是清仓要消除的东西。而串行下单的渠道（CTP / GM
均不支持按品种并行）一次清仓的总时长约为 ``品种数 × max_wait_seconds``，用调仓那档
额度会让稍多品种的清仓稳定半途而废。这里仍保留一个上限，只是把它放在「明显异常」而非
「业务节奏」的量级上。
"""


class AbstractExecutorFacadeMixin:
    """承载 AbstractExecutor 的公开 facade 默认实现."""

    def replay_interest_symbols(self) -> dict[str, list[str]]:
        """只返回缓存关联品种，不生成回放事实或查询交易柜台。"""
        return {"orders": _executor(self).account_orders.known_symbols(), "positions": []}

    @replay_operation("place_order")
    def place_order(
        self,
        symbol: str,
        direction: OrderDirection,
        order_type: OrderType,
        volume: float,
        price: float = 0,
        *,
        _reservation: int | None = None,
        _conversion: PriceValueConversion | None = None,
        **kwargs: object,
    ) -> Order:
        """
        按账本占用发送委托并登记回执。

        Parameters
        ----------
        symbol : str
            下单品种代码。
        direction : OrderDirection
            买卖方向。
        order_type : OrderType
            订单类型。
        volume : float
            委托数量。
        price : float, default=0
            委托价格。
        **kwargs : object
            透传给底层下单实现的扩展字段。

        Returns
        -------
        Order
            下单后返回的统一订单对象。
        """
        executor = _executor(self)
        normalized_symbol = executor._normalize_symbol(symbol)
        return dispatch(
            executor,
            "place_order",
            lambda confirm: self._submit_order(
                confirm, normalized_symbol, direction, order_type, volume, price, _reservation, _conversion, kwargs
            ),
            symbol=normalized_symbol,
            ticket=_reservation,
        )

    def _submit_order(
        self, confirm, normalized_symbol, direction, order_type, volume, price, _reservation, _conversion, kwargs
    ):
        executor = _executor(self)
        validator = get_order_submission_validator()
        reservation = _reservation if validator is not None else None
        with executor.account_orders.sending(normalized_symbol, reservation):
            try:
                direction, order_type = normalize_order_enums(direction, order_type)
                if validator is not None:
                    validator()

                    def at_send() -> None:
                        validator()
                        confirm()
                        if reservation is not None:
                            executor.ledger.sending(normalized_symbol, reservation)
                        else:
                            executor.ledger.check_submission(normalized_symbol)

                    with order_submission_context(get_order_submission_context() or {}, validate=at_send):
                        order = executor._place_order_impl(
                            normalized_symbol, direction, order_type, volume, price, **kwargs
                        )
                else:
                    query_symbol, quote_symbol = executor._market_data_order_symbols(normalized_symbol)
                    quote = executor.get_market_data([query_symbol]).get(quote_symbol)
                    purpose = "sizing" if order_type == OrderType.MARKET else "order"

                    def validate() -> None:
                        executor.account_orders.check_submission(normalized_symbol)
                        error = (
                            "行情品种不匹配"
                            if quote is not None
                            and not executor._market_data_matches_order_symbol(normalized_symbol, quote)
                            else executor.market_data_error(quote, purpose=purpose)
                        )
                        if error is not None:
                            raise MarketDataUnavailableError(normalized_symbol, error)

                    validate()

                    def direct_send():
                        validate()
                        confirm()

                    with order_submission_context(get_order_submission_context() or {}, validate=direct_send):
                        order = executor._place_order_impl(
                            normalized_symbol, direction, order_type, volume, price, **kwargs
                        )
                if _conversion is not None:
                    order = order.with_conversion(_conversion)
                executor.account_orders.submitted(normalized_symbol, reservation, order)
            except Exception as exc:
                unknown = not isinstance(exc, MarketDataUnavailableError)
                if reservation is not None:
                    unknown = executor.ledger.fail_send(
                        normalized_symbol,
                        reservation,
                        getattr(exc, "return_code", None) is not None or getattr(exc, "order_rejected", False),
                    )
                executor.account_orders.activity.record_failure(
                    "place_order",
                    normalized_symbol,
                    None,
                    getattr(exc, "execution_error", None) or "下单未确认成功，请查看执行详情；未据此认定订单已结束",
                    outcome="unknown" if unknown else "blocked",
                )
                raise
        return order

    def refresh_pending_orders(self, symbol: str | None = None, *, _reservation: int | None = None) -> None:
        """一次柜台查询更新同一账户委托索引，执行引擎无需导出订单列表。"""
        executor = _executor(self)
        normalized = None if symbol is None else executor._normalize_symbol(symbol)

        def refresh():
            watermark = executor.account_orders.begin_sync()
            orders = executor._get_pending_orders_impl(normalized)
            executor.account_orders.replace(orders, watermark, symbol=normalized)

        dispatch(
            executor,
            "query_order",
            refresh,
            symbol=normalized,
            ticket=_reservation,
            metadata={"query_scope": "snapshot" if symbol is None else "symbol"},
        )

    def get_pending_orders(self, symbol: str | None = None) -> list[Order]:
        """对外提供完成查询后的最新委托。"""
        executor = _executor(self)
        executor.refresh_pending_orders(symbol)
        return executor.account_orders.pending(None if symbol is None else executor._normalize_symbol(symbol))

    def query_trades(self, symbol: str, order_id: str, *, _reservation: int | None = None) -> list[Trade]:
        """
        获取指定订单的成交明细.

        Parameters
        ----------
        symbol : str
            品种代码。
        order_id : str
            订单标识。

        Returns
        -------
        list[Trade]
            指定订单关联的成交明细列表。
        """
        executor = _executor(self)
        symbol = executor._normalize_symbol(symbol)
        return dispatch(
            executor,
            "query_trades",
            lambda: executor._query_trades_impl(symbol, order_id),
            symbol=symbol,
            ticket=_reservation,
            metadata={"order_id": str(order_id)},
        )

    def cancel_all_orders(self) -> dict[tuple[str, str], float]:
        """
        撤销当前账户全部未完成订单，返回撤单期间各委托新增成交的有符号数量。

        Raises
        ------
        RuntimeError
            当存在订单撤销失败时抛出。
        """
        executor = _executor(self)
        from axile.executor.execution_pump import failure

        executor.refresh_pending_orders(None)
        sweep = executor.ledger.begin_cancel()
        issue = None
        try:
            while (cmd := sweep.advance(executor.ledger, issue)) is not None:
                issue = None
                try:
                    if cmd.kind == "cancel":
                        if not executor.cancel_order(*cmd.key):
                            issue = ("COMMON.CANCEL.FAILED", "撤单失败，订单终态尚未确认", True, None)
                    elif cmd.kind == "reconcile":
                        executor.reconcile_terminal_order(*cmd.key)
                    else:
                        executor.repair_order_trades(*cmd.key)
                except (MemoryError, ExecutionTerminated):
                    raise
                except Exception as exc:
                    if getattr(exc, "requires_session_recovery", False):
                        raise
                    issue = failure(exc)
        finally:
            deltas, pending = sweep.finish(executor.ledger)
        if pending is not None:
            restricted, details = pending
            message = f"旧委托尚未确认结束，停止新增委托: {details}"
            error = CancelNotAllowedError(message) if restricted else RuntimeError(message)
            setattr(error, "execution_error", message)
            raise error
        return deltas

    def reconcile_terminal_order(
        self, symbol: str, order_id: str, *, _reservation: int | None = None, **kwargs: Any
    ) -> Order | None:
        """执行核对、管理查询及清理共用一次单笔查询授权。"""
        executor = _executor(self)
        symbol = executor._normalize_symbol(symbol)

        def reconcile():
            watermark = executor.account_orders.begin_sync()
            report = self._reconcile_terminal_order_impl(symbol, order_id, **kwargs)
            return self._accept_order_query((symbol, order_id), report, watermark, project=_reservation is None)

        return dispatch(
            executor, "query_order", reconcile, symbol=symbol, ticket=_reservation, metadata={"order_id": str(order_id)}
        )

    def _reconcile_terminal_order_impl(self, symbol: str, order_id: str) -> Order | None:
        """返回柜台单笔事实。渠道无查询接口时账本沿用已确认的回报。"""
        return None

    def _accept_order_query(
        self, key: tuple[str, str], report: Order | None, watermark: int, *, project: bool
    ) -> Order | None:
        executor = _executor(self)
        terminal, repair = executor.account_orders.confirm(key, report, watermark, project=project)
        if repair:
            try:
                self.repair_order_trades(*key)
            except (MemoryError, ExecutionTerminated):
                raise
            except Exception as exc:
                executor.logger.warning(f"订单 {key} 已确认终态，但成交明细补查失败: {exc}")
        return terminal

    def repair_order_trades(self, symbol: str, order_id: str, *, reservation: int | None = None) -> None:
        """执行账本下发的成交补查，按实时成交入口逐笔交付。"""
        executor = _executor(self)
        rows = (
            executor.query_trades(symbol, order_id)
            if reservation is None
            else executor.query_trades(symbol, order_id, _reservation=reservation)
        )
        for trade in rows:
            if (trade.symbol, trade.order_id) != (symbol, order_id):
                raise ValueError("补查成交与查询委托身份不一致")
            executor.record_trade(trade)

    def handle_termination_checkpoint(self, symbol: str | None = None) -> None:
        """
        在执行检查点响应 terminate 请求.

        Parameters
        ----------
        symbol : str | None, default=None
            当前执行检查点对应的品种代码。
        """
        executor = _executor(self)
        runtime = executor.get_active_execution_runtime()
        if runtime is not None:
            runtime.handle_termination_checkpoint(symbol)
            return

        executor.require_execution_runtime().handle_termination_checkpoint(symbol)

    def register_order_callback_for_symbol(
        self,
        callback: OrderUpdateCallback,
        symbol: str,
    ) -> None:
        """
        按品种注册订单回调.

        Parameters
        ----------
        callback : OrderUpdateCallback
            订单回调函数。
        symbol : str
            目标品种代码。

        Notes
        -----
        默认实现会回退到全局注册。
        """
        _ = symbol
        _executor(self).register_order_callback(callback)

    def register_price_callback_for_symbol(
        self,
        callback: PriceDataCallback,
        symbol: str,
    ) -> None:
        """
        按品种注册价格回调.

        Parameters
        ----------
        callback : PriceDataCallback
            价格回调函数。
        symbol : str
            目标品种代码。

        Notes
        -----
        默认实现会回退到全局注册。
        """
        _ = symbol
        _executor(self).register_price_callback(callback)

    def unregister_order_callback_for_symbol(
        self,
        callback: OrderUpdateCallback,
        symbol: str,
    ) -> None:
        """
        按品种注销订单回调.

        Parameters
        ----------
        callback : OrderUpdateCallback
            订单回调函数。
        symbol : str
            目标品种代码。

        Notes
        -----
        默认实现会回退到全局注销。
        """
        _ = symbol
        _executor(self).unregister_order_callback(callback)

    def unregister_price_callback_for_symbol(
        self,
        callback: PriceDataCallback,
        symbol: str,
    ) -> None:
        """
        按品种注销价格回调.

        Parameters
        ----------
        callback : PriceDataCallback
            价格回调函数。
        symbol : str
            目标品种代码。

        Notes
        -----
        默认实现会回退到全局注销。
        """
        _ = symbol
        _executor(self).unregister_price_callback(callback)

    def register_trade_callback_for_symbol(
        self,
        callback: TradeCallback,
        symbol: str,
    ) -> None:
        """
        按品种注册成交回调.

        Parameters
        ----------
        callback : TradeCallback
            成交回调函数。
        symbol : str
            目标品种代码。

        Notes
        -----
        默认实现会回退到全局注册。
        """
        _ = symbol
        register_trade_callback = getattr(_executor(self), "register_trade_callback", None)
        if callable(register_trade_callback):
            register_trade_callback(callback)

    def unregister_trade_callback_for_symbol(
        self,
        callback: TradeCallback,
        symbol: str,
    ) -> None:
        """
        按品种注销成交回调.

        Parameters
        ----------
        callback : TradeCallback
            成交回调函数。
        symbol : str
            目标品种代码。

        Notes
        -----
        默认实现会回退到全局注销。
        """
        _ = symbol
        unregister_trade_callback = getattr(_executor(self), "unregister_trade_callback", None)
        if callable(unregister_trade_callback):
            unregister_trade_callback(callback)

    def get_tick_size(self, symbol: str) -> float | None:
        """
        获取交易品种的最小价格变动单位.

        Parameters
        ----------
        symbol : str
            品种代码。

        Returns
        -------
        float | None
            最小价格变动单位；默认实现未知时返回 ``None``。
        """
        _ = symbol
        return None

    def get_min_notional(self, symbol: str) -> float | None:
        """
        获取交易品种下单的最小名义价值.

        Parameters
        ----------
        symbol : str
            品种代码。

        Returns
        -------
        float | None
            最小名义价值（单位为计价货币）；默认实现未知时返回 ``None``。
        """
        _ = symbol
        return None

    @replay_operation("cancel_order")
    def cancel_order(self, symbol: str, order_id: str, *, _reservation: int | None = None) -> bool:
        """
        撤销指定订单.

        Parameters
        ----------
        symbol : str
            品种代码。
        order_id : str
            需要撤销的订单标识。

        Returns
        -------
        bool
            撤单提交成功时返回 ``True``。

        Raises
        ------
        CancelNotAllowedError
            当前明确禁止撤单且请求未发送；原委托仍须跟踪。
        """
        executor = _executor(self)
        normalized_symbol = executor._normalize_symbol(symbol)
        return dispatch(
            executor,
            "cancel_order",
            lambda confirm: self._submit_cancel(confirm, normalized_symbol, order_id),
            symbol=normalized_symbol,
            ticket=_reservation,
            metadata={"order_id": str(order_id)},
        )

    def _submit_cancel(self, confirm, normalized_symbol: str, order_id: str) -> bool:
        executor = _executor(self)
        try:
            validator = get_order_submission_validator()

            def check_cancel():
                if validator is not None:
                    validator()
                confirm()

            with order_submission_context(get_order_submission_context() or {}, validate=check_cancel):
                canceled = executor._cancel_order_impl(normalized_symbol, order_id)
        except Exception as exc:
            rejected = getattr(exc, "cancel_rejected", False)
            outcome = "blocked" if isinstance(exc, CancelNotAllowedError) else "unknown"
            executor.account_orders.activity.record_failure(
                "cancel_order",
                normalized_symbol,
                order_id,
                getattr(exc, "execution_error", None) or "撤单未确认成功，请核对订单状态",
                outcome="rejected" if rejected else outcome,
            )
            if rejected:
                return False
            raise
        if canceled:
            executor.ledger.expire_orders()
        else:
            executor.account_orders.activity.record_failure(
                "cancel_order", normalized_symbol, order_id, "撤单未提交成功或结果待确认", outcome="unknown"
            )
        return canceled

    def query_recent_orders(self, symbol: str | None = None) -> list[Order]:
        """读取渠道可查询的近期委托，具体时间范围由渠道声明。"""
        normalized = None if symbol is None else _executor(self)._normalize_symbol(symbol)
        return dispatch(self, "query_order", lambda: self._query_recent_orders_impl(symbol), symbol=normalized)

    def _query_recent_orders_impl(self, symbol: str | None = None) -> list[Order]:
        """外部渠道未实现历史查询时明确报告能力缺失。"""
        raise NotImplementedError("渠道尚未支持近期委托查询")

    def query_recent_trades(self, symbol: str | None = None) -> list[Trade]:
        """读取账户近期逐笔成交，不按某一次 execution 过滤。"""
        normalized = None if symbol is None else _executor(self)._normalize_symbol(symbol)
        return dispatch(self, "query_trades", lambda: self._query_recent_trades_impl(symbol), symbol=normalized)

    def _query_recent_trades_impl(self, symbol: str | None = None) -> list[Trade]:
        """外部渠道未实现历史查询时明确报告能力缺失。"""
        raise NotImplementedError("渠道尚未支持近期成交查询")

    def _get_operation_display(self, order: Order) -> str:
        """
        返回默认的订单操作显示文本.

        Parameters
        ----------
        order : Order
            需要展示的订单对象。

        Returns
        -------
        str
            默认的买卖方向展示文本。
        """
        return "买入" if order.direction == OrderDirection.BUY else "卖出"

    def empty_positions(
        self,
        cleanup: bool = True,
        retain_runtime: bool = False,
        **kwargs: object,
    ) -> StandardOutput:
        """
        执行统一清仓流程.

        Parameters
        ----------
        cleanup : bool, default=True
            执行完成后是否清理资源。
        retain_runtime : bool, default=False
            执行完成后是否保留当前 runtime。
        **kwargs : object
            透传给清仓流程的扩展配置，例如算法、交易规则和通知配置。

        Returns
        -------
        StandardOutput
            清仓流程返回的统一输出对象。

        Raises
        ------
        ValueError
            当账户配置缺失时抛出。
        """
        executor = _executor(self)
        try:
            return self._empty_positions(cleanup, retain_runtime, kwargs)
        finally:
            if not retain_runtime and executor.account_orders.execution is not None:
                executor.account_orders.end_execution()

    def _empty_positions(self, cleanup: bool, retain_runtime: bool, kwargs: dict[str, object]) -> StandardOutput:
        executor = _executor(self)
        notification_snapshot = kwargs.pop("notification_snapshot", None)
        if not isinstance(notification_snapshot, dict):
            notification_snapshot = None
        account_assets = executor.initial_account_assets()
        curr_target, last_target = executor.ledger.clear_targets(
            executor.order_param_model in (OrderParamModel.OFFSET, OrderParamModel.POSITION_SIDE)
        )
        if not executor.account_config and not (
            curr_target
            or kwargs.get("pending_order_terminals")
            or kwargs.get("pending_positions")
            or executor.ledger.needs_recovery()
        ):
            return self._create_empty_positions_noop_output(account_assets)

        account_config = executor.account_config
        if not account_config:
            raise ValueError("账户配置不能为空，请确保在初始化时传入account_config")

        standard_input = self._build_empty_positions_standard_input(
            account_config=account_config,
            last_target=last_target,
            curr_target=curr_target,
            kwargs=kwargs,
        )

        if notification_snapshot:
            return executor.execute(
                standard_input,
                cleanup=cleanup,
                retain_runtime=retain_runtime,
                notification_snapshot=notification_snapshot,
            )
        return executor.execute(standard_input, cleanup=cleanup, retain_runtime=retain_runtime)

    def _build_empty_positions_standard_input(
        self,
        *,
        account_config: AccountConfig,
        last_target: dict[str, float],
        curr_target: dict[str, float],
        kwargs: dict[str, object],
    ) -> StandardInput:
        """
        解析清仓配置并直接构造标准输入.

        Parameters
        ----------
        account_config : object
            当前执行器持有的账户配置。
        last_target : dict[str,float]
            清仓前的持仓权重。
        curr_target : dict[str, float]
            已根据当前可用持仓整理好的清仓目标。
        kwargs : dict[str, object]
            调用方传入的额外清仓配置。

        Returns
        -------
        StandardInput
            传给统一执行引擎的清仓标准输入。
        """
        executor = _executor(self)
        forbidden_symbols_raw = kwargs.get("forbidden_symbols", [])
        forbidden_symbols = (
            [symbol for symbol in forbidden_symbols_raw if isinstance(symbol, str)]
            if isinstance(forbidden_symbols_raw, list)
            else []
        )
        feishu_key_raw = kwargs.get("feishu_key")
        notification_code_raw = kwargs.get("execution_notification_code")
        timeout_raw = kwargs.get("execution_timeout")
        result = StandardInput(
            curr_target=curr_target,
            last_target=last_target,
            trade_rules=_coerce_trade_rules(kwargs.get("trade_rules", {})),
            futures_close_policy=parse_input(
                FuturesClosePolicy, _coerce_object_dict(kwargs.get("futures_close_policy", {}))
            ),
            algorithm=_coerce_object_dict(kwargs.get("algorithm", executor._get_default_algorithm())),
            forbidden_symbols=forbidden_symbols,
            feishu_key=feishu_key_raw if isinstance(feishu_key_raw, str) else None,
            execution_notification_code=notification_code_raw if isinstance(notification_code_raw, str) else None,
            feishu_account=_coerce_object_dict(kwargs.get("feishu_account", {})),
            close_all_positions=True,
            pending_positions=kwargs.get("pending_positions"),
            pending_order_terminals=kwargs.get("pending_order_terminals"),
            audit=kwargs.get("audit"),
            server_notification=kwargs.get("server_notification", False),
            execution_timeout=as_timeout_int(timeout_raw, DEFAULT_CLEAR_TIMEOUT),
            channel_type=executor.channel_type,
            account_config=account_config,
            risk_symbols=[],
        )
        return result

    def _create_empty_positions_noop_output(self, account_assets: AccountAssets) -> StandardOutput:
        """
        在当前无持仓时返回 noop 输出.

        Parameters
        ----------
        account_assets : AccountAssets
            当前账户资产快照。

        Returns
        -------
        StandardOutput
            表示无需清仓的统一输出对象。
        """
        executor = _executor(self)
        account_config = executor.account_config
        empty_input = (
            StandardInput(
                channel_type=executor.channel_type,
                account_config=account_config,
                curr_target={},
                last_target={},
                feishu_key=None,
            )
            if account_config
            else None
        )
        return StandardOutput(
            account_assets=account_assets,
            memory={"message": "当前账户无持仓，无需清仓"},
            symbol_results={},
            status=ExecutionStatus.NOOP,
            channel_type=executor.channel_type,
            inputs=empty_input,
        )

    def _get_default_algorithm(self) -> dict[str, object]:
        """
        返回默认算法配置.

        Returns
        -------
        dict[str, object]
            清仓流程使用的默认算法配置。
        """
        return {
            "method": "SINGLE-MAKER",
            "params": {"max_wait_seconds": 60},
        }
