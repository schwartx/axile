"""使用快期登录、通过独立天勤运行时读取行情。"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from threading import Lock

from axile.algorithms.utils.clock import clock_monotonic
from axile.brokers.python.config import validate_single_line
from axile.brokers.tq.runtime import TQRuntime
from axile.shared._native import Instrument, _trading
from axile.shared.market_data import MarketDataUnavailable
from axile.trace import bind as bind_trace

trace = bind_trace(__file__)


@dataclass(frozen=True, slots=True)
class TQMarketDataConfig:
    """仅保存快期登录信息。"""

    username: str = field(repr=False)
    password: str = field(repr=False)

    @classmethod
    def from_account_config(cls, values: Mapping[str, object]) -> TQMarketDataConfig:
        """从已保存设置提取行情使用的快期凭据。"""
        username, password = values.get("tq_username"), values.get("tq_password")
        if not isinstance(username, str) or not isinstance(password, str):
            raise ValueError("缺少快期行情登录配置")
        return cls(
            validate_single_line(username, "tq_username"),
            validate_single_line(password, "tq_password"),
        )

    def build_api(self):
        """使用 SDK 本地占位账户，禁止登录期货资金账户或云端模拟账户。"""
        from tqsdk import TqApi, TqAuth, TqSim

        return TqApi(account=TqSim(), auth=TqAuth(self.username, self.password))

    def open(self) -> TQMarketData:
        """创建独立行情源。"""
        return TQMarketData(self)


class TQMarketData:
    """复用行情事件泵，断线期间撤销旧快照。"""

    def __init__(self, config: TQMarketDataConfig) -> None:
        self._config = config
        self._io = Lock()
        self._runtime: TQRuntime | None = None
        self._closed = False

    def snapshot(self, symbols: Sequence[str], *, timeout: float) -> dict[str, _trading.PriceData]:
        """等待指定合约的行情快照。"""
        deadline = clock_monotonic() + timeout
        if not self._io.acquire(timeout=max(0.0, timeout)):
            raise TimeoutError("等待天勤行情查询超时")
        try:
            runtime = self._get_runtime(deadline)
            quotes = self._read(runtime, symbols, deadline)
            # @trace 天勤行情查询完成
            trace(len(symbols), len(quotes))
            return quotes
        except TimeoutError:
            # @summary 天勤行情查询超时
            trace(len(symbols), timeout)
            raise
        finally:
            self._io.release()

    def _get_runtime(self, deadline: float) -> TQRuntime:
        if self._closed:
            raise MarketDataUnavailable("天勤行情源已关闭")
        if self._runtime is None or not self._runtime.is_alive():
            self._runtime = TQRuntime(self._config.build_api)
        try:
            self._runtime.wait_ready(self._remaining(deadline))
        except RuntimeError:
            # @summary 快期行情登录失败，请检查网络和登录设置
            trace()
            raise MarketDataUnavailable("快期行情登录失败") from None
        return self._runtime

    def _read(self, runtime: TQRuntime, symbols: Sequence[str], deadline: float) -> dict[str, _trading.PriceData]:
        requested = list(symbols)
        try:
            keys = runtime.query_keys(requested, deadline)
            native = Instrument.resolve_keys(requested, keys)
            rows = runtime.quote_snapshots(native, timeout=self._remaining(deadline))
        except RuntimeError:
            # @summary 天勤行情查询失败
            trace(len(requested))
            raise MarketDataUnavailable("天勤行情查询失败") from None
        result = {}
        for code in native:
            quote = rows.get(code)
            if quote is None:
                self._remaining(deadline)
                # @trace 天勤未返回所需行情
                trace(code)
                raise MarketDataUnavailable("天勤未收到所需行情")
            if quote.last_price <= 0 or quote.timestamp <= 0:
                # @trace 天勤报价或行情时间无效
                trace(quote.symbol, quote.last_price, quote.timestamp)
                raise MarketDataUnavailable(f"天勤暂无 {quote.symbol} 的有效报价")
            result[quote.symbol] = quote
        return result

    @staticmethod
    def _remaining(deadline: float) -> float:
        remaining = deadline - clock_monotonic()
        if remaining <= 0:
            raise TimeoutError("等待天勤行情查询超时")
        return remaining

    def close(self) -> None:
        """释放独立行情事件泵。"""
        with self._io:
            self._closed = True
            runtime, self._runtime = self._runtime, None
            if runtime is not None:
                runtime.close()


def subscribe(source: dict, symbols: list[str], emit) -> None:
    """在独立行情进程中复用天勤事件泵。"""
    config = TQMarketDataConfig.from_account_config(source)
    runtime = TQRuntime(config.build_api, on_quote=emit)
    try:
        runtime.wait_ready(5)
        keys = runtime.query_keys(symbols, clock_monotonic() + 5)
        native = Instrument.resolve_keys(symbols, keys)
        if len(runtime.quote_snapshots(native)) != len(native):
            raise MarketDataUnavailable("天勤行情订阅不完整")
        runtime.wait_closed()
    finally:
        runtime.close()
