"""天勤 SDK 会话与执行回调。"""

from __future__ import annotations

from collections.abc import Mapping
from contextvars import copy_context
from copy import deepcopy
from functools import partial
from typing import cast
from uuid import uuid4

from axile.brokers.broker import Broker, planning_references
from axile.brokers.market_data import MarketDataStatus
from axile.brokers.tq.converters import to_account_assets, to_order, to_price_data, to_trade
from axile.brokers.tq.runtime import TQRuntime, snapshot_entity
from axile.shared._native import Instrument
from axile.shared._native._trading import AccountAssets, Order, PriceData, Trade
from axile.shared.china_futures import axile_symbol, normalize_catalog_symbol
from axile.shared.constants.trading import OrderType
from axile.shared.market_data_validation import MarketDataUnavailableError
from axile.shared.models.account_config import TQAccountConfig

_OFFSET_MAP = {
    "0": "OPEN",
    "1": "CLOSE",
    "3": "CLOSETODAY",
    "4": "CLOSE",
    "open": "OPEN",
    "close": "CLOSE",
    "close_today": "CLOSETODAY",
    "close_yesterday": "CLOSE",
}


def _require_order_transport(symbol: str, runtime: TQRuntime) -> None:
    if not runtime.synchronized:
        raise ConnectionError("天勤交易会话尚未同步")
    if not runtime.market_synchronized:
        raise MarketDataUnavailableError(symbol, "天勤行情会话尚未同步")


