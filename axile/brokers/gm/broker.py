"""
掘金 SDK 会话与执行回调。

通过单账户 bridge 调用 SDK。

Examples
--------
>>> from axile.brokers.gm.broker import GMBroker
>>> from axile.brokers.gm.config import GMAccountConfig
>>> config = GMAccountConfig(
...     connection_mode="terminal",
...     account_id="your_account_id",
...     token="your_token",
...     terminal_path="C:/goldminer3",
... )
>>> broker = GMBroker(config)
>>> broker.connect()
>>> broker.initialize_websocket()
>>> broker.close()
"""

from __future__ import annotations

import math
from pathlib import Path
from typing import Any, cast

from gm.api import (  # type: ignore
    OrderSide_Buy,
    OrderSide_Sell,
    OrderType_Limit,
    OrderType_Market,
    PositionEffect_Close,
    PositionEffect_Open,
)

from axile.brokers.gm.common import (
    convert_gm_trade_to_trade_record,
    from_gm_current,
    from_gm_order,
)
from axile.brokers.gm.config import GMAccountConfig
from axile.brokers.gm.core.api_bridge import GM_MARKET_OPERATIONS, GMSdkOperation
from axile.brokers.gm.core.strategy_bridge import GMStrategyBridge
from axile.brokers.gm.terminal import gm_rpc_port, launch_gm_terminal, wait_for_gm_port
from axile.brokers.python.broker import Broker
from axile.brokers.python.connection_state import preserve_connection_failure
from axile.brokers.python.fields import is_positive_integer_volume, native_number
from axile.brokers.python.market_data import MarketDataStatus
from axile.shared._native._core import gm_to_axile, to_gm
from axile.shared._native._trading import (
    AccountAssets,
    Order,
    Position,
    PriceData,
    Trade,
)
from axile.shared.constants import OrderStatus
from axile.shared.constants.trading import OrderDirection, OrderType, PositionDirection
from axile.trace import bind as bind_trace

trace = bind_trace(__file__)


def _gm_available_volume(position: dict[str, Any]) -> float:
    """读取 GM 当前真实可平数量."""
    raw_available = position["available_now"]
    return max(float(raw_available or 0), 0.0)


def _gm_cash_number(cash: dict[str, Any], field: str) -> float:
    """读取必需的有限资金数值，错误中只包含字段名和原因。"""
    value = cash.get(field)
    if value is None:
        raise ValueError(f"GM 资金字段 {field} 缺失")
    if isinstance(value, bool):
        raise ValueError(f"GM 资金字段 {field} 不能为布尔值")
    try:
        number = float(value)
    except (TypeError, ValueError, OverflowError):
        raise ValueError(f"GM 资金字段 {field} 不是有效数值") from None
    if not math.isfinite(number):
        raise ValueError(f"GM 资金字段 {field} 必须为有限数值")
    return number


def _gm_cash_snapshot(raw_cash: Any) -> tuple[float, float, tuple[float | None, float | None]]:
    """解析股票现金账户权益和冻结资金，未知的对账字段不补零。"""
    if raw_cash is None:
        raise ValueError("GM 资金快照缺失，无法读取 nav / available")
    try:
        cash = dict(raw_cash)
    except (TypeError, ValueError):
        raise ValueError("GM 资金快照格式非法，无法读取 nav / available") from None
    nav = _gm_cash_number(cash, "nav")
    available = _gm_cash_number(cash, "available")

    def optional(field: str) -> float | None:
        try:
            return _gm_cash_number(cash, field)
        except ValueError:
            return None

    order_frozen = optional("order_frozen")
    market_value = optional("market_value")
    trace(nav, available, order_frozen, market_value, cash.get("balance"))
    return nav, available, (order_frozen, market_value)


