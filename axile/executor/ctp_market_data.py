"""仅在打开行情源时加载 CTP 的原生 SDK。"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass, field
from importlib.util import find_spec
from typing import TYPE_CHECKING

from axile.channels.market_data import MarketDataUnavailable
from axile.executor.ctp_input_validation import validate_credential
from axile.executor.models.unified_input_accounts import validate_connection_endpoint

if TYPE_CHECKING:
    from axile.executor.ctp.market_data import CtpMarketData

if find_spec("openctp_ctp") is None:
    raise ImportError("当前服务未安装 CTP 行情依赖")


@dataclass(frozen=True, slots=True)
class CtpMarketDataConfig:
    """行情连接的独立配置。"""

    front: str
    broker_id: str
    investor_id: str
    password: str = field(repr=False)

    @staticmethod
    def _validate_front(front: str) -> str:
        return validate_connection_endpoint(
            front, scheme="required", allowed_schemes=frozenset({"tcp"}), port="required"
        )

    @classmethod
    def from_front(cls, front: str) -> CtpMarketDataConfig:
        """使用空凭据登录允许匿名访问的行情前置。"""
        return cls(cls._validate_front(front), "", "", "")

    @classmethod
    def from_account_config(cls, values: Mapping[str, object]) -> CtpMarketDataConfig:
        """读取行情地址和行情登录字段。"""
        front, password = values.get("md_front"), values.get("password")
        if not isinstance(front, str):
            raise ValueError("缺少 CTP 行情前置地址")
        if not isinstance(password, str) or not password or any(char in password for char in "\r\n\0"):
            raise ValueError("CTP 行情密码格式不正确")
        return cls(
            cls._validate_front(front),
            validate_credential("broker_id", values.get("broker_id")),
            validate_credential("investor_id", values.get("investor_id")),
            password,
        )

    def open(self) -> CtpMarketData:
        """构造未连接的行情源。"""
        try:
            from axile.executor.ctp.market_data import CtpMarketData
        except ImportError as exc:
            raise MarketDataUnavailable("无法加载 CTP 行情依赖") from exc
        return CtpMarketData(self)
