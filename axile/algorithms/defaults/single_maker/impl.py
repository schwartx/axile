"""按开平偏好报价，允许跟随盘口或到期前改价一次。"""

from decimal import Decimal
from math import isfinite

from axile.algorithms.api import (
    ALL_ORDER_PARAM_MODELS,
    AlgorithmContext,
    Choice,
    ExecutionError,
    MultiChoice,
    Number,
    OrderHandle,
    Quote,
    Switch,
    parameters,
    register_algorithm,
)
from axile.algorithms.common.limits import follow, reprice_when
from axile.algorithms.common.params import ChaseParamsMixin, wait_limit
from axile.trace import bind as bind_trace

trace = bind_trace(__file__)

_ORDER_TYPES = {"LIMIT": "限价", "MARKET": "市价"}


@parameters
class SingleMakerParams(ChaseParamsMixin):
    """报价、追单与到期改价规则。"""

    price_strategy: str = Choice(
        "报价方式",
        default="ACTIVE",
        options={"PASSIVE": "本方挂单", "ACTIVE": "对手价"},
        order=10,
        description="本方挂单等成交；对手价优先成交并承担点差。",
    )
    close_order_type: str = Choice("平仓订单", default="LIMIT", options=_ORDER_TYPES, order=11)
    open_order_type: str = Choice("开仓订单", default="LIMIT", options=_ORDER_TYPES, order=12)
    max_wait_seconds: int = wait_limit()
    deadline_reprice_enabled: bool = Switch(
        "到期前改报对手价",
        controls=["order_scope", "lead_seconds", "max_slippage_ticks"],
        order=21,
        description="本方限价挂单在截止前确认撤单后，以对手限价补报一次。仅在买卖价差为一跳时生效。",
    )
    order_scope: tuple[str, ...] = MultiChoice(
        "适用订单",
        default=("close",),
        options={"open": "开仓（含加仓）", "close": "平仓（含减仓）"},
    )
    lead_seconds: int = Number("提前多久改报", default=10, min=1, unit="秒")
    max_slippage_ticks: int = Number("相对首次挂价最多让价", default=1, min=0, unit="跳")
    on_missing_book: str = Choice(
        "盘口缺失处理",
        default="skip",
        order=30,
        description="所需盘口缺失时可跳过、用最新成交价挂限价单或请求市价单。",
        options={"skip": "跳过", "last": "最新成交价", "market": "市价单"},
        descriptions={
            "skip": "跳过本次下单。",
            "last": "按最新成交价提交限价单。",
            "market": "提交市价单，成交价格由市场决定。",
        },
    )

    def validate(self) -> None:
        """到期改价和追单市价兜底不能同时接管同一笔余单。"""
        super().validate()
        if not self.deadline_reprice_enabled:
            return
        if not self.order_scope:
            raise ValueError("到期前改报对手价至少需要选择一种适用订单")
        if self.lead_seconds >= self.max_wait_seconds:
            raise ValueError("提前改报时间必须小于最大等待")
        if self.chase_enabled and self.market_fallback_enabled:
            raise ValueError("到期前改报对手价与追单市价兜底不能同时启用")


def _limit_price(quote: Quote, params: SingleMakerParams, passive: bool) -> float:
    trace(quote.book_valid, passive, quote.bid, quote.ask)
    if quote.book_valid:
        return quote.passive if passive else quote.active
    if params.on_missing_book == "last":
        levels = quote.bids if quote.buy == passive else quote.asks
        value = levels[0][0] if levels and levels[0][0] > 0 else quote.last
        if isfinite(value) and value > 0:
            return value
    raise ExecutionError("COMMON.MARKET_DATA.UNAVAILABLE", "缺少可用报价", True)


async def _last_quote(ctx: AlgorithmContext, order: OrderHandle, params: SingleMakerParams, deadline: float) -> None:
    tick = ctx.tick_size
    if not tick or not isfinite(tick) or tick <= 0:
        return
    step = Decimal(str(tick))
    initial_price = order.initial_price
    trace(initial_price, tick, params.max_slippage_ticks, deadline)
    initial = Decimal(str(initial_price))

    def final_price(quote: Quote) -> float | None:
        if not quote.book_valid:
            return None
        bid, ask = Decimal(str(quote.bid)), Decimal(str(quote.ask))
        cost = ask - initial if ctx.buy else initial - bid
        if ask - bid == step and cost <= params.max_slippage_ticks * step:
            return quote.active
        return None

    await reprice_when(ctx, order, deadline, when=lambda q: final_price(q) is not None, price=final_price)


@register_algorithm(
    "SINGLE-MAKER",
    order_param_models=ALL_ORDER_PARAM_MODELS,
    label="单边挂单",
    description="按本方或对手价下单，可撤单追价。适合不需要分时拆单的调仓；主动报价也可能剩量。",
)
async def single_maker(ctx: AlgorithmContext, params: SingleMakerParams) -> None:
    """按本方或对手价下单，时间与报价规则全部由策略决定。"""
    deadline = ctx.start + params.max_wait_seconds
    order_type = params.close_order_type if ctx.closing else params.open_order_type
    quote = ctx.quote
    trace(order_type, params.on_missing_book, deadline)
    if order_type == "MARKET" or (not quote.book_valid and params.on_missing_book == "market"):
        order = await ctx.market(deadline=deadline)
        await order.wait_until(deadline)
        return

    passive = str(ctx.rules.get("price", params.price_strategy)).upper() == "PASSIVE"
    order = await ctx.limit(_limit_price(quote, params, passive), deadline=deadline)
    scope = "close" if ctx.closing else "open"
    final = params.deadline_reprice_enabled and passive and scope in params.order_scope
    trace(passive, final, deadline)
    await follow(ctx, order, params, passive, deadline - params.lead_seconds if final else deadline)
    if final and order.pending:
        await _last_quote(ctx, order, params, deadline)
        await order.wait_until(deadline)
