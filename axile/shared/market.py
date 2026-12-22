"""市场标识由插件声明，交易日历与时段由原生规则统一解释。"""

from dataclasses import dataclass
from enum import StrEnum
from typing import Annotated

from msgspec import Meta


class MarketSchedule(StrEnum):
    """市场适用的时间限制。"""

    CN_STOCK = "cn_stock"
    CN_FUTURES = "cn_futures"
    UNRESTRICTED = "unrestricted"


@dataclass(frozen=True, slots=True)
class Market:
    """同一个市场可以由多个交易接口共同使用。"""

    id: Annotated[str, Meta(pattern="^[a-z][a-z0-9_-]*$")]
    label: Annotated[str, Meta(min_length=1)]
    schedule: MarketSchedule


CN_STOCK = Market("cn_stock", "A股", MarketSchedule.CN_STOCK)
CN_FUTURES = Market("cn_futures", "期货", MarketSchedule.CN_FUTURES)
