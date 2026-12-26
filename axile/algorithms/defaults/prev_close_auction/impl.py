"""在开盘或收盘集合竞价按昨收涨跌幅挂限价单。"""

from dataclasses import dataclass
from typing import Annotated

from msgspec import Meta

from axile.algorithms.core.base import register_algorithm
from axile.algorithms.core.context import AlgorithmContext, ExecutionError
from axile.algorithms.defaults.prev_close_auction.reference import ReferenceUnavailable, load_percent_limit
from axile.shared._native._trading import AUCTION_PHASES
from axile.shared.order_param_model import OrderParamModel
from axile.trace import bind as bind_trace

trace = bind_trace(__file__)

_OFFSET_DESCRIPTION = "填 2 表示买入比昨收高 2%，卖出比昨收低 2%。"


@dataclass(kw_only=True, frozen=True)
class PrevCloseAuctionParams:
    """相对昨收的最大报价偏离，单位为百分比。"""

    offset_pct: Annotated[float, Meta(ge=0, le=100, title="昨收偏离", description=_OFFSET_DESCRIPTION)] = 2.0

    __forbid_unknown__ = True


@register_algorithm(
    "PREV-CLOSE-AUCTION",
    brokers=["gm"],
    order_param_models=[OrderParamModel.DIRECTIONAL],
    params_class=PrevCloseAuctionParams,
    slots=["trade"],
    label="昨收涨跌幅竞价",
    description="开盘或收盘集合竞价，按昨收和配置的涨跌幅挂一笔限价单。",
)
async def prev_close_auction(ctx: AlgorithmContext) -> None:
    """使用昨收公开数据定价，只申请一笔竞价委托。"""
    session = ctx.stock_session
    trace(None if session is None else session.phase)
    if session is None or session.phase not in AUCTION_PHASES:
        raise ExecutionError("COMMON.SESSION.CLOSED", "昨收涨跌幅竞价需要已启用的 GM 集合竞价阶段", True)
    progress = ctx.progress()
    volume = progress.remaining
    trace(volume, progress.available)
    if volume > 100_000 or volume != progress.available:
        raise ExecutionError("COMMON.NO_AVAILABLE_POSITION", "竞价无法整笔委托当前目标数量", True)
    try:
        price, reference = await ctx.compute(
            load_percent_limit,
            ctx.symbol,
            session.trading_day,
            ctx.params.offset_pct,
            buy=ctx.buy,
        )
    except ReferenceUnavailable as exc:
        raise ExecutionError("COMMON.MARKET_DATA.UNAVAILABLE", str(exc), True) from exc
    ctx.memory["auction"] = dict(reference, limit_price=str(price), quantity=volume)
    limit_price = float(price)
    trace(ctx.params.offset_pct, ctx.buy, limit_price, volume)
    await ctx.submit(quantity=volume, price=limit_price, retain=True)