class GMBroker(Broker):
    """持有掘金 SDK 会话。"""

    bridge: GMStrategyBridge | None = None

    def _open(self, config, events, connection) -> None:
        bridge = GMStrategyBridge(
            token=config.token,
            account_id=config.account_id,
            broker=events,
            serv_addr=config.serv_addr,
            subscribe_symbols=[],
            connection=connection,
        )
        self.bridge = bridge
        if not bridge.start(timeout=30.0):
            error = RuntimeError("GM bridge 启动失败")
            startup_error = getattr(bridge, "_startup_error", None)
            if isinstance(startup_error, BaseException):
                preserve_connection_failure(error, startup_error)
            connection.failed(error)
            raise error

    def _close(self) -> None:
        if self.bridge:
            self.bridge.stop()
            self.bridge = None

    def _setup(self) -> None:
        """初始化执行状态和交易接口专属回调。"""
        self._cancel_rejections: set[tuple[str, str, str]] = set()
        self.just_started = False
        self.account_id = self.account_config.account_id if isinstance(self.account_config, GMAccountConfig) else None

    def connect(self, *, request=None) -> None:
        """初始化并建立GM连接."""
        account_config = self.account_config
        if not isinstance(account_config, GMAccountConfig):
            raise TypeError("账户需要 GMAccountConfig 类型的账户配置")

        self.connection.step("environment", "running")
        if account_config.connection_mode == "service":
            self.just_started = False
        else:
            terminal_path = account_config.terminal_path
            if terminal_path is None:
                raise RuntimeError("GM terminal 模式缺少终端目录")
            with self.connection.connecting():
                self.just_started = self._start_gm_desktop_if_not(terminal_path)

        self.connection.step("environment", "passed")
        self.connection.step("runtime", "running")
        self._open(account_config, self, self.connection)
        self.connection.step("runtime", "passed")
        self.connection.step("account_login", "passed")
        trace(self.account_id)

    def is_connected(self) -> bool:
        """只读取运行时和交易账户就绪状态，不登录、不订阅、不重建连接。"""
        bridge = self.bridge
        return bridge is not None and bridge.is_running() and bridge.is_ready()

    def select_equity(self, symbols: set[str] | None) -> bool:
        """只向本账户的策略线程提交估值订阅变更。"""
        from axile.brokers.gm.core.bridge_context import get_gm_strategy_runtime_context

        context = get_gm_strategy_runtime_context()
        if context is None or context.account_id != self.account_id:
            return False
        context.equity.select(symbols or set())
        return True

    def market_data_status(self) -> MarketDataStatus:
        """读取行情通道回调，不用交易账户状态推断行情。"""
        bridge = self.bridge
        if bridge is None or not bridge.is_running():
            return "uninitialized"
        status = bridge.get_stats().get("market_connected")
        if status is None:
            return "connecting"
        return "ready" if status else "disconnected"

    def connection_revision(self) -> int:
        """原生断线次数供宿主识别自动恢复，恢复后重新核对资产和挂单。"""
        bridge = self.bridge
        return bridge.get_stats().get("connection_revision", 0) if bridge is not None else 0

    def initialize_websocket(self, symbols: list[str] | None = None) -> None:
        """只在已经建立的掘金会话中增订行情。"""
        if self.bridge is None or not self.is_connected():
            raise ConnectionError("GM 交易连接尚未就绪，请先准备账户连接")
        if symbols:
            codes = [to_gm(symbol) for symbol in symbols if symbol]
            self.bridge.request_symbols(list(dict.fromkeys(codes)))

    def _request(self, operation: GMSdkOperation, *, timeout: float = 30.0, **kwargs: Any) -> Any:
        """统一通过当前执行器持有的 bridge 调用 GM SDK."""
        if self.account_config is None:
            raise RuntimeError("账户尚未初始化连接配置，无法调用 GM bridge")
        bridge = self.bridge
        if bridge is None or not (bridge.is_running() if operation in GM_MARKET_OPERATIONS else self.is_connected()):
            raise ConnectionError("GM 交易连接不可用，请通过账户连接入口恢复；本次请求未提交")
        # GM 对无效账户也可能返回空列表；空持仓/订单不能证明账户有效。
        if operation == "get_cash" and kwargs.get("account_id") in {None, self.account_id}:
            with self.connection.accessing():
                cash = bridge.call(operation, timeout=timeout, **kwargs)
                returned_account = cash.get("account_id") if isinstance(cash, dict) else None
                if not cash or returned_account not in {None, "", self.account_id}:
                    error = RuntimeError(
                        f"未获取到指定账户的有效资金信息，请检查账户 ID、登录状态和访问权限（账户 ID：{self.account_id}）"
                    )
                    # @summary 未取得目标账户资金，请核对登录状态和访问权限
                    trace(self.account_id, returned_account)
                    self.connection.failed(error)
                    raise error
                return cash
        return bridge.call(operation, timeout=timeout, **kwargs)

    def before_close(self) -> None:
        """停止回调客户端并清理资源."""
        self.on_connection("closed")
        # @trace GM 会话已停止
        trace()

    def get_account_assets(self) -> AccountAssets:
        """直接查询柜台持仓和资金。"""
        return self._assets(self._query_positions(), self._query_cash())

    def query_trades(self, symbol: str, order_id: str) -> list[Trade]:
        """按原生委托号查询成交。"""
        return [t for t in self.query_recent_trades(symbol) if t.order_id == order_id]

    def _query_cash(self):
        return _gm_cash_snapshot(self._request("get_cash", account_id=self.account_id, timeout=10.0))

    def _query_positions(self):
        return self._request("get_position", account_id=self.account_id, timeout=10.0)

    def _assets(self, raw_positions, cash):
        total_asset, available_cash, cash_balance = cash
        account_positions: list[Position] = []
        for pos in raw_positions:  # pyright: ignore[reportUnknownVariableType]
            pos_dict = cast("dict[str, Any]", pos)
            direction = PositionDirection.LONG if pos_dict.get("side", 1) == 1 else PositionDirection.SHORT

            native_symbol = str(pos_dict.get("symbol", ""))
            volume = float(pos_dict.get("volume", 0))
            value = float(pos_dict.get("market_value", 0))
            avg_price = native_number(pos_dict.get("vwap"))
            today_volume = native_number(pos_dict.get("volume_today"))
            frozen = native_number(pos_dict.get("order_frozen"))
            position_cost = native_number(pos_dict.get("cost"))
            trace(
                pos_dict.get("symbol"),
                volume,
                value,
                avg_price,
                today_volume,
                frozen,
                position_cost,
                pos_dict.get("vwap_diluted"),
                pos_dict.get("vwap_open"),
                pos_dict.get("fpnl"),
                pos_dict.get("fpnl_open"),
                pos_dict.get("fpnl_diluted"),
                pos_dict.get("order_frozen_today"),
                pos_dict.get("available"),
                pos_dict.get("available_today"),
                pos_dict.get("available_now"),
                pos_dict.get("price"),
                pos_dict.get("amount"),
                pos_dict.get("last_price"),
                pos_dict.get("last_volume"),
                pos_dict.get("credit_position_sellable_volume"),
                pos_dict.get("change_event_id"),
            )
            position = Position(
                symbol=gm_to_axile(native_symbol),
                volume=volume,
                available_volume=_gm_available_volume(pos_dict),
                market_value=value,
                last_price=value / volume if volume else None,
                direction=direction,
                avg_price=avg_price,
                today_volume=today_volume,
                frozen=frozen,
                position_cost=position_cost,
                volume_multiple=1.0,
                native_symbol=native_symbol,
            )
            account_positions.append(position)

        assets = AccountAssets.create(
            available_cash=available_cash,
            total_asset=total_asset,
            positions_data=account_positions,
            currency="CNY",
            broker_type="gm",
            cash_balance=cash_balance,
        )
        # @trace 已取得账户资金和持仓
        trace(self.account_id, available_cash, len(account_positions), assets.market_value)
        return assets

    def get_market_data(self, symbols: list[str]) -> dict[str, PriceData]:
        """获取市场数据."""
        gm_symbols = [to_gm(symbol) for symbol in symbols]

        market_data: dict[str, PriceData] = {}
        try:
            # @trace 向掘金查询实时行情
            trace(len(gm_symbols))
            current_ticks = self._request("current", symbols=gm_symbols, timeout=10.0)
            if not current_ticks:
                # @trace 实时行情数据为空或格式异常
                trace()
                return market_data

            for tick in current_ticks:
                tick_dict: dict[str, Any] = dict(tick)  # pyright: ignore
                try:
                    price_data = from_gm_current(tick_dict)
                    symbol = price_data.symbol
                    market_data[symbol] = self.quotes.merge_snapshot(price_data)
                    trace(symbol)

                except Exception:
                    trace(tick_dict.get("symbol"))
            trace(len(market_data))

        except Exception:
            # @trace 实时行情查询未完成
            trace()

        return market_data

    def _query_order_records(self, symbol: str | None = None, *, unfinished: bool = False) -> list[Order]:
        """按同一账户和合约范围读取全部或未完成委托。"""
        account_id = self.account_id
        if not account_id:
            return []
        rows = self._request(
            "get_unfinished_orders" if unfinished else "get_orders", account_id=account_id, timeout=10.0
        )
        orders = (from_gm_order(row) for row in rows if row.get("account_id") == account_id)
        return [order for order in orders if symbol is None or order.symbol == symbol]

    def query_recent_orders(self, symbol: str | None = None) -> list[Order]:
        """读取 GM 当前可查询的账户委托。"""
        return self._query_order_records(symbol)

    def query_recent_trades(self, symbol: str | None = None) -> list[Trade]:
        """读取 GM 当前可查询的账户成交。"""
        account_id = self.account_id
        if not account_id:
            return []
        rows = self._request("get_execution_reports", account_id=account_id, timeout=10.0)
        trades = (convert_gm_trade_to_trade_record(row) for row in rows if row.get("account_id") == account_id)
        return [trade for trade in trades if trade is not None and (symbol is None or trade.symbol == symbol)]

    def on_cancel_rejected(self, symbol: str, order_id: str, report_id: str, reason: str) -> None:
        """同一条柜台回报不能解锁后来显式重试的请求。"""
        key = (symbol, order_id, report_id)
        if key in self._cancel_rejections:
            return
        self.events.cancel_rejected(symbol, order_id, reason)
        self._cancel_rejections.add(key)

    def cancel_order(self, symbol: str, order_id: str, *, authorize=None) -> bool:
        """
        撤销指定订单.

        Parameters
        ----------
        symbol : str
            品种代码。
        order_id : str
            待撤销订单的 ID，对应 ``cl_ord_id``。

        Returns
        -------
        bool
            撤销请求提交成功时返回 ``True``，否则返回 ``False``。
        """
        if not self.account_id:
            # @trace 无法撤销订单：账户ID未设置
            trace()
            return False

        self._request(
            "order_cancel",
            authorize=authorize,
            timeout=10.0,
            wait_cancel_orders=[{"cl_ord_id": order_id, "account_id": self.account_id}],
        )
        trace(symbol, order_id)
        return True

    def connection_recovery_in_progress(self) -> bool:
        """策略桥仍在运行时由 SDK 恢复登录，避免宿主重复启动。"""
        bridge = self.bridge
        return bridge is not None and bridge.is_running() and not bridge.is_ready()

    def place_order(
        self,
        symbol: str,
        direction: OrderDirection,
        order_type: OrderType,
        volume: float,
        price: float = 0,
        *,
        authorize=None,
        **_kwargs: object,
    ) -> Order:
        """下单，返回统一订单模型."""
        if not is_positive_integer_volume(volume):
            raise ValueError("GM 委托数量必须为正整数")
        if order_type not in (OrderType.LIMIT, OrderType.MARKET):
            raise ValueError("不支持的委托类型")
        if order_type == OrderType.LIMIT and (not math.isfinite(price) or price <= 0):
            raise ValueError("限价委托需要有效的正数报价")
        if not self.account_id:
            raise ValueError("账户ID未初始化")

        side = OrderSide_Buy if direction == OrderDirection.BUY else OrderSide_Sell
        position_effect = PositionEffect_Open if direction == OrderDirection.BUY else PositionEffect_Close
        gm_order_type = OrderType_Limit if order_type == OrderType.LIMIT else OrderType_Market
        order_price = price if order_type == OrderType.LIMIT and price > 0 else 0
        gm_symbol = to_gm(symbol)
        # @trace 准备发送委托
        trace(symbol, volume, side, position_effect, gm_order_type, order_price)

        order_result = self._request(
            "order_volume",
            authorize=authorize,
            symbol=gm_symbol,
            volume=int(volume),
            side=side,
            order_type=gm_order_type,
            position_effect=position_effect,
            price=order_price,
            account=self.account_id,
            timeout=10.0,
        )

        result = order_result[0] if order_result else {}
        cl_ord_id = str(result.get("cl_ord_id") or "")
        if not cl_ord_id.strip():
            raise ValueError("下单结果缺少 cl_ord_id，无法构建临时订单")

        provisional_order = Order(
            order_id=cl_ord_id,
            exchange_order_id=str(result.get("order_id") or ""),
            client_order_id=cl_ord_id,
            offset="CLOSE" if direction == OrderDirection.SELL else "OPEN",
            symbol=symbol,
            direction=direction.value,
            order_type=order_type.value,
            volume=float(volume),
            price=order_price,
            status=OrderStatus.SUBMITTED,
            create_time="",
            update_time="",
            native_symbol=gm_symbol,
        )
        trace(provisional_order.order_id, symbol, provisional_order.status)
        return provisional_order

    def get_pending_orders(self, symbol: str | None = None) -> list[Order]:
        """获取未完成订单."""
        return self._query_order_records(symbol, unfinished=True)

    def securities(self, symbols: list[str]) -> list[dict]:
        """通过当前会话批量核对证券分类和最小价位。"""
        return self._request("security_info", symbols=[to_gm(s) for s in symbols], timeout=10.0)

    def get_tick_size(self, symbol: str) -> float | None:
        """只有唯一匹配的有效价位才能用于委托。"""
        rows = self.securities([symbol])
        if len(rows) != 1 or rows[0]["symbol"] != symbol:
            return None
        tick = rows[0]["price_tick"]
        return tick if tick > 0 else None

    def account_mark(self) -> str:
        """获取GM账户标识."""
        if self.account_id:
            return self.account_id
        if isinstance(self.account_config, GMAccountConfig):
            return self.account_config.account_id
        raise ValueError("账户配置未初始化")

    def _start_gm_desktop_if_not(self, base_dir: str) -> bool:
        """如果掘金桌面端未启动，则启动它."""
        gm_port = None
        try:
            base_path = Path(base_dir)
            # @trace 读取掘金终端配置
            trace()
            gm_port = gm_rpc_port(base_path)

            if wait_for_gm_port(gm_port, 0.1):
                # @trace 掘金桌面端已经启动
                trace()
                return False

            # @trace 启动掘金桌面端
            trace()
            launch_gm_terminal(base_path)

            if wait_for_gm_port(gm_port, 120):
                # @trace 掘金桌面端成功启动
                trace()
                return True
            else:
                error = ValueError("掘金终端等待超时")
                # @summary 掘金终端未在规定时间内监听端口，请检查启动情况
                trace(gm_port)
                self.connection.failed(error)
                raise error

        except Exception as e:
            # @trace 掘金终端初始化未完成
            trace(gm_port)
            self.connection.failed(e)
            raise

    def account_snapshot(self, refresh, execution):
        """在同一轮对账中读取成交、持仓和资金。"""
        if refresh:
            return self._assets([], self._query_cash()), ()
        fills = self.query_recent_trades()
        return self.get_account_assets(), fills

    def reconcile_terminal_order(self, symbol, order_id, **kwargs):
        """只采纳柜台返回的委托状态。"""
        return next((o for o in self.query_recent_orders(symbol) if o.order_id == order_id), None)

    def send_order(self, authorize, symbol, direction, order_type, volume, price, **kwargs):
        """在实际发送委托时确认授权。"""
        return self.place_order(
            symbol=symbol,
            direction=direction,
            order_type=order_type,
            volume=volume,
            price=price,
            authorize=authorize,
            **kwargs,
        )

    def send_cancel(self, symbol, order_id, authorize, event_id):
        """提交撤单并返回柜台受理结果。"""
        return self.cancel_order(symbol, order_id, authorize=authorize)
