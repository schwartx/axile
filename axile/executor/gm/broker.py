"""
掘金 SDK 会话与执行回调。

通过单账户 bridge 调用 SDK。

Examples
--------
>>> from axile.executor.gm import create_executor
>>> from axile.executor.models.account_config import GMAccountConfig
>>> config = GMAccountConfig(
...     connection_mode="terminal",
...     account_id="your_account_id",
...     token="your_token",
...     terminal_path="C:/goldminer3",
... )
>>> executor = create_executor(config)
>>> executor.connect()
>>> executor.initialize_websocket()
>>> executor.close()
"""

from __future__ import annotations

import math
from functools import partial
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
from loguru import logger

from axile.channels.gm_sessions import check_gm_operation
from axile.channels.market_data import MarketDataStatus
from axile.common.china_stock import SHANGHAI
from axile.common.gm_symbols import GM_SYMBOL_RESOLVER
from axile.common.serialization import encode_fields
from axile.common.trading_calendar import is_trading_day
from axile.executor import replay as recording
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.broker import Broker
from axile.executor.connection_state import preserve_connection_failure
from axile.executor.constants.order_status import OrderStatus
from axile.executor.constants.trading import OrderDirection, OrderType, PositionDirection
from axile.executor.gm import replay
from axile.executor.gm.common import (
    convert_gm_trade_to_trade_record,
    from_gm_current,
    from_gm_order,
)
from axile.executor.gm.connection import report_gm_failure
from axile.executor.gm.core.api_bridge import GM_MARKET_OPERATIONS, GMApiBridge, GMSdkOperation
from axile.executor.gm.core.strategy_bridge import GMStrategyBridge
from axile.executor.gm_terminal import gm_rpc_port, launch_gm_terminal, wait_for_gm_port
from axile.executor.models.account_config import GMAccountConfig
from axile.executor.order_cancellation import CancelNotAllowedError
from axile.executor.position_attributes import native_number, native_position_attributes
from axile.server._native._trading import (
    AccountAssets,
    Order,
    Position,
    PriceData,
    Trade,
)


def _is_gm_ashare_symbol(symbol: str) -> bool:
    """判断是否为 Axile 统一格式的沪深北 A 股标的."""
    return symbol.endswith((".SH", ".SZ", ".BJ"))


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


