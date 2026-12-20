"""按开平偏好报价，允许跟随盘口或到期前改价一次。"""

from dataclasses import dataclass, field
from decimal import Decimal
from math import isfinite
from typing import Annotated, Literal

from msgspec import Meta

from axile.executor.algorithms.common.limits import best, follow, reprice
from axile.executor.algorithms.common.params import BaseAlgorithmParams, ChaseParamsMixin
from axile.executor.algorithms.core.base import ALL_ORDER_PARAM_MODELS, register_algorithm
from axile.executor.algorithms.core.context import AlgorithmContext, ExecutionError, OrderHandle, OrderState, Quote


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


def _price(ctx: AlgorithmContext, params: SingleMakerParams, passive: bool) -> float | None:
    if (params.close_order_type if ctx.closing else params.open_order_type) == "MARKET":
        return None
    quote = ctx.quote
    if quote.book_valid:
        return best(quote, ctx.buy, passive)
    if params.on_missing_book == "market":
        return None
    if params.on_missing_book == "last":
        levels = quote.bids if ctx.buy == passive else quote.asks
        value = levels[0][0] if levels and levels[0][0] > 0 else quote.last
        if isfinite(value) and value > 0:
            return value
    raise ExecutionError("COMMON.MARKET_DATA.UNAVAILABLE", "缺少可用报价", True)


async def _last_quote(ctx: AlgorithmContext, order: OrderHandle, deadline: float, state: OrderState) -> None:
    params = ctx.params
    tick = ctx.tick_size
    if not tick or not isfinite(tick) or tick <= 0:
        return
    step = Decimal(str(tick))
    initial = Decimal(str(state.initial_price))

    def final_price(quote: Quote) -> float | None:
        if not quote.book_valid:
            return None
        bid, ask = Decimal(str(quote.bid)), Decimal(str(quote.ask))
        cost = ask - initial if ctx.buy else initial - bid
        if ask - bid == step and cost <= params.max_slippage_ticks * step:
            return best(quote, ctx.buy, False)
        return None

    while ctx.now < deadline and state.pending:
        if final_price(ctx.quote) is not None:
            if await reprice(ctx, order, deadline, final_price):
                return
        elif await order.wait(deadline - ctx.now, or_quote=True) != "quote":
            return
        state = order.snapshot()


@register_algorithm(
    "SINGLE-MAKER",
    order_param_models=ALL_ORDER_PARAM_MODELS,
    params_class=SingleMakerParams,
    label="单边挂单",
    description="按本方或对手价下单，可撤单追价。适合不需要分时拆单的调仓；主动报价也可能剩量。",
)
async def single_maker(ctx: AlgorithmContext) -> None:
    """按本方或对手价下单，时间与报价规则全部由策略决定。"""
    params: SingleMakerParams = ctx.params
    passive = str(ctx.rules.get("price", params.price_strategy)).upper() == "PASSIVE"
    deadline = ctx.start + params.max_wait_seconds
    price = _price(ctx, params, passive)
    order = await ctx.submit(price=price, market=price is None, deadline=deadline)
    if price is None:
        await order.wait(deadline - ctx.now)
        return
    final = params.deadline_reprice_enabled and passive and ("close" if ctx.closing else "open") in params.order_scope
    await follow(ctx, order, params, passive, deadline - params.lead_seconds if final else deadline)
    if final and (state := order.snapshot()).pending:
        await _last_quote(ctx, order, deadline, state)
        await order.wait(deadline - ctx.now)
