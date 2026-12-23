"""股票（GM）阶段边界，供调度与集合竞价算法共用。"""

from dataclasses import dataclass

from axile.shared._native import _trading
from axile.shared.china_stock import STOCK_SPECIAL_WINDOWS


@dataclass(kw_only=True, frozen=True)
class GMSessionTime:
    """一次独立阶段触发。"""

    enabled: bool = False
    time: str

    __forbid_unknown__ = True


@dataclass(kw_only=True, frozen=True)
class GMSessionSettings:
    """GM 自动调仓阶段；盘后专用委托尚未验证，禁止启用。"""

    opening_cancelable: GMSessionTime = GMSessionTime(time=STOCK_SPECIAL_WINDOWS["opening_cancelable"]["start"])
    opening_locked: GMSessionTime = GMSessionTime(time=STOCK_SPECIAL_WINDOWS["opening_locked"]["start"])
    closing_auction: GMSessionTime = GMSessionTime(time=STOCK_SPECIAL_WINDOWS["closing_auction"]["start"])
    after_hours: GMSessionTime = GMSessionTime(time=STOCK_SPECIAL_WINDOWS["after_hours"]["start"])

    def validate_times(self) -> "GMSessionSettings":
        """校验阶段内触发时间，拒绝尚未验证的盘后能力。"""
        for name in STOCK_SPECIAL_WINDOWS:
            value = getattr(self, name)
            _trading.validate_stock_phase(name, value.time, value.enabled)
        return self

    def validate_target(self, broker_type: str, market: str) -> None:
        """本地股票模拟账户也使用 GM 市场阶段。"""
        if broker_type != "gm" and (broker_type, market) != ("rebalance_signal", "cn_stock"):
            raise ValueError("集合竞价和盘后定价交易配置仅适用于股票（GM）")

    __forbid_unknown__ = True

    def validate(self) -> None:
        """在输入入口检查本对象的业务约束。"""
        self.validate_times()