def _gm_cash_snapshot(raw_cash: Any) -> tuple[float, float, dict[str, Any]]:
    """解析股票现金账户权益，仅保留必要的资金诊断字段。"""
    if raw_cash is None:
        raise ValueError("GM 资金快照缺失，无法读取 nav / available")
    try:
        cash = dict(raw_cash)
    except (TypeError, ValueError):
        raise ValueError("GM 资金快照格式非法，无法读取 nav / available") from None
    nav = _gm_cash_number(cash, "nav")
    available = _gm_cash_number(cash, "available")
    diagnostics: dict[str, Any] = {"nav": nav, "available": available}
    for field in ("order_frozen", "balance", "market_value"):
        try:
            diagnostics[field] = _gm_cash_number(cash, field)
        except ValueError:
            # 可选对账字段未知时不伪造零值，也不覆盖有效原生权益。
            diagnostics[field] = None
    for field in ("updated_at", "update_time"):
        if field in cash:
            diagnostics[field] = cash[field]
    return nav, available, diagnostics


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
        """初始化执行状态和渠道专属回调。"""
        self.just_started = False
        self.account_id = self.account_config.account_id if isinstance(self.account_config, GMAccountConfig) else None

    def _normalize_symbol(self, symbol: str) -> str:
        """将 GM 或 Tushare A 股代码统一为 Tushare 格式."""
        return GM_SYMBOL_RESOLVER.normalize(symbol)

    def connect(self) -> None:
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
        logger.success(f"账户 {self.account_id} GM runtime 初始化完成")

    def is_connected(self) -> bool:
        """只读取运行时和交易账户就绪状态，不登录、不订阅、不重建连接。"""
        bridge = self.bridge
        return bridge is not None and bridge.is_running() and bridge.is_ready()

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

    def check_trading_time(self, *, session=None) -> bool:
        """检查当前是否处于 A 股可报单窗且自然日开市。"""
        now = clock_now(tz=SHANGHAI)
        try:
            check_gm_operation(now, context=session)
        except ValueError:
            return False
        try:
            state = is_trading_day(now.date())
        except Exception as exc:  # noqa: BLE001 - GM 保留原有日历失败放行策略
            self.logger.warning("读取中国交易日历失败，继续放行: {}", exc)
            return True
        if state is None:
            self.logger.warning("{} 缺少有效交易日历，继续放行", now.date())
        return state is not False

    def initialize_websocket(self, symbols: list[str] | None = None) -> None:
        """只在已经建立的掘金会话中增订行情。"""
        if self.bridge is None or not self.is_connected():
            raise ConnectionError("GM 交易连接尚未就绪，请先准备账户连接")
        if symbols:
            codes = [GM_SYMBOL_RESOLVER.to_gm(self._normalize_symbol(symbol)) for symbol in symbols if symbol]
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
                    report_gm_failure(
                        self.connection,
                        error,
                        "账户访问异常",
                        "当前资金查询未取得目标账户的有效资金信息。",
                        facts={"目标账户": self.account_id, "返回账户": returned_account, "有效资金信息": "未取得"},
                        steps=("核对账户 ID、登录状态和当前服务的访问权限。",),
                    )
                    logger.error("{}", error)
                    raise error
                return cash
        return bridge.call(operation, timeout=timeout, **kwargs)

    def is_monitoring(self) -> bool:
        """检查是否正在监控."""
        bridge = self.bridge
        return bridge is not None and bridge.is_running()

    def before_close(self) -> None:
        """停止回调客户端并清理资源."""
        recording.observe_receipt(
            recording.capture_receipt(self),
            "/connection",
            {"source": "gm.stop", "connected": False, "available": False, "synchronized": False},
        )
        self.on_connection("closed")
        logger.info("GM 会话已停止")

    def get_account_assets(self) -> AccountAssets:
        """直接查询柜台持仓和资金。"""
        return self._assets(self._query_positions(10.0), self._query_cash(10.0))

    def query_trades(self, symbol: str, order_id: str) -> list[Trade]:
        """按原生委托号查询成交。"""
        return [t for t in self.query_recent_trades(symbol) if t.order_id == order_id]

    def _query_cash(self, timeout):
        return _gm_cash_snapshot(_call_bridge(self, "get_cash", account_id=self.account_id, timeout=timeout))

    def _query_positions(self, timeout):
        return _call_bridge(self, "get_position", account_id=self.account_id, timeout=timeout)

    def _assets(self, raw_positions, cash):
        total_asset, available_cash, cash_diagnostics = cash
        account_positions: list[Position] = []
        for pos in raw_positions:  # pyright: ignore[reportUnknownVariableType]
            pos_dict = cast("dict[str, Any]", pos)
            direction = PositionDirection.LONG if pos_dict.get("side", 1) == 1 else PositionDirection.SHORT

            attrs = native_position_attributes(
                pos_dict,
                {
                    "position_price": "vwap",
                    "diluted_price": "vwap_diluted",
                    "open_price": "vwap_open",
                    "float_profit": "fpnl",
                    "open_profit": "fpnl_open",
                    "diluted_profit": "fpnl_diluted",
                    "today_volume": "volume_today",
                    "frozen": "order_frozen",
                    "frozen_today": "order_frozen_today",
                    "available": "available",
                    "available_today": "available_today",
                    "available_now": "available_now",
                    "volume": "volume",
                    "market_value": "market_value",
                    "last_price": "price",
                    "position_cost": "cost",
                    "amount": "amount",
                    "last_trade_price": "last_price",
                    "last_trade_volume": "last_volume",
                    "change_reason": "change_reason",
                    "credit_sellable_volume": "credit_position_sellable_volume",
                },
                {"created_at": "created_at", "updated_at": "updated_at", "change_event_id": "change_event_id"},
            )
            volume = float(pos_dict.get("volume", 0))
            value = float(pos_dict.get("market_value", 0))
            position = Position(
                symbol=GM_SYMBOL_RESOLVER.to_axile(str(pos_dict.get("symbol", ""))),
                volume=volume,
                available_volume=_gm_available_volume(pos_dict),
                market_value=value,
                last_price=value / volume if volume else None,
                direction=direction,
                avg_price=native_number(attrs.get("position_price")),
                today_volume=native_number(attrs.get("today_volume")),
                frozen=native_number(attrs.get("frozen")),
                position_cost=native_number(attrs.get("position_cost")),
                volume_multiple=1.0,
                native_symbol=str(pos_dict.get("symbol", "")),
                raw=encode_fields({"position_attributes": attrs}),
            )
            account_positions.append(position)

        market_value = sum(cast(float, p.market_value) for p in account_positions)

        logger.info(
            f"账户资产构建完成: account_id={self.account_id}, "
            f"available_cash={available_cash}, positions={len(account_positions)}, market_value={market_value}"
        )

        assets = AccountAssets(
            available_cash=available_cash,
            total_asset=total_asset,
            market_value=market_value,
            positions=account_positions,
            currency="CNY",
            channel_type="gm",
            cash_balance=(cash_diagnostics["order_frozen"], cash_diagnostics["market_value"]),
            raw=encode_fields(cash_diagnostics),
        )
        return assets

    def get_market_data(self, symbols: list[str]) -> dict[str, PriceData]:
        """获取市场数据."""
        gm_symbols = [GM_SYMBOL_RESOLVER.to_gm(symbol) for symbol in symbols]
        logger.info(f"开始获取以下标的的实时行情快照: {symbols}")

        market_data: dict[str, PriceData] = {}
        try:
            logger.info(f"准备调用 current 获取行情快照, symbol_count={len(gm_symbols)}")
            current_ticks = _call_bridge(self, "current", symbols=gm_symbols, timeout=10.0)
            logger.info(
                f"current 调用完成, symbol_count={len(gm_symbols)}, tick_count={len(current_ticks) if current_ticks else 0}"
            )

            if not current_ticks:
                logger.warning("实时行情数据为空或格式异常")
                return market_data

            for tick in current_ticks:
                tick_dict: dict[str, Any] = dict(tick)  # pyright: ignore
                try:
                    price_data = from_gm_current(tick_dict)
                    market_data[price_data.symbol] = price_data
                    logger.success(f"{price_data.symbol} 的快照数据获取成功")

                except Exception as e_inner:
                    logger.exception(f"处理 {tick_dict.get('symbol', 'UNKNOWN')} 的快照数据时发生异常: {e_inner}")

        except Exception as e_outer:
            logger.exception(f"获取实时快照数据时发生异常: {e_outer}")

        return market_data

    def _query_unfinished_order_records(self, account_id: str | None = None, *, timeout=10.0) -> list[Order]:
        """获取账户级 unfinished-order 统一订单快照，不处理账户控制."""
        query_account_id = account_id or self.account_id
        if not query_account_id:
            return []
        return [
            from_gm_order(order)
            for order in cast(
                "list[dict[str, Any]]",
                _call_bridge(self, "get_unfinished_orders", account_id=self.account_id, timeout=timeout),
            )
            if order.get("account_id") == query_account_id
        ]

    def _query_trade_records(self, account_id: str | None = None, *, timeout: float = 10.0) -> list[Trade]:
        """获取账户级 execution reports 统一成交快照，不处理账户控制."""
        query_account_id = account_id or self.account_id
        if not query_account_id:
            return []
        return [
            converted
            for trade in cast(
                "list[dict[str, Any]]",
                _call_bridge(self, "get_execution_reports", account_id=self.account_id, timeout=timeout),
            )
            if trade.get("account_id") == query_account_id
            and (converted := convert_gm_trade_to_trade_record(trade)) is not None
        ]

    def _query_order_records(self, account_id: str | None = None, *, timeout: float = 10.0) -> list[Order]:
        """获取账户级 all-orders 统一订单快照，不处理账户控制."""
        query_account_id = account_id or self.account_id
        if not query_account_id:
            return []
        return [
            from_gm_order(order)
            for order in cast(
                "list[dict[str, Any]]",
                _call_bridge(self, "get_orders", account_id=self.account_id, timeout=timeout),
            )
            if order.get("account_id") == query_account_id
        ]

    def query_recent_orders(self, symbol: str | None = None) -> list[Order]:
        """读取 GM 当前可查询的账户委托。"""
        return [order for order in self._query_order_records() if symbol is None or order.symbol == symbol]

    def query_recent_trades(self, symbol: str | None = None) -> list[Trade]:
        """读取 GM 当前可查询的账户成交。"""
        return [trade for trade in self._query_trade_records() if symbol is None or trade.symbol == symbol]

    def _submit_cancel_request(
        self,
        *,
        wait_cancel_orders: list[dict[str, str]],
        timeout: float,
    ) -> None:
        """执行纯 GM 撤单请求，不处理账户控制."""
        check_gm_operation(clock_now(tz=SHANGHAI), cancel=True)
        _call_bridge(
            self,
            "order_cancel",
            wait_cancel_orders=wait_cancel_orders,
            timeout=timeout,
        )

    def cancel_order(self, symbol: str, order_id: str, *, timeout=10.0) -> bool:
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
            logger.warning("无法撤销订单：账户ID未设置")
            return False

        try:
            self._submit_cancel_request(
                timeout=timeout,
                wait_cancel_orders=[{"cl_ord_id": order_id, "account_id": self.account_id}],
            )
            logger.info(f"撤销订单请求已提交: {symbol} 订单ID {order_id}")
            return True
        except CancelNotAllowedError:
            raise
        except Exception as e:
            logger.error(f"撤销订单失败: {symbol} 订单ID {order_id}, 错误: {e}")
            return False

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
        **_kwargs: object,
    ) -> Order:
        """下单，返回统一订单模型."""
        context = cast(Any, _kwargs.get("session"))
        check_gm_operation(clock_now(tz=SHANGHAI), limit=order_type == OrderType.LIMIT, context=context)
        if order_type == OrderType.LIMIT and (not math.isfinite(price) or price <= 0):
            raise ValueError("限价委托需要有效的正数报价")
        if not self.account_id:
            raise ValueError("账户ID未初始化")

        side = OrderSide_Buy if direction == OrderDirection.BUY else OrderSide_Sell
        position_effect = PositionEffect_Open if direction == OrderDirection.BUY else PositionEffect_Close
        gm_order_type = OrderType_Limit if order_type == OrderType.LIMIT else OrderType_Market
        order_price = price if order_type == OrderType.LIMIT and price > 0 else 0
        gm_volume = int(volume)
        logger.info(
            f"准备下单: symbol={symbol}, volume={volume}, "
            f"side={'买开' if side == OrderSide_Buy else '卖平'}, order_type={order_type}, 价格={order_price}"
        )

        order_result = _call_bridge(
            self,
            "order_volume",
            symbol=GM_SYMBOL_RESOLVER.to_gm(symbol),
            volume=gm_volume,
            side=side,
            order_type=gm_order_type,
            position_effect=position_effect,
            price=order_price,
            account=self.account_id,
            session=context,
            timeout=10.0,
        )

        provisional_order = self._build_provisional_order_from_submit_result(
            result=order_result,
            symbol=symbol,
            direction=direction,
            order_type=order_type,
            volume=volume,
            price=order_price,
        )
        logger.info(
            f"委托已提交，返回临时订单视图: "
            f"order_id={provisional_order.order_id}, symbol={symbol}, status={provisional_order.status}"
        )
        return provisional_order

    def _get_available_long_volume(self, symbol: str) -> float:
        """获取指定标的当前可平的多头数量."""
        if not self.account_id:
            return 0.0

        positions = cast(
            "list[Any]",
            self._query_positions(10.0),
        )
        if not positions:
            return 0.0
        available_long_volume = 0.0
        for pos in positions:  # pyright: ignore[reportUnknownVariableType]
            pos_dict = cast("dict[str, Any]", pos)
            if GM_SYMBOL_RESOLVER.to_axile(str(pos_dict.get("symbol", ""))) != symbol:
                continue
            if int(pos_dict.get("side", 1)) != 1:
                continue
            available_long_volume += _gm_available_volume(pos_dict)
        return available_long_volume

    def get_pending_orders(self, symbol: str | None = None, *, timeout=10.0) -> list[Order]:
        """获取未完成订单."""
        return [
            order
            for order in self._query_unfinished_order_records(timeout=timeout)
            if symbol is None or order.symbol == symbol
        ]

    def get_tick_size(self, symbol: str) -> float | None:
        """获取品种的最小价格变动单位."""
        try:
            symbol = self._normalize_symbol(symbol)
            code_parts = symbol.split(".")
            code = code_parts[0] if code_parts else symbol

            is_stock_market = any(suffix in symbol.upper() for suffix in [".SH", ".SZ", ".SHSE", ".SZSE"])

            if is_stock_market:
                if code.startswith(("5", "12")) or (symbol.endswith(".SZ") and code.startswith(("158", "159"))):
                    return 0.001
                return 0.01

            return None

        except Exception as e:
            self.logger.warning(f"获取 {symbol} tick_size 失败: {e}")
            return None

    def account_mark(self) -> str:
        """获取GM账户标识."""
        if self.account_id:
            return self.account_id
        if isinstance(self.account_config, GMAccountConfig):
            return self.account_config.account_id
        raise ValueError("账户配置未初始化")

    def _start_gm_desktop_if_not(self, base_dir: str) -> bool:
        """如果掘金桌面端未启动，则启动它."""
        phase = "读取终端端口配置"
        gm_port = None
        try:
            base_path = Path(base_dir)
            gm_port = gm_rpc_port(base_path)

            if wait_for_gm_port(gm_port, 0.1):
                logger.success("掘金桌面端已经启动!")
                return False

            logger.info("启动掘金桌面端..")
            phase = "启动终端进程"
            launch_gm_terminal(base_path)

            phase = "等待终端端口监听"
            if wait_for_gm_port(gm_port, 120):
                logger.success("掘金桌面端成功启动!")
                return True
            else:
                error = ValueError("掘金终端等待超时")
                report_gm_failure(
                    self.connection,
                    error,
                    "终端启动超时",
                    "终端启动后，未在等待期限内观察到端口监听。",
                    facts={"运行模式": "terminal", "失败阶段": phase, "端口": gm_port},
                    facts_title="终端启动阶段",
                    steps_title="启动检查",
                    steps=("检查掘金终端是否完成启动。", "检查终端端口配置及端口占用情况。"),
                )
                raise error

        except Exception as e:
            report_gm_failure(
                self.connection,
                e,
                "终端启动失败",
                "本机终端初始化过程失败，尚未确认交易账户已登录。",
                facts={"运行模式": "terminal", "失败阶段": phase, "终端目录": base_dir, "端口": gm_port},
                facts_title="终端启动阶段",
                steps_title="启动检查",
                steps=("检查终端目录、gmserv.json 端口配置和终端程序。", "确认本机允许启动终端并监听配置端口。"),
            )
            logger.exception(f"启动掘金终端失败: {e}")
            raise

    def _build_provisional_order_from_submit_result(
        self,
        *,
        result: list[dict[str, Any]],
        symbol: str,
        direction: OrderDirection,
        order_type: OrderType,
        volume: float,
        price: float,
    ) -> Order:
        """根据下单返回的 cl_ord_id 构建可追踪的临时订单视图."""
        if not result or "cl_ord_id" not in result[0]:
            raise ValueError("下单结果缺少 cl_ord_id，无法构建临时订单")

        cl_ord_id = str(result[0]["cl_ord_id"])
        provisional_order = Order(
            order_id=cl_ord_id,
            exchange_order_id=str(result[0].get("order_id") or ""),
            client_order_id=cl_ord_id,
            offset="CLOSE" if direction == OrderDirection.SELL else "OPEN",
            symbol=symbol,
            direction=direction.value,
            order_type=order_type.value,
            volume=float(volume),
            price=float(price),
            status=OrderStatus.SUBMITTED,
            create_time="",
            update_time="",
            native_symbol=GM_SYMBOL_RESOLVER.to_gm(symbol),
        )
        return provisional_order


