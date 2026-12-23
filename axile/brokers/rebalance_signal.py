"""用户信号函数的输入和输出类型。编辑器生成的导入使用此路径。"""

from dataclasses import dataclass
from math import isfinite
from typing import NotRequired, TypedDict

from axile.shared._native._trading import Position

SIGNAL_EVENT = "signal.calculated"


class SignalAccountContext(TypedDict):
    """账户取数函数收到的账户和市场信息。"""

    account_id: int | None
    market: str
    name: NotRequired[str]


@dataclass(kw_only=True)
class SignalAssets:
    """用户录入或自定义函数返回的账户观测，缺省持仓表示未知。"""

    total_asset: float
    available_cash: float
    currency: str
    positions: list[Position] | None = None

    __forbid_unknown__ = True

    def validate(self) -> None:
        """校验人工录入或函数返回的观测。"""
        if not self.currency.strip() or not all(isfinite(v) for v in (self.total_asset, self.available_cash)):
            raise ValueError("资金必须是有限数值，并指定计价币种")
        if self.positions is not None:
            keys = {(row.symbol, row.direction) for row in self.positions}
            if len(keys) != len(self.positions):
                raise ValueError("持仓中有重复的标的和方向")
            if any(
                not row.symbol.strip() or not 0 <= row.available_volume <= row.volume < float("inf")
                for row in self.positions
            ):
                raise ValueError("持仓必须提供标的和有效数量")
