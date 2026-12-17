"""`AbstractExecutor` 的公开 facade 默认实现.

本文件承载公开下单/查单/撤单接口、symbol-scoped callback 包装，
以及 `empty_positions()` 这类面向调用方的薄入口逻辑。
"""

from __future__ import annotations

from typing import TYPE_CHECKING, cast

from axile.common.order_param_model import OrderParamModel
from axile.common.serialization import parse_input
from axile.executor.abstract_executor.support import _coerce_object_dict, _coerce_trade_rules
from axile.executor.account_control.decorator_support import resolve_control_session
from axile.executor.account_control.decorators import controlled_operation
from axile.executor.futures_close_policy import FuturesClosePolicy
from axile.executor.market_data_validation import MarketDataUnavailableError
from axile.executor.models.execution_result import ExecutionOutcome, ExecutionStatus
from axile.executor.models.unified_account_assets import UnifiedAccountAssets
from axile.executor.models.unified_callback import OrderUpdateCallback, PriceDataCallback, TradeRecordCallback
from axile.executor.models.unified_input import DEFAULT_EXECUTION_TIMEOUT_SECONDS, UnifiedStandardInput
from axile.executor.models.unified_input_support import as_timeout_int
from axile.executor.models.unified_order import OrderDirection, OrderType, TradeRecord, UnifiedOrder
from axile.executor.models.unified_output import UnifiedStandardOutput
from axile.executor.models.unified_price import clone_price_data
from axile.executor.models.value_conversion import PriceValueConversion
from axile.executor.order_cancellation import CancelNotAllowedError, cancel_orders
from axile.executor.order_input_validation import normalize_order_enums
from axile.executor.order_submission_context import (
    get_order_submission_context,
    get_order_submission_validator,
    order_submission_context,
)
from axile.executor.replay_actions import replay_operation

if TYPE_CHECKING:
    from axile.executor.abstract_executor.base import AbstractExecutor
    from axile.executor.models.unified_input import AccountConfig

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


def _executor(owner: object) -> AbstractExecutor:
    return cast("AbstractExecutor", owner)