class TQBroker(Broker):
    """持有天勤 API 线程。"""

    runtime: TQRuntime | None = None

    def _close(self) -> None:
        if self.runtime is not None:
            self.runtime.close()
            self.runtime = None

    @staticmethod
    def _build_api(config: TQAccountConfig) -> object:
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

    def _setup(self) -> None:
        """初始化执行状态和交易接口专属回调。"""
        self._monitoring = False

    def _config(self) -> TQAccountConfig:
        if not isinstance(self.account_config, TQAccountConfig):
            raise RuntimeError("TqSdk 配置不可用")
        return self.account_config

    def connect(self, *, request=None) -> None:
        """建立账户会话。"""
        account_config = self.account_config
        if not isinstance(account_config, TQAccountConfig):
            raise TypeError("账户需要 TQAccountConfig")
        self.connection.step("api_connection", "running")
        self._sdk_keys: dict[str, set[str] | None] = {"order": set(), "trade": set()}
        runtime = self.runtime = TQRuntime(lambda: self._build_api(account_config), connection=self.connection)
        runtime.on_event = self._receive
        runtime.on_collection = self._pump_collection
        runtime.on_quote = self._receive_quote
        self.on_connection("catalog_ready")

    def download_instruments(self, keys, by_product):
        """通过已连接的账户会话下载合约。"""
        from axile.shared._native._trading import dispatch

        send = partial(dispatch, self.account)
        runtime = self._require_runtime()
        if not by_product:
            keys = runtime.query_keys(keys, send=send)
            if not keys:
                return []
        return send("query_instruments", partial(runtime.instrument_specs, keys, by_product))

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

    def _quote_keys(self, symbols):
        runtime = self._require_runtime()
        keys = [normalize_catalog_symbol(symbol) for symbol in symbols]
        local = {s for s in keys if "." not in s}
        if not local:
            return keys
        resolved = {}
        for key in runtime.subscription_keys():
            code = key.partition(".")[2]
            if code in local:
                if code in resolved:
                    raise ValueError(f"合约代码存在交易所歧义: {code}")
                resolved[code] = key
        missing = sorted(local.difference(resolved))
        if missing:
            if hasattr(self, "account"):
                resolved.update({s: row.key for s, row in self.instruments(missing).items()})
            else:
                native = Instrument.resolve_keys(missing, runtime.query_keys(missing, 5.0))
                resolved.update(zip(missing, native, strict=True))
        return [resolved.get(key, key) for key in keys]

    def _market_data_order_symbols(self, symbol: str) -> tuple[str, str]:
        native_symbol = self._quote_keys([symbol])[0]
        return native_symbol, axile_symbol(native_symbol)

    def _market_data_matches_order_symbol(self, symbol: str, quote: PriceData) -> bool:
        native_symbol, quote_symbol = self._market_data_order_symbols(symbol)
        return quote.symbol == quote_symbol and quote.native_symbol == native_symbol

    def _get_planning_market_data(
        self, symbols: list[str], reference_symbols: tuple[str, ...]
    ) -> tuple[dict[str, PriceData], dict[str, PriceData]]:
        market_data = self.get_market_data(symbols) if symbols else {}
        if reference_symbols and self._require_runtime().market_synchronized:
            return market_data, planning_references(market_data, reference_symbols, self.quotes)
        return market_data, {}

    def get_market_data(self, symbols: list[str]) -> dict[str, PriceData]:
        """按需读取当前虚拟盘口。"""
        runtime = self._require_runtime()
        tq_symbols = self._quote_keys(symbols)
        rows = runtime.quote_snapshots(tq_symbols)
        result: dict[str, PriceData] = {}
        for row in rows.values():
            quote = to_price_data(row)
            quote = quote.updated(source="tq.subscription", time_basis="exchange")
            self.quotes.update(quote)
            result[quote.symbol] = self.quotes[quote.symbol]
        if result:
            self.on_quote()
        return result

    def send_order(self, authorize, symbol, direction, order_type, volume, price, *, instrument, offset_flag):
        """使用交易计划的原生合约代码，在发送前确认授权。"""
        runtime = self._require_runtime()
        _require_order_transport(symbol, runtime)
        offset = _OFFSET_MAP.get(str(offset_flag))
        if offset is None:
            raise ValueError(f"TqSdk 不支持开平标志: {offset_flag}")
        tq_symbol = instrument.key
        order_id = uuid4().hex

        def submit(api: object) -> dict[str, object]:
            _require_order_transport(symbol, runtime)
            insert_order = getattr(api, "insert_order")
            arguments: dict[str, object] = {
                "symbol": tq_symbol,
                "direction": direction.value,
                "offset": offset,
                "volume": int(volume),
                "limit_price": None if order_type is OrderType.MARKET else float(price),
                "order_id": order_id,
            }

            authorize(order_id)
            native_order = insert_order(**arguments)
            row = snapshot_entity(native_order)
            row["order_id"] = order_id

            return row

        result = runtime.call(partial(copy_context().run, submit))
        return to_order({**result, "offset": offset})

    def cancel_order(self, symbol: str, order_id: str, *, authorize=None) -> bool:
        """按委托编号提交撤单。"""
        runtime = self._require_runtime()

        def cancel(api):
            if not runtime.synchronized:
                raise ConnectionError("天勤交易会话尚未同步")

            if authorize is not None:
                authorize()
            return getattr(api, "cancel_order")(order_id)

        runtime.call(partial(copy_context().run, cancel))
        return True

    def _query_order_rows(self) -> list[dict[str, object]]:
        runtime = self._require_runtime()

        def query(api):
            return [snapshot_entity(row) for row in getattr(api, "get_order")().values()]

        return runtime.call(query)

    def _query_trade_rows(self) -> list[dict[str, object]]:
        """仅转换业务查询使用的快照。"""

        def query(api):
            return [snapshot_entity(row) for row in getattr(api, "get_trade")().values()]

        return self._require_runtime().call(query)

    def get_pending_orders(self, symbol: str | None = None) -> list[Order]:
        """查询未完成委托，可按品种筛选。"""
        return self.query_recent_orders(symbol)

    def reconcile_terminal_order(self, symbol: str, order_id: str) -> Order | None:
        """读取 SDK 订单真实终态；缺失订单保持未知。"""
        rows = self._query_order_rows()
        for row in rows:
            order = to_order(row)
            if order.order_id == order_id and order.symbol == symbol:
                return order
        return None

    def query_trades(self, symbol: str, order_id: str) -> list[Trade]:
        """按委托编号查询成交。"""
        trades = self.query_recent_trades(symbol)
        return [trade for trade in trades if trade.order_id == order_id]

    def query_recent_orders(self, symbol: str | None = None) -> list[Order]:
        """读取天勤当前同步的账户委托集合。"""
        if symbol is not None:
            symbol = axile_symbol(symbol)
        rows = self._query_order_rows()
        orders = [to_order(row) for row in rows]
        return [order for order in orders if symbol is None or order.symbol == symbol]

    def query_recent_trades(self, symbol: str | None = None) -> list[Trade]:
        """读取天勤当前交易日的账户成交集合。"""
        if symbol is not None:
            symbol = axile_symbol(symbol)
        rows = self._query_trade_rows()
        trades = [to_trade(row) for row in rows]
        return [trade for trade in trades if symbol is None or trade.symbol == symbol]

    def initialize_websocket(self, symbols: list[str] | None = None) -> None:
        """启动行情订阅。"""
        if symbols:
            runtime = self._require_runtime()
            runtime.subscribe(self._quote_keys(symbols))
            self._monitoring = True

    def is_monitoring(self) -> bool:
        """检查行情监控状态。"""
        return self._monitoring and self.market_data_status() == "ready"

    def account_mark(self) -> str:
        """返回交易接口账户标识。"""
        config = self._config()
        return config.account_id or config.tq_username

    def _receive_quote(self, publish):
        self._receive("quote", deepcopy(publish()))

    def _receive(self, kind, payload) -> bool:
        try:
            self._on_runtime_event(kind, payload)
        except Exception:
            self.logger.exception("天勤事件处理失败")
            return False
        return True

    def _pump_collection(self, getter, kind: str, is_changing, reset: bool) -> None:
        previous = self._sdk_keys[kind]
        if previous is None:
            reset = True
            previous = set()
        rows = getter()
        if not isinstance(rows, Mapping):
            return
        keys = {str(k) for k in rows if not str(k).startswith("_")}
        replacing = kind == "order" and self._require_runtime().synchronized and (reset or bool(previous - keys))
        current = []
        delivered = True
        for key, value in rows.items():
            if str(key) not in keys:
                continue
            changed = reset or str(key) not in previous or is_changing(value)
            if changed or replacing:
                row = snapshot_entity(value)
                if replacing:
                    current.append(row)
                else:
                    delivered &= self._receive(kind, row)
        if replacing:
            delivered = self._receive(
                "orders.reset",
                {"rows": current},
            )
        self._sdk_keys[kind] = keys if delivered else None

    def _on_runtime_event(self, kind: str, row: dict[str, object]) -> None:
        if kind == "quote":
            value = to_price_data(row)
            self.quotes.update(value)
            self.on_quote(value)
        elif kind == "order":
            self.on_order(to_order(row))
        elif kind == "disconnected":
            self.on_connection("disconnected", "天勤交易连接已断开，委托状态待确认")
        elif kind == "market_connection":
            if row.get("ready") is not True:
                self.quotes.clear()
            self.connection.market_changed()
        elif kind == "orders.reset":
            rows = cast(list[dict[str, object]], row["rows"])
            self.on_order(rows, reset=True)
        elif kind == "trade":
            self.on_trade(to_trade(row))
        elif kind == "notification":
            message = str(row.get("content") or "")
            if "撤单" in message and any(word in message for word in ("失败", "拒绝")):
                symbol = axile_symbol(str(row.get("instrument_id") or row.get("symbol") or ""))
                self.on_order({**row, "symbol": symbol}, cancel_error=message)

    def _catalog_checkpoint(self):
        if self._closed:
            raise ConnectionError("天勤会话已关闭")

    def get_account_assets(self) -> AccountAssets:
        """在同一 SDK 周期读取资金与持仓。"""
        runtime = self._require_runtime()
        account, positions, _, _ = runtime.call(lambda api: self.query_account(api, include_orders=False))
        return self.value_positions(account, positions, self.instruments(positions), valuation_cache_only=False)

    def query_account(self, api, *, include_orders):
        """同一次 SDK 更新中读取资金、持仓和成交。"""
        runtime = self._require_runtime()

        if not runtime.synchronized:
            raise ConnectionError("天勤交易连接尚未恢复")
        with self.connection.accessing():
            native_account = getattr(api, "get_account")()
            native_positions = getattr(api, "get_position")()
            orders = (
                [to_order(row) for key, row in getattr(api, "get_order")().items() if not str(key).startswith("_")]
                if include_orders
                else None
            )
            # 同一次 wait_update 中的原生持仓和逐笔共享一个观测时点。
            fills = [to_trade(row) for key, row in getattr(api, "get_trade")().items() if not str(key).startswith("_")]
        account = snapshot_entity(native_account)
        positions: dict[str, object] = {
            str(symbol): snapshot_entity(row)
            for symbol, row in native_positions.items()
            if any(
                float(getattr(row, name, 0) or 0) != 0
                for name in ("pos_long_today", "pos_long_his", "pos_short_today", "pos_short_his")
            )
        }
        return account, positions, fills, orders

    def value_positions(self, account, positions, instruments, *, valuation_cache_only):
        """使用本次读取的持仓和合约行情换算资产。"""
        runtime = self._require_runtime()
        symbols = list(positions)
        # 权益和手数来自账户快照，定手数执行无需等待持仓市值的行情。
        if valuation_cache_only:
            quotes = runtime.cached_quote_snapshots(symbols)
        else:
            quotes = runtime.quote_snapshots(symbols) if symbols else {}
        return to_account_assets(account, positions, quotes, instruments)

    def read_quotes(self, symbols):
        """读取组合所需的行情快照。"""
        return self.get_market_data(symbols)

    def planning_quotes(self, symbols, references):
        """分别读取必要行情和参考行情。"""
        return self._get_planning_market_data(symbols, references)

    def read_assets(self, *, positions="broker", execution=None):
        """读取账户资产及持仓。"""
        if positions == "broker" and self.account.ledger.execution is not None:
            return self.account.ledger.read_assets(None, execution=execution)
        return super().read_assets(positions=positions, execution=execution)

    def initial_assets(self, expected, require_positions=False, quantity=False):
        """优先复用本轮执行已核准的持仓基准。"""
        if not quantity:
            return super().initial_assets(expected, require_positions)
        from axile.brokers.tq import fills

        ledger = self.account.ledger
        execution = ledger.initial_execution(expected, require_positions)
        if execution is not None:
            return ledger.read_assets(None, execution=execution)
        return fills.get_account_assets(self.account, execution=expected, valuation_cache_only=True)

    order_error = ValueError

    def send_cancel(self, symbol, order_id, authorize, event_id):
        """提交撤单并返回柜台受理结果。"""
        return self.cancel_order(symbol, order_id, authorize=authorize)
