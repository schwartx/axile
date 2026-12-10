"""
单一做市商算法（回调版本）.

使用事件驱动等待，支持追单功能。
适用于提供统一订单与行情能力的执行器。

使用示例：
    input_data = UnifiedStandardInput(
        algorithm={
            "method": "SINGLE-MAKER",
            "params": {
                "max_wait_seconds": 60,
                "chase_enabled": True,
                "chase_ticks": 1,
                "max_chase_count": 5,
                "chase_interval": 5,
            }
        },
        ...
    )
"""

import math
from dataclasses import dataclass, field
from typing import Annotated, Any, Literal

from msgspec import Meta

from axile.executor.algorithms.common.params import BaseAlgorithmParams, ChaseParamsMixin
from axile.executor.algorithms.core.base import (
    ALL_ORDER_PARAM_MODELS,
    AlgorithmInput,
    AlgorithmResult,
    ExecutorProtocol,
    OrderDirection,
    OrderType,
    register_algorithm,
)
from axile.executor.algorithms.exceptions import (
    RECOVERABLE_ALGORITHM_EXCEPTIONS,
    format_exception_message,
)
from axile.executor.algorithms.utils import (
    get_default_clock,
    setup_order_tracker,
    submit_and_track_split_orders,
    teardown_order_tracker,
)
from axile.executor.algorithms.utils.final_position import read_final_position
from axile.executor.algorithms.utils.order_tracker import ChaseConfig, OrderTracker
from axile.executor.algorithms.utils.outcome import summarize_outcome
from axile.executor.algorithms.utils.trading import create_unconfirmed_start_result
from axile.executor.execution_session import ExecutionSession, position_assets_for_order
from axile.executor.market_data_validation import MarketDataUnavailableError
from axile.executor.models.unified_account_assets import UnifiedAccountAssets, is_degraded_snapshot_source
from axile.executor.models.unified_price import UnifiedPriceData, clone_price_data
from axile.executor.termination import ExecutionTerminated


@dataclass(kw_only=True)
class SingleMakerParams(BaseAlgorithmParams, ChaseParamsMixin):
    """SINGLE-MAKER 算法参数."""

    price_strategy: Annotated[
        Literal["PASSIVE", "ACTIVE"],
        Meta(
            title="报价方式",
            description="本方挂单等成交；对手价优先成交并承担点差。",
            extra_json_schema={
                "x-order": 10,
                "x-control": "choice",
                "x-enum-labels": {"PASSIVE": "本方挂单", "ACTIVE": "对手价"},
            },
        ),
    ] = field(default="ACTIVE")
    close_order_type: Annotated[
        Literal["LIMIT", "MARKET"],
        Meta(
            title="平仓订单",
            extra_json_schema={
                "x-order": 11,
                "x-control": "choice",
                "x-enum-labels": {"LIMIT": "限价", "MARKET": "市价"},
            },
        ),
    ] = "LIMIT"
    open_order_type: Annotated[
        Literal["LIMIT", "MARKET"],
        Meta(
            title="开仓订单",
            extra_json_schema={
                "x-order": 12,
                "x-control": "choice",
                "x-enum-labels": {"LIMIT": "限价", "MARKET": "市价"},
            },
        ),
    ] = "LIMIT"
    on_missing_book: Annotated[
        Literal["skip", "last", "market"],
        Meta(
            title="盘口缺失处理",
            description="所需盘口缺失时可跳过、用最新成交价挂限价单或请求市价单。",
            extra_json_schema={
                "x-order": 30,
                "x-control": "cards",
                "x-option-descriptions": {
                    "skip": "跳过本次下单。",
                    "last": "按最新成交价提交限价单。",
                    "market": "提交市价单，成交价格由市场决定。",
                },
                "x-enum-labels": {"skip": "跳过", "last": "最新成交价", "market": "市价单"},
            },
        ),
    ] = field(default="skip")

    deadline_reprice_enabled: Annotated[
        bool,
        Meta(
            title="到期前改报对手价",
            description="本方限价挂单在截止前确认撤单后，以对手限价补报一次。仅在买卖价差为一跳时生效。",
            extra_json_schema={"x-order": 21, "x-controls": ["order_scope", "lead_seconds", "max_slippage_ticks"]},
        ),
    ] = False
    order_scope: Annotated[
        list[Literal["open", "close"]],
        Meta(
            title="适用订单",
            extra_json_schema={"x-enum-labels": {"open": "开仓（含加仓）", "close": "平仓（含减仓）"}},
        ),
    ] = field(default_factory=lambda: ["close"])
    lead_seconds: Annotated[
        int, Meta(ge=1, title="提前多久改报", extra_json_schema={"x-unit": "秒", "x-control": "stepper"})
    ] = 10
    max_slippage_ticks: Annotated[
        int, Meta(ge=0, title="相对首次挂价最多让价", extra_json_schema={"x-unit": "跳", "x-control": "stepper"})
    ] = 1

    def __str__(self) -> str:
        """便于记录日志的字符串表示."""
        return (
            "SingleMakerParams("
            f"max_wait_seconds={self.max_wait_seconds}, "
            f"chase_enabled={self.chase_enabled}, "
            f"price_strategy={self.price_strategy}, "
            f"on_missing_book={self.on_missing_book})"
        )

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        super().validate()
        if self.deadline_reprice_enabled:
            if not self.order_scope:
                raise ValueError("到期前改报对手价至少需要选择一种适用订单")
            if self.lead_seconds >= self.max_wait_seconds:
                raise ValueError("提前改报时间必须小于最大等待")
            if self.chase_enabled and self.market_fallback_enabled:
                raise ValueError("到期前改报对手价与追单市价兜底不能同时启用")


