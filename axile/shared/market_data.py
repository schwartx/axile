"""自定义行情与 Python SDK 共用的超时和异常。"""

QUOTE_TIMEOUT = 5.0


class MarketDataUnavailable(RuntimeError):
    """行情源配置或运行失败。"""