def _invoke_command(broker, operation, arguments, receipt, command_id):
    """在 SDK 线程实际消费请求时才确认发送和录制回执。"""
    observe = partial(replay.observe_command, broker, operation, arguments, receipt, command_id)
    try:
        observe("native_request")
        send = GMApiBridge.prepare_request(operation, **arguments)
        result = send()
    except Exception as exc:
        observe("native_error", error_type=type(exc).__name__)
        raise
    observe("native_return", result=result)
    return result


def _call_bridge(broker, operation: GMSdkOperation, *, timeout: float = 30.0, **kwargs: Any) -> Any:
    """固定原录制身份，观察正常 SDK 请求；不增发查询。"""
    if operation in {"get_orders", "get_unfinished_orders"} and kwargs.get("account_id") is None:
        kwargs["account_id"] = broker.account_id
    action = operation in {"order_volume", "order_cancel"}
    receipt = recording.capture_command_receipt(broker) if action else recording.capture_receipt(broker)
    command_id = recording.current_command_id()
    token = recording.begin_query(broker, []) if operation in {"get_orders", "get_unfinished_orders"} else None
    try:
        if action:
            arguments = kwargs.copy()

            kwargs["invoke"] = partial(_invoke_command, broker, operation, arguments, receipt, command_id)
        result = broker._request(operation, timeout=timeout, **kwargs)
        try:
            replay.observe_bridge_result(broker, operation, result, receipt, token)
        except Exception:  # noqa: BLE001 - 旁路观察失败不得覆盖 SDK 返回值
            recording.observe_receipt(
                receipt,
                "/connection",
                {"source": "gm.replay", "available": False, "reason": "normalization_failed"},
            )
        return result
    finally:
        recording.finish_query(broker, token)
