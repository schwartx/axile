"""账户期货平仓规则与品种预设。"""

from __future__ import annotations

import re
from dataclasses import dataclass, field
from typing import Annotated, Literal

from msgspec import Meta

from axile.common.serialization import provided_fields

type ClosePriority = Literal["yesterday_first", "today_first"]
type CloseMode = Literal["rules"]


@dataclass(kw_only=True, frozen=True)
class FuturesClosePolicy:
    """账户只保存模式、兜底及人工覆盖；预设由程序维护。"""

    mode: CloseMode = "rules"
    fallback: ClosePriority = "yesterday_first"
    overrides: Annotated[dict[str, ClosePriority], Meta(max_length=200)] = field(default_factory=dict)

    avoid_close_today: Annotated[list[Literal["IF", "IH", "IC", "IM"]], Meta(max_length=4)] = field(
        default_factory=lambda: ["IC", "IF", "IH", "IM"]
    )

    @classmethod
    def prepare(cls, value: dict) -> dict:
        """锁今品种统一大写去重，空列表保留为显式关闭。"""
        products = value.get("avoid_close_today")
        if isinstance(products, list) and all(isinstance(product, str) for product in products):
            return {**value, "avoid_close_today": sorted({product.upper() for product in products})}
        return value

    @classmethod
    def normalize_products(cls, value: object) -> object:
        """拒绝月份合约键，并拒绝大小写别名产生的冲突。"""
        if not isinstance(value, dict):
            return value
        result = {}
        for key, priority in value.items():
            if not isinstance(key, str) or not re.fullmatch(r"[A-Za-z]+", key):
                raise ValueError("平仓规则仅接受字母品种代码，例如 AG，不能填写 AG2611")
            product = key.upper()
            if product in result and result[product] != priority:
                raise ValueError(f"{product}: 品种规则重复且冲突")
            result[product] = priority
        return result

    __forbid_unknown__ = True

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        if "overrides" in provided_fields(self):
            object.__setattr__(self, "overrides", self.normalize_products(self.overrides))


@dataclass(kw_only=True)
class FuturesCloseCapability:
    """供公共前端渲染模式与预设，不要求前端判断渠道名称。"""

    modes: list[CloseMode]
    preset_version: str
    notice: str
    avoid_close_today_products: list[str] = field(default_factory=list)


def close_capability() -> FuturesCloseCapability:
    """CTP 与天勤共用平仓规则，预设表由独立接口提供。"""
    from axile.server._native import _simulation

    return FuturesCloseCapability(
        modes=["rules"],
        preset_version=_simulation.PRESET_VERSION,
        notice=_simulation.PRESET_NOTICE,
        avoid_close_today_products=["IF", "IH", "IC", "IM"],
    )
