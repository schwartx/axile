"""天勤账户凭据与模拟资金配置。"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Annotated, Literal

from msgspec import Meta

from axile.brokers.python.config import BaseAccountConfig, validate_single_line

_TQ_LIVE_CREDENTIALS = ("broker_name", "account_id", "account_password")


@dataclass(kw_only=True)
class TQAccountConfig(BaseAccountConfig):
    """天勤 TqSdk 账户配置."""

    broker_type: str = "tq"
    account_mode: Literal["live", "kq", "sim"]
    tq_username: Annotated[str, Meta(min_length=1, description="天勤账号")]
    tq_password: Annotated[str, Meta(min_length=1, description="天勤密码")]
    broker_name: Annotated[str | None, Meta(description="期货公司名称")] = field(default=None)
    account_id: Annotated[str | None, Meta(description="交易账户")] = field(default=None)
    account_password: Annotated[str | None, Meta(description="交易密码")] = field(default=None)
    initial_balance: Annotated[float, Meta(gt=0, description="本地模拟初始资金")] = field(default=10000000.0)

    @staticmethod
    def prepare(value: dict) -> dict:
        """按账户模式清除不适用的凭据和初始资金。"""
        normalized = dict(value, broker_type="tq")
        mode = normalized.get("account_mode")
        if mode != "live":
            for key in _TQ_LIVE_CREDENTIALS:
                normalized.pop(key, None)
        if mode != "sim":
            normalized.pop("initial_balance", None)
        return normalized

    def validate(self) -> None:
        """校验快期凭据与实盘账户的必填项。"""
        validate_single_line(self.tq_username, "tq_username")
        validate_single_line(self.tq_password, "tq_password")
        for name in _TQ_LIVE_CREDENTIALS:
            value = getattr(self, name)
            if value is not None:
                validate_single_line(value, name)
        if self.account_mode == "live":
            missing = [name for name in _TQ_LIVE_CREDENTIALS if not getattr(self, name)]
            if missing:
                raise ValueError(f"TqAccount 模式缺少必填字段: {', '.join(missing)}")
