"""在开盘或收盘集合竞价按昨收涨跌幅挂限价单。"""

from dataclasses import dataclass
from math import isfinite
from typing import Annotated

from msgspec import Meta

from axile.channels.gm_sessions import AUCTION_PHASES, SHANGHAI, check_gm_operation, gm_phase
from axile.common.order_param_model import OrderParamModel
from axile.executor.algorithms.core.base import register_algorithm
from axile.executor.algorithms.core.context import AlgorithmContext, ExecutionError
from axile.executor.algorithms.defaults.prev_close_auction.reference import ReferenceUnavailable, load_percent_limit
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.order_volume_limits import user_max_single_order_size

_OFFSET_DESCRIPTION = "填 2 表示买入比昨收高 2%，卖出比昨收低 2%。"


@dataclass(kw_only=True)
class PrevCloseAuctionParams:
    """相对昨收的最大报价偏离，单位为百分比。"""

    offset_pct: Annotated[float, Meta(ge=0, le=100, title="昨收偏离", description=_OFFSET_DESCRIPTION)] = 2.0

    __forbid_unknown__ = True


def _order_quantity(
    ctx: AlgorithmContext,
    available: float,
    start: float,
    target: float,
) -> int:
    volume = int(abs(target - start))
    max_volume = user_max_single_order_size(ctx.rules)
    if volume > min(100_000, max_volume or 100_000):
        raise ReferenceUnavailable("竞价整笔数量超过单笔上限")
    star = ctx.symbol.endswith(".SH") and ctx.symbol.startswith(("688", "689"))
    valid_lot = volume >= 200 if star else volume % 100 == 0
    if target > start:
        if not valid_lot:
            raise ReferenceUnavailable("竞价买入数量不符合交易单位")
        return volume
    if not isfinite(available) or available < volume:
        raise ReferenceUnavailable("竞价可卖数量不足")
    if not valid_lot and not (target == 0 and volume == available):
        raise ReferenceUnavailable("竞价卖出数量不符合交易单位，零股仅支持一次性清仓")
    return volume


@register_algorithm(
    "PREV-CLOSE-AUCTION",
    channels=["gm"],
    order_param_models=[OrderParamModel.DIRECTIONAL],
    params_class=PrevCloseAuctionParams,
    slots=["trade"],
    label="昨收涨跌幅竞价",
    description="开盘或收盘集合竞价，按昨收和配置的涨跌幅挂一笔限价单。",
)
async def prev_close_auction(ctx: AlgorithmContext) -> None:
    """使用昨收公开数据定价，只申请一笔竞价委托。"""
    now = clock_now(tz=SHANGHAI)
    session = ctx.rules.get("gm_session")
    if gm_phase(now) not in AUCTION_PHASES or not session:
        raise ExecutionError("COMMON.SESSION.CLOSED", "昨收涨跌幅竞价需要已启用的 GM 集合竞价阶段", True)
    check_gm_operation(now, context=session)
    if not isfinite(ctx.initial) or ctx.initial < 0:
        raise ValueError("GM 多头持仓尚未确认")
    try:
        volume = _order_quantity(ctx, ctx.position.available_long, ctx.initial, ctx.target)
        price, reference = await ctx.compute(
            load_percent_limit, ctx.symbol, now.date(), ctx.params.offset_pct, buy=ctx.buy
        )
    except ReferenceUnavailable as exc:
        raise ExecutionError("COMMON.MARKET_DATA.UNAVAILABLE", str(exc), True) from exc
    ctx.memory["auction"] = dict(reference, limit_price=str(price), quantity=volume)
    await ctx.submit(quantity=volume, price=float(price), retain=True)