def _limit_price(
    quote: UnifiedPriceData | None, direction: OrderDirection, price_strategy: str, on_missing_book: str
) -> float:
    """选择限价单使用的一档盘口或最新成交价。"""
    if quote is None:
        return 0.0
    use_bid = (direction == OrderDirection.BUY) == (price_strategy == "PASSIVE")
    levels = quote.bids if use_bid else quote.asks
    if levels and (quote.book_valid or on_missing_book == "last"):
        price = float(levels[0][0])
        if math.isfinite(price) and price > 0:
            return price
    if on_missing_book == "last" and math.isfinite(quote.last_price) and quote.last_price > 0:
        return quote.last_price
    return 0.0


def _read_quote(executor: ExecutorProtocol) -> UnifiedPriceData | None:
    """区分行情查询超时和报单受理超时。"""
    try:
        return clone_price_data(executor.get_market_data())
    except TimeoutError as exc:
        raise MarketDataUnavailableError(executor.symbol, "行情等待超时，本笔未提交") from exc


def _price_leg(
    executor: ExecutorProtocol,
    direction: OrderDirection,
    params: SingleMakerParams,
    price_strategy: str,
    closing: bool,
) -> tuple[OrderType, float, dict[str, object]]:
    """按本腿开平类型选择行情和下单参数。"""
    requested_type = params.close_order_type if closing else params.open_order_type
    if requested_type == "MARKET":
        return OrderType.MARKET, 0.0, {"market_data": _read_quote(executor)}

    def limit_price(quote: UnifiedPriceData | None) -> float:
        return _limit_price(quote, direction, price_strategy, params.on_missing_book)

    if (
        isinstance(executor, ExecutionSession)
        and executor.supports_quote_at_send
        and params.on_missing_book != "market"
    ):
        kwargs: dict[str, object] = {"quote_price": limit_price}
        if not closing:
            kwargs["offset_flag"] = "open"
        return OrderType.LIMIT, 0.0, kwargs
    quote = _read_quote(executor)
    price = limit_price(quote)
    if price > 0:
        return OrderType.LIMIT, price, {"market_data": quote}
    if params.on_missing_book == "market":
        return OrderType.MARKET, 0.0, {"market_data": quote}
    raise MarketDataUnavailableError(executor.symbol, "所需盘口报价不可用，本笔未提交")


