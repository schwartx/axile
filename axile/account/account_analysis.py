"""由 Python Broker 插件确定可用流水范围并读取缺少的汇率。"""

from math import isfinite
from zoneinfo import ZoneInfo

from axile.algorithms.utils.clock import clock_now
from axile.brokers import get_broker_plugin
from axile.shared.adapter_input import AdapterError


def income_start(broker_type: str) -> str:
    """由提供历史流水的 Broker 决定当前回溯期限。"""
    start = get_broker_plugin(broker_type).income_history_start
    assert start is not None
    return start(clock_now(tz=ZoneInfo("Asia/Shanghai"))).isoformat()


def history_prices(
    broker_type: str, account_config: dict, closes: dict[str, list[int]], currency: str
) -> dict[str, dict[str, float]]:
    """使用独立行情配置查询收盘汇率，不占用交易会话。"""
    plugin = get_broker_plugin(broker_type)
    if not plugin.history_prices or not plugin.configure_market_data:
        raise AdapterError(422, detail="该交易接口不支持历史行情")
    try:
        market = plugin.configure_market_data(account_config)
        result = {}
        for source, times in closes.items():
            rates = plugin.history_prices(market, source, times, currency, None)
            result[source] = {str(at): price for at, price in rates.items() if isfinite(price) and price > 0}
        return result
    except Exception:
        raise AdapterError(502, detail="历史行情查询失败，请稍后重试") from None
