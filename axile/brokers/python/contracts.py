"""Python 适配器使用的 SDK 工厂和运行时能力。"""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import KW_ONLY, dataclass, is_dataclass
from typing import TYPE_CHECKING, Literal

from axile.brokers.descriptor import BrokerDescriptor
from axile.brokers.python.config import BaseAccountConfig
from axile.brokers.python.market_data import MarketDataFactory
from axile.shared.order_param_model import OrderParamModel

if TYPE_CHECKING:
    from axile.brokers.python.broker import Broker


@dataclass(frozen=True, slots=True)
class BrokerPlugin:
    """Python SDK 插件。工厂只构造未登录的柜台实例。"""

    descriptor: BrokerDescriptor
    account_config_model: type[BaseAccountConfig]
    create_broker: Callable[[BaseAccountConfig], Broker] | None = None
    required_modules: tuple[str, ...] = ()
    max_parallel_symbols: int | None = 1
    connect_account: Callable[[BaseAccountConfig], None] | None = None
    schedule_settings_model: type | None = None
    configure_market_data: MarketDataFactory | None = None
    trading_day_source: Literal["broker", "calendar", "date"] = "broker"
    check_orders: bool = False
    manual_quantities: bool = False

    _: KW_ONLY
    instrument_kind: Literal["spot", "stock", "futures", "integer_futures", "linear"] = "spot"
    install_extra: str | None = None
    order_param_model: OrderParamModel = OrderParamModel.UNKNOWN
    algorithm_scope_key: Callable[[str], str] = str
    signal_quotes: bool = False
    signal_parameters: bool = False
    market_fields: tuple[str, ...] | None = None
    income_history: bool = False
    history_prices: bool = False
    history_trades: bool = False
    settlement_queries: bool = False
    reference_quotes: bool = False

    def __post_init__(self) -> None:
        """校验 Python 适配器所需的工厂参数。"""
        if self.schedule_settings_model is not None and not is_dataclass(self.schedule_settings_model):
            raise TypeError("schedule_settings_model 必须是 dataclass")
        if not issubclass(self.account_config_model, BaseAccountConfig):
            raise TypeError("account_config_model 必须继承 BaseAccountConfig")
        if self.max_parallel_symbols is not None and self.max_parallel_symbols < 1:
            raise ValueError("max_parallel_symbols 必须大于等于 1")

    def check_market(self, other: BrokerPlugin) -> None:
        """同一市场的接口须共用名称与交易时段。"""
        market = self.descriptor.market
        peer = other.descriptor.market
        if market and peer and market.id == peer.id and market != peer:
            raise ValueError(f"市场 {market.id!r} 的名称或交易时段规则不一致")
