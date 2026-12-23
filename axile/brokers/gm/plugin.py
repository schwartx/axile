"""掘金 SDK 工厂。创建会话时才加载交易 SDK。"""

from collections.abc import Mapping

from axile.brokers import BaseAccountConfig, BrokerPlugin
from axile.brokers.gm.config import GMAccountConfig
from axile.brokers.gm.sessions import GMSessionSettings


def _configure_market_data(values: Mapping[str, object]):
    """配置隔离的掘金行情查询进程。"""
    from axile.brokers.gm.market_data import GMMarketDataConfig

    return GMMarketDataConfig.from_account_config(values)


def _create_broker(config: BaseAccountConfig):
    from axile.brokers.gm.broker import GMBroker

    return GMBroker(config)


def _connect_account(config: BaseAccountConfig) -> None:
    """仅在显式连接账户时加载可选的 GM 模块。"""
    from axile.brokers.gm.account_connection import connect_account

    connect_account(config)


def plugin() -> BrokerPlugin:
    """绑定同包的 broker.json 与 SDK 工厂。"""
    return BrokerPlugin(
        module=__name__,
        account_config_model=GMAccountConfig,
        create_broker=_create_broker,
        configure_market_data=_configure_market_data,
        connect_account=_connect_account,
        schedule_settings_model=GMSessionSettings,
    )
