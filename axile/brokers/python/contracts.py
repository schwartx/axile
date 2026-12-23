"""Python 适配器使用的 SDK 工厂和运行时能力。"""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass, is_dataclass
from typing import TYPE_CHECKING, ClassVar, Literal

from axile.brokers.python.market_data import MarketDataFactory
from axile.shared.models.account_config import BaseAccountConfig
from axile.shared.models.broker import BrokerInfo

if TYPE_CHECKING:
    from axile.brokers.python.broker import Broker
    from axile.shared._native._trading import PriceData


@dataclass(frozen=True, slots=True)
class BrokerPlugin(BrokerInfo):
    """Python SDK 插件。工厂只构造未登录的柜台实例。"""

    native: ClassVar[bool] = False
    account_config_model: type[BaseAccountConfig]
    create_broker: Callable[[BaseAccountConfig], Broker] | None = None
    required_modules: tuple[str, ...] = ()
    max_parallel_symbols: int | None = 1
    signal_contract: Callable[[str, PriceData, dict], dict] | None = None
    connect_account: Callable[[BaseAccountConfig], None] | None = None
    schedule_settings_model: type | None = None
    configure_market_data: MarketDataFactory | None = None
    trading_day_source: Literal["broker", "calendar", "date"] = "broker"
    check_orders: bool = False
    manual_quantities: bool = False

    def __post_init__(self) -> None:
        """校验 Python 适配器所需的工厂参数。"""
        if self.schedule_settings_model is not None and not is_dataclass(self.schedule_settings_model):
            raise TypeError("schedule_settings_model 必须是 dataclass")
        if not issubclass(self.account_config_model, BaseAccountConfig):
            raise TypeError("account_config_model 必须继承 BaseAccountConfig")
        if self.max_parallel_symbols is not None and self.max_parallel_symbols < 1:
            raise ValueError("max_parallel_symbols 必须大于等于 1")
