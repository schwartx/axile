"""掘金账户的调仓阶段设置。"""

from dataclasses import dataclass

from axile.shared._native._trading import STOCK_PHASE_STARTS, validate_stock_phase


@dataclass(kw_only=True, frozen=True)
class GMSessionTime:
    """一次独立阶段触发。"""

    enabled: bool = False
    time: str

    __forbid_unknown__ = True


@dataclass(kw_only=True, frozen=True)
class GMSessionSettings:
    """GM 自动调仓阶段；盘后专用委托尚未验证，禁止启用。"""

    opening_cancelable: GMSessionTime = GMSessionTime(time=STOCK_PHASE_STARTS["opening_cancelable"])
    opening_locked: GMSessionTime = GMSessionTime(time=STOCK_PHASE_STARTS["opening_locked"])
    closing_auction: GMSessionTime = GMSessionTime(time=STOCK_PHASE_STARTS["closing_auction"])
    after_hours: GMSessionTime = GMSessionTime(time=STOCK_PHASE_STARTS["after_hours"])

    def validate(self) -> None:
        """校验阶段内触发时间，拒绝尚未验证的盘后能力。"""
        for name in STOCK_PHASE_STARTS:
            value = getattr(self, name)
            validate_stock_phase(name, value.time, value.enabled)

    def validate_target(self, broker_type: str, market: str) -> None:
        """本地股票模拟账户也使用 GM 市场阶段。"""
        if broker_type != "gm" and (broker_type, market) != ("rebalance_signal", "cn_stock"):
            raise ValueError("集合竞价和盘后定价交易配置仅适用于股票（GM）")

    __forbid_unknown__ = True
