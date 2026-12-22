"""行情使用前的公共校验；股票阶段校验独立于柜台。"""

from __future__ import annotations

from typing import Literal

from axile.algorithms.utils.clock import get_default_clock
from axile.shared._native._trading import (
    DEFAULT_QUOTE_MAX_AGE_SECONDS,
    QUOTE_FUTURE_TOLERANCE_SECONDS,
    PriceData,
    market_data_error,
)
from axile.shared._native._trading import (
    quote_time_error as quote_time_error,
)
from axile.shared.market import CN_STOCK

MarketDataPurpose = Literal["sizing", "order"]


class MarketDataUnavailableError(ValueError):
    """行情不足以支持新增交易，查询与撤单不受影响。"""

    reason_code = "COMMON.MARKET_DATA.UNAVAILABLE"

    def __init__(self, symbol: str, reason: str) -> None:
        self.execution_error = f"{symbol} 行情不可用于交易：{reason}"
        super().__init__(self.execution_error)


def quote_error(
    runtime,
    quote: PriceData | None,
    *,
    symbol: str | None = None,
    purpose: MarketDataPurpose = "order",
    now: float | None = None,
) -> str | None:
    """先核对统一品种，再由各交易接口解释交易日、时效和盘口。"""
    if symbol is not None and quote is not None and quote.symbol != symbol:
        return "行情品种不匹配"
    if runtime.broker_type in ("ctp", "sim"):
        return runtime.broker.market_data_error(quote, purpose=purpose, now=now)
    if runtime.broker_type == "gm" and runtime.broker.market_data_status() == "disconnected":
        return "掘金行情通道已断开"
    # 无账户连接的回放执行器按回放时间校验，防止使用未来行情。
    live_account = runtime.broker.account_config is not None
    return market_data_error(
        quote,
        now=get_default_clock().time() if now is None else now,
        max_age=DEFAULT_QUOTE_MAX_AGE_SECONDS,
        purpose=purpose,
        stock=runtime.config.market == CN_STOCK.id,
        future_tolerance=QUOTE_FUTURE_TOLERANCE_SECONDS if live_account else 0.0,
    )
