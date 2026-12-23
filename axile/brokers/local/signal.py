"""调仓信号交易接口的账户配置与静态能力。"""

from axile.brokers import list_brokers
from axile.shared.market import CN_STOCK
from axile.shared.models.broker import BrokerDescriptor
from axile.shared.order_param_model import OrderParamModel

SIGNAL_BROKER = "rebalance_signal"


def signal_market_descriptor(market: str) -> BrokerDescriptor:
    """按信号市场取得行情和合约参数能力。"""
    for plugin in list_brokers():
        descriptor = plugin.descriptor
        if descriptor.market and descriptor.portfolio and descriptor.market.id == market:
            return descriptor
    raise ValueError("请选择已注册的调仓信号市场")


def signal_order_model(descriptor: BrokerDescriptor) -> OrderParamModel:
    """股票按买卖方向下单，合约按持仓方向下单。"""
    return OrderParamModel.DIRECTIONAL if descriptor.market == CN_STOCK else OrderParamModel.POSITION_SIDE