def _record_submit_failure(
    executor: ExecutorProtocol,
    tracker: OrderTracker,
    execution_memory: dict[str, Any],
    symbol: str,
    exc: BaseException,
) -> None:
    """把报单阶段的可恢复异常落到显式错误通道与执行记忆；原文进日志。"""
    tracker.record_exception(exc, "报单")
    error_message = format_exception_message(exc)
    executor.logger.error(f"{symbol} 下单失败: {error_message}")
    if isinstance(exc, MarketDataUnavailableError):
        execution_memory[f"{symbol}_skipped"] = "missing_book"
    execution_memory[f"{symbol}_error"] = error_message


def _recover_outer_failure(
    executor: ExecutorProtocol,
    tracker: OrderTracker,
    exc: BaseException,
    start: float,
) -> tuple[UnifiedAccountAssets, float, str | None]:
    """保留执行异常，持仓查询错误独立返回。"""
    if not tracker.explicit_error:
        tracker.record_exception(exc)
    executor.logger.exception("SINGLE-MAKER 执行失败")
    return read_final_position(
        executor, executor.get_current_volume, start=start, orders=tracker.get_all_orders(for_position=True)
    )


@register_algorithm(
    "SINGLE-MAKER",
    order_param_models=ALL_ORDER_PARAM_MODELS,
    params_class=SingleMakerParams,
    label="单边挂单",
    description="按本方或对手价下单，可撤单追价。适合不需要分时拆单的调仓；主动报价也可能剩量。",
)
def single_maker_callback(
    executor: ExecutorProtocol,
    algorithm_input: AlgorithmInput,
) -> AlgorithmResult:
    """单一做市商算法（回调版本）.

    使用事件驱动等待，支持追单功能。
    适用于提供统一订单与行情能力的执行器。

    算法参数（通过 algorithm_input.params 配置）：
        - max_wait_seconds: 最大等待时间（秒），默认 60
        - chase_enabled: 是否启用追单，默认 False
        - chase_ticks: 价格偏离多少跳后追单，默认 1
        - max_chase_count: 单个订单最大追单次数，默认 5
        - chase_interval: 追单间隔（秒），默认 5
        - price_strategy: 下单价格策略，默认 ACTIVE
    """
    algorithm_name = "SINGLE-MAKER"

    params = algorithm_input.params
    if not isinstance(params, SingleMakerParams):
        raise TypeError(f"SINGLE-MAKER 参数应为 SingleMakerParams，实际为 {type(params).__name__}")
    max_wait_seconds = params.max_wait_seconds
    price_strategy = str(algorithm_input.trade_rule.get("price", params.price_strategy)).upper()
    chase_config = ChaseConfig.from_params(params, price_strategy=price_strategy)

    if params.deadline_reprice_enabled and price_strategy == "PASSIVE":
        if chase_config is None:
            chase_config = ChaseConfig(max_count=0, market_fallback_enabled=False)
        chase_config.deadline_reprice_scope = tuple(params.order_scope)
        chase_config.lead_seconds = params.lead_seconds
        chase_config.max_slippage_ticks = params.max_slippage_ticks

    executor.logger.info(f"追单配置: {params.chase_enabled}")

    account_assets = position_assets_for_order(executor)
    log_debug = getattr(executor.logger, "debug", executor.logger.info)
    log_debug(f"账户总资产: {account_assets.total_asset:.2f}")

    symbol = algorithm_input.symbol
    target_volume = algorithm_input.target_volume
    # 初始快照降级时尚未产生订单，直接交还上层；不能把未知持仓当成零去比较目标并下单。
    if is_degraded_snapshot_source(account_assets.source):
        return create_unconfirmed_start_result(
            account_assets, algorithm_name, symbol=symbol, target_volume=target_volume
        )
    current_volume = executor.get_current_volume(account_assets)
    final_volume = current_volume
    market_data = _read_quote(executor)
    first_tick = clone_price_data(market_data)
    if market_data:
        log_debug(f"获取到 {symbol} 的价格数据")

    # 使用工具函数设置订单跟踪器
    tracker = setup_order_tracker(executor, market_data, chase_config)
    tracker.start_volume = current_volume

    execution_memory: dict[str, Any] = {}

    explicit_error = None
    try:
        executor.logger.info(f"开始执行 {symbol} 的交易")

        # 执行调仓
        if target_volume != current_volume:
            direction = OrderDirection.BUY if target_volume > current_volume else OrderDirection.SELL
            needed_volume = abs(target_volume - current_volume)

            def price_leg(closing: bool) -> tuple[OrderType, float, dict[str, object]]:
                return _price_leg(executor, direction, params, price_strategy, closing)

            executor.logger.info(
                f"{symbol} {direction.value} {needed_volume}, 当前={current_volume}, 目标={target_volume}"
            )

            deadline = get_default_clock().time() + max_wait_seconds
            try:
                # 使用工具函数提交和跟踪订单;期货渠道穿零调仓自动拆成先平后开两腿
                orders = submit_and_track_split_orders(
                    executor,
                    tracker,
                    direction,
                    OrderType.LIMIT,
                    needed_volume,
                    0.0,
                    target_volume=float(target_volume),
                    current_volume=float(current_volume),
                    leg_timeout_seconds=max_wait_seconds,
                    deadline=deadline,
                    pricing=price_leg,
                    trade_rule=algorithm_input.trade_rule,
                )
                if not orders:
                    execution_memory[f"{symbol}_skipped"] = "no_order_submitted"
                else:
                    execution_memory[f"{symbol}_adjustment"] = {
                        "from": current_volume,
                        "to": target_volume,
                        "diff": target_volume - current_volume,
                        "direction": direction.value,
                        "volume": needed_volume,
                        "close_order_type": params.close_order_type,
                        "open_order_type": params.open_order_type,
                        "order_id": orders[0].order_id,
                        "order_ids": [order.order_id for order in orders],
                    }
            except (MemoryError, ExecutionTerminated):
                raise
            except RECOVERABLE_ALGORITHM_EXCEPTIONS as e:
                if getattr(e, "requires_session_recovery", False):
                    raise
                _record_submit_failure(executor, tracker, execution_memory, symbol, e)

            # 等待订单完成
            tracker.wait_for_completion(timeout=max(0.0, deadline - get_default_clock().time()), settle_on_timeout=True)

            # 重新获取账户资产
            account_assets, final_volume, explicit_error = read_final_position(
                executor,
                executor.get_current_volume,
                start=current_volume,
                orders=tracker.get_all_orders(for_position=True),
            )
            tracker.reconcile_terminal_trades(deadline=deadline)

    except ExecutionTerminated:
        raise
    except RECOVERABLE_ALGORITHM_EXCEPTIONS as exc:
        if getattr(exc, "requires_session_recovery", False):
            raise
        account_assets, final_volume, explicit_error = _recover_outer_failure(executor, tracker, exc, current_volume)
    finally:
        # 使用工具函数清理订单跟踪器
        teardown_order_tracker(executor, tracker, chase_config)

    orders = tracker.get_all_orders()
    trades = tracker.get_all_trades()

    return AlgorithmResult(
        **summarize_outcome(
            current_volume,
            final_volume,
            target_volume,
            orders,
            trades,
            position_error=explicit_error,
            **tracker.outcome_inputs(),
        ),
        orders=orders,
        trades=trades,
        account_assets=account_assets,
        target_volume=target_volume,
        first_tick=first_tick,
        memory={
            "algorithm": algorithm_name,
            "target_volume": algorithm_input.target_volume,
            "execution_details": execution_memory,
            "start_volume": current_volume,
            "final_volume": final_volume,
            "remaining_volume": target_volume - final_volume,
            "symbols_processed": 1,
            "orders_generated": len(orders),
            "trades_generated": len(trades),
            "total_asset": account_assets.total_asset,
            "chase_enabled": params.chase_enabled,
        },
    )
