"""自定义行情与 Python SDK 共用的超时和异常。"""

QUOTE_TIMEOUT = 5.0


class MarketDataUnavailable(RuntimeError):
    """行情源配置或运行失败。"""


class MarketDataUnavailableError(ValueError):
    """行情不足以支持新增交易，查询与撤单不受影响。"""

    reason_code = "COMMON.MARKET_DATA.UNAVAILABLE"

    def __init__(self, symbol: str, reason: str) -> None:
        self.execution_error = f"{symbol} 行情不可用于交易：{reason}"
        super().__init__(self.execution_error)
