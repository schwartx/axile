"""独立行情插件适配，按传入账户配置查询缺少的标的。"""

from typing import Any

from axile.brokers.market_data import MarketDataUnavailable
from axile.shared.adapter_input import AdapterError
from axile.shared.market_data import read_market_data


def read_quotes(broker_type: str, config: dict[str, Any], symbols: list[str], timeout: float) -> dict:
    """只访问插件提供的独立行情源，不建立交易连接。"""
    try:
        return read_market_data(broker_type, config, symbols, timeout=timeout)
    except ValueError as exc:
        raise AdapterError(422, detail=str(exc)) from exc
    except (ImportError, KeyError, MarketDataUnavailable) as exc:
        message = str(exc) if isinstance(exc, MarketDataUnavailable) else "行情交易接口不可用"
        raise AdapterError(503, detail=message) from exc
    except TimeoutError as exc:
        raise AdapterError(504, detail=str(exc)) from exc