class AbstractExecutorFacadeMixin:
    """承载 AbstractExecutor 的公开 facade 默认实现."""

    def replay_interest_symbols(self) -> dict[str, list[str]]:
        """只返回缓存关联品种，不生成回放事实或查询交易柜台。"""
        return {"orders": _executor(self).account_orders.known_symbols(), "positions": []}

    @replay_operation("place_order")
    @controlled_operation(
        "place_order",
        symbol_arg="symbol",
        success_outcome="submitted",
        result_metadata_resolver=lambda order: {"order_id": order.order_id},
    )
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
    ) -> UnifiedOrder:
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
        UnifiedOrder
            下单后返回的统一订单对象。
        """
        executor = _executor(self)
        normalized_symbol = executor._normalize_symbol(symbol)
        validator = get_order_submission_validator()
        reservation = _reservation if validator is not None else None
        io = resolve_control_session(executor)
        confirm = io.send_check()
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

                    with order_submission_context(get_order_submission_context() or {}, validate=at_send):
                        order = executor._place_order_impl(
                            normalized_symbol, direction, order_type, volume, price, **kwargs
                        )
                else:
                    query_symbol, quote_symbol = executor._market_data_order_symbols(normalized_symbol)
                    quote = clone_price_data(executor.get_market_data([query_symbol]).get(quote_symbol))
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
                    order.value_conversion = _conversion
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

    @controlled_operation(
        "query_order",
        symbol_arg="symbol",
        metadata_resolver=lambda args: {
            "query_scope": "snapshot" if args.arguments.get("symbol") is None else "symbol"
        },
        success_outcome="fetched",
    )
    def refresh_pending_orders(self, symbol: str | None = None, *, _reservation: int | None = None) -> None:
        """一次柜台查询更新同一账户委托索引，执行引擎无需导出订单列表。"""
        executor = _executor(self)
        normalized = None if symbol is None else executor._normalize_symbol(symbol)
        watermark = executor.account_orders.begin_sync()
        orders = executor._get_pending_orders_impl(normalized)
        executor.account_orders.replace(orders, watermark, symbol=normalized)

    def get_pending_orders(self, symbol: str | None = None) -> list[UnifiedOrder]:
        """对外提供完成查询后的最新委托。"""
        executor = _executor(self)
        executor.refresh_pending_orders(symbol)
        return executor.account_orders.pending(None if symbol is None else executor._normalize_symbol(symbol))

    @controlled_operation(
        "query_trades",
        symbol_arg="symbol",
        metadata_resolver=lambda bound_arguments: {"order_id": str(bound_arguments.arguments["order_id"])},
        success_outcome="fetched",
    )
    def query_trades(self, symbol: str, order_id: str, *, _reservation: int | None = None) -> list[TradeRecord]:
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
        list[TradeRecord]
            指定订单关联的成交明细列表。
        """
        executor = _executor(self)
        return executor._query_trades_impl(executor._normalize_symbol(symbol), order_id)

    def cancel_all_orders(self) -> dict[tuple[str, str], float]:
        """
        撤销当前账户全部未完成订单，返回撤单期间各委托新增成交的有符号数量。

        Raises
        ------
        RuntimeError
            当存在订单撤销失败时抛出。
        """
        executor = _executor(self)
        executor._cancel_active_orders()
        return executor.ledger.cancel_deltas()

    def _cancel_active_orders(self) -> None:
        executor = _executor(self)
        executor.refresh_pending_orders(None)
        active = executor.ledger.begin_cancel()
        result = cancel_orders(
            active,
            cancel=executor.cancel_order,
            reconcile=executor.reconcile_terminal_order,
        )
        for (symbol, order_id), item in result.orders.items():
            if item.terminal_order is None:
                item.terminal_order = executor.account_orders.terminal_order(symbol, order_id)
        if result.unconfirmed:
            message = "旧委托尚未确认结束，停止新增委托: " + "; ".join(
                f"{key} {reason}" for key, reason in result.details.items()
            )
            error = CancelNotAllowedError(message) if result.only_restricted else RuntimeError(message)
            setattr(error, "execution_error", message)
            raise error

    @controlled_operation(
        "query_order",
        symbol_arg="symbol",
        metadata_resolver=lambda args: {"order_id": str(args.arguments["order_id"])},
        success_outcome="fetched",
    )
    def reconcile_terminal_order(
        self, symbol: str, order_id: str, *, _reservation: int | None = None, **kwargs: Any
    ) -> UnifiedOrder | None:
        """执行核对、管理查询及清理共用一次单笔查询授权。"""
        return self._reconcile_terminal_order_impl(symbol, order_id, **kwargs)

    def _reconcile_terminal_order_impl(self, symbol: str, order_id: str) -> UnifiedOrder | None:
        """默认使用已收到的真实终态回报；不以挂单查询缺失推断撤单成功。"""
        executor = _executor(self)
        normalized = executor._normalize_symbol(symbol)
        return executor.account_orders.terminal_order(normalized, order_id)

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
        callback: TradeRecordCallback,
        symbol: str,
    ) -> None:
        """
        按品种注册成交回调.

        Parameters
        ----------
        callback : TradeRecordCallback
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
        callback: TradeRecordCallback,
        symbol: str,
    ) -> None:
        """
        按品种注销成交回调.

        Parameters
        ----------
        callback : TradeRecordCallback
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
    @controlled_operation(
        "cancel_order",
        symbol_arg="symbol",
        metadata_resolver=lambda bound_arguments: {"order_id": str(bound_arguments.arguments["order_id"])},
        success_outcome="submitted",
    )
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
        try:
            validator = get_order_submission_validator()
            io = resolve_control_session(executor)
            confirm = io.send_check()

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

    @controlled_operation("query_order", symbol_arg="symbol", success_outcome="fetched")
    def query_recent_orders(self, symbol: str | None = None) -> list[UnifiedOrder]:
        """读取渠道可查询的近期委托，具体时间范围由渠道声明。"""
        return self._query_recent_orders_impl(symbol)

    def _query_recent_orders_impl(self, symbol: str | None = None) -> list[UnifiedOrder]:
        """外部渠道未实现历史查询时明确报告能力缺失。"""
        raise NotImplementedError("渠道尚未支持近期委托查询")

    @controlled_operation("query_trades", symbol_arg="symbol", success_outcome="fetched")
    def query_recent_trades(self, symbol: str | None = None) -> list[TradeRecord]:
        """读取账户近期逐笔成交，不按某一次 execution 过滤。"""
        return self._query_recent_trades_impl(symbol)

    def _query_recent_trades_impl(self, symbol: str | None = None) -> list[TradeRecord]:
        """外部渠道未实现历史查询时明确报告能力缺失。"""
        raise NotImplementedError("渠道尚未支持近期成交查询")

    def _get_operation_display(self, order: UnifiedOrder) -> str:
        """
        返回默认的订单操作显示文本.

        Parameters
        ----------
        order : UnifiedOrder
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
    ) -> UnifiedStandardOutput:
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
        UnifiedStandardOutput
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

    def _empty_positions(self, cleanup: bool, retain_runtime: bool, kwargs: dict[str, object]) -> UnifiedStandardOutput:
        executor = _executor(self)
        notification_snapshot = kwargs.pop("notification_snapshot", None)
        if not isinstance(notification_snapshot, dict):
            notification_snapshot = None
        account_assets = executor.initial_account_assets()
        curr_target, last_target = executor.ledger.clear_targets(
            executor.order_param_model in (OrderParamModel.OFFSET, OrderParamModel.POSITION_SIDE)
        )
        extra = _coerce_object_dict(kwargs.get("extra", {}))
        if not executor.account_config and not (
            curr_target
            or extra.get("pending_order_terminals")
            or extra.get("pending_positions")
            or executor.ledger.has_pending_positions()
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
    ) -> UnifiedStandardInput:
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
        UnifiedStandardInput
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
        result = UnifiedStandardInput(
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
            extra={**_coerce_object_dict(kwargs.get("extra", {})), "close_all_positions": True},
            execution_timeout=as_timeout_int(timeout_raw, DEFAULT_CLEAR_TIMEOUT),
            channel_type=executor.channel_type,
            account_config=account_config,
            risk_symbols=[],
        )
        result.validate_consistency()
        return result

    def _create_empty_positions_noop_output(self, account_assets: UnifiedAccountAssets) -> UnifiedStandardOutput:
        """
        在当前无持仓时返回 noop 输出.

        Parameters
        ----------
        account_assets : UnifiedAccountAssets
            当前账户资产快照。

        Returns
        -------
        UnifiedStandardOutput
            表示无需清仓的统一输出对象。
        """
        executor = _executor(self)
        account_config = executor.account_config
        empty_input = (
            UnifiedStandardInput(
                channel_type=executor.channel_type,
                account_config=account_config,
                curr_target={},
                last_target={},
                feishu_key=None,
            )
            if account_config
            else None
        )
        return UnifiedStandardOutput(
            account_assets=account_assets,
            memory={"message": "当前账户无持仓，无需清仓"},
            symbol_results={},
            outcome=ExecutionOutcome.COMPLETED,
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
