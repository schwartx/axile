"""账户期货平仓规则与品种预设。"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Annotated, Literal, get_args

from msgspec import Meta

type ClosePriority = Literal["yesterday_first", "today_first"]
type CloseMode = Literal["rules"]
LockProduct = Literal["IF", "IH", "IC", "IM"]
_LOCK_PRODUCTS = get_args(LockProduct)


@dataclass(kw_only=True, frozen=True)
class FuturesClosePolicy:
    """账户只保存模式、兜底及人工覆盖；预设由程序维护。"""

    mode: CloseMode = "rules"
    fallback: ClosePriority = "yesterday_first"
    overrides: Annotated[dict[str, ClosePriority], Meta(max_length=200)] = field(default_factory=dict)

    avoid_close_today: Annotated[list[LockProduct], Meta(max_length=len(_LOCK_PRODUCTS))] = field(
        default_factory=lambda: sorted(_LOCK_PRODUCTS)
    )

    @classmethod
    def prepare(cls, value: dict) -> dict:
        """锁今品种统一大写去重，空列表保留为显式关闭。"""
        products = value.get("avoid_close_today")
        if isinstance(products, list) and all(isinstance(product, str) for product in products):
            return {**value, "avoid_close_today": sorted({product.upper() for product in products})}
        return value

    __forbid_unknown__ = True

    def validate(self) -> None:
        """覆盖只接受字母品种代码，相同代码的不同写法不能冲突。"""
        if not self.overrides:
            return
        result = {}
        for key, priority in self.overrides.items():
            if not key.isascii() or not key.isalpha():
                raise ValueError("平仓规则仅接受字母品种代码，例如 AG，不能填写 AG2611")
            product = key.upper()
            if product in result and result[product] != priority:
                raise ValueError(f"{product}: 品种规则重复且冲突")
            result[product] = priority
        object.__setattr__(self, "overrides", result)


@dataclass(kw_only=True)
class FuturesCloseCapability:
    """供公共前端渲染模式与预设，不要求前端判断交易接口名称。"""

    modes: list[CloseMode]
    preset_version: str
    notice: str
    avoid_close_today_products: list[str] = field(default_factory=list)


def close_capability() -> FuturesCloseCapability:
    """CTP 与天勤共用平仓规则，预设表由独立接口提供。"""
    from axile.server._native import _trading

    return FuturesCloseCapability(
        modes=["rules"],
        preset_version=_trading.PRESET_VERSION,
        notice=_trading.PRESET_NOTICE,
        avoid_close_today_products=list(_LOCK_PRODUCTS),
    )
