"""天勤 SDK 工厂。创建会话时才加载交易 SDK。"""

from collections.abc import Mapping

from axile.brokers import BaseAccountConfig, BrokerPlugin
from axile.brokers.tq.config import TQAccountConfig


def _configure_market_data(values: Mapping[str, object]):
    """从账户设置提取快期登录，与期货资金账户无关。"""
    from axile.brokers.tq.market_data import TQMarketDataConfig

    return TQMarketDataConfig.from_account_config(values)


def _create_broker(config: BaseAccountConfig):
    from axile.brokers.tq.broker import TQBroker

    return TQBroker(config)


def plugin() -> BrokerPlugin:
    """绑定同包的 broker.json 与 SDK 工厂。"""
    return BrokerPlugin(
        module=__name__,
        account_config_model=TQAccountConfig,
        create_broker=_create_broker,
        configure_market_data=_configure_market_data,
    )
