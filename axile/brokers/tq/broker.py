"""天勤 SDK 会话与执行回调。"""

from __future__ import annotations

from typing import cast
from uuid import uuid4

from axile.algorithms.utils.clock import clock_monotonic
from axile.brokers.python.broker import Broker
from axile.brokers.python.fields import native_number
from axile.brokers.python.market_data import MarketDataStatus
from axile.brokers.tq.config import TQAccountConfig
from axile.brokers.tq.converters import has_position, to_order, to_positions, to_trade
from axile.brokers.tq.runtime import TQRuntime
from axile.shared._native import _trading
from axile.shared.constants.trading import OrderType
from axile.shared.market_data import MarketDataUnavailableError

_OFFSET_MAP = {
    "open": "OPEN",
    "close": "CLOSE",
    "close_today": "CLOSETODAY",
    "close_yesterday": "CLOSE",
}


def _records(rows, convert, symbol: str | None, order_id: str | None = None):
    records = (convert(row) for row in rows.values() if order_id is None or row.get("order_id") == order_id)
    return [record for record in records if symbol is None or record.symbol == symbol]


class TQBroker(Broker):
    """持有天勤 API 线程。"""

    runtime: TQRuntime | None = None

    def _close(self) -> None:
        if self.runtime is not None:
            self.runtime.close()
            self.runtime = None

    @staticmethod
    def _build_api(config: TQAccountConfig):
        from tqsdk import TqAccount, TqApi, TqAuth, TqKq, TqSim

        auth = TqAuth(config.tq_username, config.tq_password)
        if config.account_mode == "live":
            account = TqAccount(
                cast(str, config.broker_name), cast(str, config.account_id), cast(str, config.account_password)
            )
        elif config.account_mode == "sim":
            account = TqSim(init_balance=config.initial_balance)
        else:
            account = TqKq()
        return TqApi(account=account, auth=auth)

    def _config(self) -> TQAccountConfig:
        if not isinstance(self.account_config, TQAccountConfig):
            raise RuntimeError("TqSdk 配置不可用")
        return self.account_config

    def connect(self, *, request=None) -> None:
        """建立账户会话。"""
        config = self._config()
        self.connection.step("api_connection", "running")
        self.runtime = TQRuntime(lambda: self._build_api(config), broker=self)

    def download_instruments(self, keys, by_product):
        """通过已连接的账户会话下载合约。"""
        runtime = self._require_runtime()
        if by_product:
            return runtime.instrument_specs(keys, True)
        deadline = clock_monotonic() + 15
        native = runtime.query_keys(keys, deadline)
        return runtime.instrument_specs(native, False, deadline=deadline) if native else []

    def _require_runtime(self) -> TQRuntime:
        if self.runtime is None:
            raise RuntimeError("TqSdk 运行时尚未初始化")
        return self.runtime

    def is_connected(self) -> bool:
        """检查账户连接状态。"""
        return not self._closed and self.runtime is not None and self.runtime.is_alive() and self.runtime.synchronized

    def connection_revision(self) -> int:
        """提供原生断线代次，宿主在 SDK 补齐后重新确认账户状态。"""
        return self.runtime.connection_revision if self.runtime is not None else 0

    def connection_recovery_in_progress(self) -> bool:
        """活着的 SDK 负责自身重连，宿主等待完整截面后再核对。"""
        return self.runtime is not None and self.runtime.is_alive() and not self.runtime.synchronized

    def market_data_status(self) -> MarketDataStatus:
        """读取天勤行情同步状态。"""
        runtime = self.runtime
        if runtime is None or not runtime.is_alive():
            return "disconnected"
        return "ready" if runtime.market_synchronized else "disconnected"

    def initialize_websocket(self, symbols: list[str]) -> None:
        """执行结束时空列表释放本轮行情推送，持仓行情继续接收。"""
        self._require_runtime().select_execution(symbols)

    def get_market_data(self, symbols: list[str]) -> dict[str, _trading.PriceData]:
        """直接订阅合约目录已确认的交易所代码，返回账户使用的本地代码。"""
        rows = self._require_runtime().quote_snapshots(symbols)
        return {quote.symbol: quote for quote in rows.values()}

    def send_order(self, authorize, symbol, direction, order_type, volume, price, *, instrument, offset_flag, **kwargs):
        """使用交易计划的原生合约代码，在发送前确认授权。"""
        runtime = self._require_runtime()
        if order_type not in (OrderType.LIMIT, OrderType.MARKET):
            raise ValueError("不支持的委托类型")
        offset = _OFFSET_MAP.get(offset_flag)
        if offset is None:
            raise ValueError(f"TqSdk 不支持开平标志: {offset_flag}")
        order_id = uuid4().hex
        arguments = {
            "symbol": instrument,
            "direction": direction.value,
            "offset": offset,
            "volume": int(volume),
            "limit_price": None if order_type is OrderType.MARKET else float(price),
            "order_id": order_id,
        }

        def submit(api) -> _trading.Order:
            if not runtime.synchronized:
                raise ConnectionError("天勤交易会话尚未同步")
            if not runtime.market_synchronized:
                raise MarketDataUnavailableError(symbol, "天勤行情会话尚未同步")
            authorize(order_id)
            return to_order(api.insert_order(**arguments))

        return runtime.call(submit)

    def send_cancel(self, symbol, order_id, authorize, event_id) -> bool:
        """按委托编号提交撤单。"""
        runtime = self._require_runtime()

        def cancel(api):
            if not runtime.synchronized:
                raise ConnectionError("天勤交易会话尚未同步")
            authorize()
            api.cancel_order(order_id)

        runtime.call(cancel)
        return True

    def get_pending_orders(self, symbol: str | None = None) -> list[_trading.Order]:
        """查询未完成委托，可按品种筛选。"""
        return [order for order in self.query_recent_orders(symbol) if not order.is_completed()]

    def reconcile_terminal_order(self, symbol: str | None, order_id: str) -> _trading.Order | None:
        """读取 SDK 委托状态，缺失委托保持未知。"""

        def query(api):
            row = api.get_order().get(order_id)
            if row is None:
                return None
            order = to_order(row)
            return order if symbol is None or order.symbol == symbol else None

        return self._require_runtime().call(query)

    def query_trades(self, symbol: str, order_id: str) -> list[_trading.Trade]:
        """按委托编号查询成交。"""
        return self._require_runtime().call(lambda api: _records(api.get_trade(), to_trade, symbol, order_id))

    def query_recent_orders(self, symbol: str | None = None) -> list[_trading.Order]:
        """读取天勤当前同步的账户委托集合。"""
        return self._require_runtime().call(lambda api: _records(api.get_order(), to_order, symbol))

    def query_recent_trades(self, symbol: str | None = None) -> list[_trading.Trade]:
        """读取天勤当前交易日的账户成交集合。"""
        return self._require_runtime().call(lambda api: _records(api.get_trade(), to_trade, symbol))

    def account_mark(self) -> str:
        """返回交易接口账户标识。"""
        config = self._config()
        return config.account_id or config.tq_username

    def account_snapshot(self, refresh, execution):
        """一次 wait_update 内取得资金、持仓与已确认的成交。"""
        runtime = self._require_runtime()

        def query(api):
            if not runtime.synchronized:
                raise ConnectionError("天勤交易连接尚未恢复")
            with self.connection.accessing():
                account = api.get_account()
                available = native_number(account["available"])
                balance = native_number(account["balance"])
                if available is None or balance is None:
                    raise ValueError("天勤尚未提供有效的账户权益和可用资金")
                if refresh:
                    return available, balance, {}, ()
                positions = {symbol: dict(row) for symbol, row in api.get_position().items() if has_position(row)}
                return available, balance, positions, [to_trade(row) for row in api.get_trade().values()]

        available, balance, positions, fills = runtime.call(query)
        symbols = list(positions)
        # 定手数执行不等行情。缺价时仍保留独立的合约乘数。
        quotes = runtime.cached_quote_snapshots(symbols) if execution else runtime.quote_snapshots(symbols)
        units = {key: q.volume_multiple for key, q in quotes.items() if q.volume_multiple is not None}
        missing = [key for key in positions if key not in units]
        if missing:
            units.update((row.key, row.multiplier) for row in runtime.instrument_specs(missing, False))
        assets = _trading.AccountAssets.create(
            available_cash=available,
            total_asset=balance,
            positions_data=to_positions(positions, quotes, units),
            broker_type="tq",
        )
        return assets, fills
