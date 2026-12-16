"""
GM（掘金）交易执行器，全面使用回调模式.

基于 ``AbstractExecutor`` 架构实现统一下单、查询和回调注册能力，并接入单账户 bridge 运行时。

Examples
--------
>>> from axile.executor.gm import GMExecutor
>>> from axile.executor.models.unified_input import GMAccountConfig
>>> config = GMAccountConfig(
...     connection_mode="terminal",
...     account_id="your_account_id",
...     token="your_token",
...     terminal_path="C:/goldminer3",
... )
>>> executor = GMExecutor(config)
>>> executor.start_callback_monitoring()
>>> executor.stop()
"""

import math
import threading
from datetime import datetime
from pathlib import Path
from typing import Any, Literal, cast, override

from gm.api import (  # type: ignore
    OrderSide_Buy,
    OrderSide_Sell,
    OrderType_Limit,
    OrderType_Market,
    PositionEffect_Close,
    PositionEffect_Open,
)
from loguru import logger

from axile.channels.gm_sessions import SHANGHAI, check_gm_operation, gm_phase
from axile.channels.market_data import MarketDataStatus
from axile.common.gm_symbols import GM_SYMBOL_RESOLVER, normalize_gm_standard_input
from axile.common.trade_channel import TradeChannel
from axile.executor import replay as recording
from axile.executor.abstract_executor.base import AbstractExecutor
from axile.executor.account_orders import confirmed_fill
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.connection_state import connection_monitor, preserve_connection_failure
from axile.executor.constants.order_status import OrderStatus
from axile.executor.gm import replay
from axile.executor.gm.common import (
    convert_gm_order_to_unified,
    convert_gm_trade_to_trade_record,
    from_gm_current,
    from_gm_price,
)
from axile.executor.gm.connection import report_gm_failure
from axile.executor.gm.core.api_bridge import GM_MARKET_OPERATIONS, GMSdkOperation
from axile.executor.gm.core.bridge_context import get_gm_strategy_runtime_context
from axile.executor.gm.core.callback_dispatcher import GMCallbackDispatcher
from axile.executor.gm.core.strategy_bridge import GMStrategyBridge, replay_bridge_call
from axile.executor.gm_terminal import gm_rpc_port, launch_gm_terminal, wait_for_gm_port
from axile.executor.models.execution_result import TargetSizingDecision, TargetSizingStatus
from axile.executor.models.unified_account_assets import Position, PositionDirection, UnifiedAccountAssets
from axile.executor.models.unified_callback import (
    OrderUpdateCallback,
    PriceDataCallback,
    TradeRecordCallback,
    UnifiedCallbackClient,
)
from axile.executor.models.unified_input import AccountConfig, GMAccountConfig, UnifiedStandardInput
from axile.executor.models.unified_order import OrderDirection, OrderType, TradeRecord, UnifiedOrder
from axile.executor.models.unified_output import UnifiedStandardOutput
from axile.executor.models.unified_price import UnifiedPriceData
from axile.executor.order_cancellation import CancelNotAllowedError
from axile.executor.order_submission_context import get_order_submission_context, get_order_submission_validator
from axile.executor.order_terminal_audit import OrderTerminalAudit
from axile.executor.position_attributes import native_position_attributes

__all__ = [
    "GMExecutor",
    "convert_gm_order_to_unified",
    "convert_gm_trade_to_trade_record",
    "from_gm_price",
]


def _is_gm_ashare_symbol(symbol: str) -> bool:
    """判断是否为 Axile 统一格式的沪深北 A 股标的."""
    return symbol.endswith((".SH", ".SZ", ".BJ"))


def _gm_fill_side(trade: TradeRecord) -> tuple[bool, bool, float | None] | None:
    data = cast(dict[str, Any], trade.extra["raw_trade_data"])
    side = data.get("side")
    if side not in (OrderSide_Buy, OrderSide_Sell) or trade.trade_id.startswith("gm-fallback:"):
        return None
    opening = side == OrderSide_Buy
    if data.get("position_effect") not in (None, 0, PositionEffect_Open if opening else PositionEffect_Close):
        return None
    return True, opening, None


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


# ==================== GM 执行器 ====================


class GMExecutor(AbstractExecutor, UnifiedCallbackClient):
    """
    GM（掘金）交易执行器，全面使用回调模式.

    继承自 ``AbstractExecutor`` 并实现 ``UnifiedCallbackClient``，通过单账户 bridge
    接收订单状态、成交回报和可用的行情回调。

    Notes
    -----
    创建实例时会尝试启动单账户 bridge 回调。执行期订单跟踪不再回退到挂单轮询，
    GM 下单链路统一依赖回调事件收敛状态。
    """

    uses_account_ledger = True

    def __init__(self, account_config: GMAccountConfig, *, connect: bool = True) -> None:
        """初始化GM执行器."""
        self.account_id: str | None = None
        self.just_started = False

        # 回调组件
        self._callback_dispatcher = GMCallbackDispatcher()
        self._callback_dispatcher._replay_owner = self
        self._strategy_bridge: GMStrategyBridge | None = None
        self._callback_monitoring = False
        self._connection_lock = threading.RLock()

        # 保存配置用于启动回调
        self._gm_config: GMAccountConfig | None = None

        # 订阅的行情标的列表
        self._subscribe_symbols: list[str] = []

        super().__init__(TradeChannel("gm"))
        self._terminal_audit = OrderTerminalAudit(self.logger, TradeChannel("gm"))
        self.account_config = account_config
        self._gm_config = account_config
        self.account_id = account_config.account_id
        if connect:
            self._initialize_connection(account_config)
        self._register_execution_query_runtime_callback_observers()

    def _normalize_symbol(self, symbol: str) -> str:
        """将 GM 或 Tushare A 股代码统一为 Tushare 格式."""
        return GM_SYMBOL_RESOLVER.to_axile(GM_SYMBOL_RESOLVER.to_gm(symbol))

    def execute(
        self,
        standard_input: UnifiedStandardInput,
        cleanup: bool = True,
        retain_runtime: bool = False,
        notification_snapshot: dict[str, object] | None = None,
    ) -> UnifiedStandardOutput:
        """执行交易，并在所有退出路径清除本次阶段权限。"""
        try:
            return super().execute(standard_input, cleanup, retain_runtime, notification_snapshot)
        finally:
            self._gm_session = None

    def _normalize_standard_input(self, standard_input: UnifiedStandardInput) -> UnifiedStandardInput:
        """在 planning 前统一标准输入中的 A 股代码."""
        self._gm_session = standard_input.extra.get("audit", {}).get("gm_session")
        return normalize_gm_standard_input(standard_input)

    # ==================== 连接管理方法 ====================

    def _initialize_connection(self, account_config: AccountConfig) -> None:
        """初始化并建立GM连接."""
        if not isinstance(account_config, GMAccountConfig):
            raise TypeError("GMExecutor 需要 GMAccountConfig 类型的账户配置")

        self._gm_config = account_config
        self.account_id = account_config.account_id

        connection_monitor(self).step("environment", "running")
        if account_config.connection_mode == "service":
            self.just_started = False
        else:
            terminal_path = account_config.terminal_path
            if terminal_path is None:
                raise RuntimeError("GM terminal 模式缺少终端目录")
            with connection_monitor(self).connecting():
                self.just_started = self._start_gm_desktop_if_not(terminal_path)

        connection_monitor(self).step("environment", "passed")
        connection_monitor(self).step("runtime", "running")
        self._ensure_strategy_bridge()
        connection_monitor(self).step("runtime", "passed")
        connection_monitor(self).step("account_login", "passed")
        logger.success(f"账户 {self.account_id} GM runtime 初始化完成")

    def _verify_connection(self) -> bool:
        """只读取运行时和交易账户就绪状态，不登录、不订阅、不重建连接。"""
        bridge = self._strategy_bridge
        return bridge is not None and bridge.is_running() and bridge.is_ready()

    def market_data_status(self) -> MarketDataStatus:
        """读取行情通道回调，不用交易账户状态推断行情。"""
        bridge = getattr(self, "_strategy_bridge", None)
        if bridge is None or not bridge.is_running():
            return "uninitialized"
        status = bridge.get_stats().get("market_connected")
        if status is None:
            return "connecting"
        return "ready" if status else "disconnected"

    @property
    def connection_revision(self) -> int:
        """原生断线次数供宿主识别自动恢复，恢复后重新核对资产和挂单。"""
        bridge = self._strategy_bridge
        return bridge.get_stats().get("connection_revision", 0) if bridge is not None else 0

    def _check_trading_time(self) -> bool:
        """检查当前是否处于 A 股可报单窗且自然日开市。"""
        try:
            check_gm_operation(clock_now(tz=SHANGHAI), context=getattr(self, "_gm_session", None))
        except ValueError:
            return False
        return self._is_channel_calendar_open()

    # ==================== 回调模式方法 ====================

    def start_callback_monitoring(self, timeout: float = 30.0, subscribe_symbols: list[str] | None = None) -> bool:
        """
        启动回调监控.

        启动后台策略框架，开始接收订单和成交的实时推送。

        Parameters
        ----------
        timeout : float, default=30.0
            启动当前执行器 bridge 的超时时间，单位为秒。
        subscribe_symbols : list[str] | None, optional
            启动后需要订阅的标的列表。

        Returns
        -------
        bool
            启动成功时返回 ``True``，否则返回 ``False``。

        Notes
        -----
        行情订阅的实际推送覆盖以收到的数据为准；``get_market_data()`` 仍可主动查询快照。
        """
        try:
            self._ensure_strategy_bridge(timeout=timeout, subscribe_symbols=subscribe_symbols)
            logger.success("回调监控启动成功")
            return True
        except Exception as e:
            logger.opt(exception=e).error("回调监控启动失败: {}", e)
            return False

    def subscribe_price(self, symbols: list[str]) -> None:
        """
        订阅行情数据.

        在调用 start_callback_monitoring() 之前调用此方法，
        或者在 start_callback_monitoring() 时传入 subscribe_symbols 参数。

        Parameters
        ----------
        symbols : list[str]
            要订阅的标的列表，例如 ``["600000.SH", "000001.SZ"]``；
            同时兼容 GM 原生格式。

        Notes
        -----
        如果回调监控已经启动，会尝试通过当前 bridge 动态补订阅新增标的。
        """
        self._subscribe_symbols = [self._normalize_symbol(symbol) for symbol in self._subscribe_symbols]
        normalized_symbols = [self._normalize_symbol(symbol) for symbol in symbols if symbol]
        new_symbols = [symbol for symbol in normalized_symbols if symbol not in self._subscribe_symbols]
        self._subscribe_symbols = list(dict.fromkeys(self._subscribe_symbols + normalized_symbols))

        if new_symbols and self._strategy_bridge is not None and self._strategy_bridge.is_running():
            self._strategy_bridge.request_symbols([GM_SYMBOL_RESOLVER.to_gm(symbol) for symbol in new_symbols])
            logger.info(f"已动态更新行情订阅: {new_symbols}")
            return

        logger.info(f"已添加行情订阅: {normalized_symbols}")

    def stop_callback_monitoring(self) -> None:
        """停止回调监控."""
        recording.observe_receipt(
            recording.capture_receipt(self),
            "/connection",
            {"source": "gm.stop", "connected": False, "available": False, "synchronized": False},
        )
        if self._strategy_bridge:
            self._strategy_bridge.stop()
            self._strategy_bridge = None
        self._callback_monitoring = False
        logger.info("回调监控已停止")

    def initialize_websocket(self, symbols: list[str] | None = None) -> None:
        """
        初始化 WebSocket 连接.

        委托给 start_callback_monitoring 方法启动回调监控。

        Parameters
        ----------
        symbols : list[str] | None, optional
            需要订阅行情的标的列表。
        """
        if not self._verify_connection():
            raise ConnectionError("GM 交易连接尚未就绪，请先准备账户连接")
        self.start_callback_monitoring(subscribe_symbols=symbols)

    def _ensure_strategy_bridge(
        self,
        *,
        timeout: float = 30.0,
        subscribe_symbols: list[str] | None = None,
    ) -> GMStrategyBridge:
        """显式启动 bridge；账户宿主负责限制恢复频率与核对交易状态。"""
        with self._connection_lock:
            return self._start_strategy_bridge(timeout=timeout, subscribe_symbols=subscribe_symbols)

    def _start_strategy_bridge(self, *, timeout: float, subscribe_symbols: list[str] | None) -> GMStrategyBridge:
        """在连接锁内复用或启动一个 bridge。"""
        self._subscribe_symbols = [self._normalize_symbol(symbol) for symbol in self._subscribe_symbols]
        all_symbols = list(
            dict.fromkeys(
                self._subscribe_symbols
                + [self._normalize_symbol(symbol) for symbol in (subscribe_symbols or []) if symbol]
            )
        )
        gm_symbols = [GM_SYMBOL_RESOLVER.to_gm(symbol) for symbol in all_symbols]

        if self._strategy_bridge and self._strategy_bridge.is_running():
            if not self._strategy_bridge.is_ready():
                raise ConnectionError("GM 交易账户尚未就绪，请通过账户连接入口恢复")
            if all_symbols:
                self._strategy_bridge.request_symbols(gm_symbols)
            self._callback_monitoring = True
            return self._strategy_bridge

        if not self._gm_config:
            raise ValueError("账户配置未初始化")

        if self._strategy_bridge is not None:
            self._strategy_bridge.stop()

        if all_symbols:
            logger.info(f"将订阅以下标的的行情: {all_symbols}")

        bridge = GMStrategyBridge(
            token=self._gm_config.token,
            account_id=self._gm_config.account_id,
            callback_dispatcher=self._callback_dispatcher,
            serv_addr=self._gm_config.serv_addr,
            subscribe_symbols=gm_symbols,
        )
        bridge.connection_monitor = connection_monitor(self)
        bridge._replay_owner = self
        self._strategy_bridge = bridge
        if not bridge.start(timeout=timeout):
            error = RuntimeError("GM bridge 启动失败")
            startup_error = getattr(bridge, "_startup_error", None)
            if isinstance(startup_error, BaseException):
                preserve_connection_failure(error, startup_error)
            connection_monitor(self).failed(error)
            raise error
        self._strategy_bridge = bridge
        self._callback_monitoring = True
        return self._strategy_bridge

    def _call_bridge(self, operation: GMSdkOperation, *, timeout: float = 30.0, **kwargs: Any) -> Any:
        """固定原录制身份，观察正常 SDK 请求；不增发查询。"""
        if operation in {"get_orders", "get_unfinished_orders"} and kwargs.get("account_id") is None:
            kwargs["account_id"] = self.account_id
        action = operation in {"order_volume", "order_cancel"}
        receipt = recording.capture_command_receipt(self) if action else recording.capture_receipt(self)
        command_id = recording.current_command_id()
        token = self._begin_replay_query(operation, kwargs)
        try:
            with replay_bridge_call(self, receipt, command_id):
                result = self._call_bridge_impl(operation, timeout=timeout, **kwargs)
            try:
                self._observe_bridge_result(operation, result, receipt, token)
            except Exception:  # noqa: BLE001 - 旁路观察失败不得覆盖 SDK 返回值
                recording.observe_receipt(
                    receipt,
                    "/connection",
                    {"source": "gm.replay", "available": False, "reason": "normalization_failed"},
                )
            return result
        finally:
            recording.finish_query(self, token)

    def _begin_replay_query(self, operation: str, kwargs: dict[str, Any]) -> dict[str, object] | None:
        """单笔响应只证明该品种，集合查询才覆盖账户全范围。"""
        if operation in {"get_orders", "get_unfinished_orders"}:
            return recording.begin_query(self, [])
        if operation != "order_volume" or not recording.replay_enabled(self):
            return None
        try:
            symbol = GM_SYMBOL_RESOLVER.to_axile(kwargs["symbol"])
        except (KeyError, TypeError, ValueError):
            return None
        return recording.begin_query(self, [symbol])

    def _observe_bridge_result(
        self, operation: str, result: Any, receipt: recording.ReplayReceipt | None, token: dict[str, object] | None
    ) -> None:
        """在业务转换前交付源观察，查询凭据只证明真实请求起点。"""
        if receipt is None:
            return
        source = f"gm.{operation}"
        if operation in {"get_orders", "get_unfinished_orders"} and isinstance(result, list):
            replay.capture(
                self,
                "/order_set",
                lambda: replay.order_set(result, token=token, synchronized=self._verify_connection()),
                receipt=receipt,
            )
        elif operation == "get_position" and isinstance(result, list):
            replay.capture(
                self,
                "/account_observation",
                lambda: replay.account_observation(None, result, source=source),
                receipt=receipt,
            )
        elif operation == "get_cash":
            replay.capture(
                self,
                "/account_observation",
                lambda: replay.account_observation(result, None, source=source),
                receipt=receipt,
            )
        elif operation in {"current", "get_execution_reports", "order_volume"} and isinstance(result, list):
            self._observe_bridge_rows(operation, result, source, receipt, token)

    def _observe_bridge_rows(
        self,
        operation: str,
        rows: list[Any],
        source: str,
        receipt: recording.ReplayReceipt,
        token: dict[str, object] | None,
    ) -> None:
        """同一响应的各行沿用入口身份，不重新取样当前观察者。"""
        for row in rows:
            if operation == "current":
                symbol = row.get("symbol") if isinstance(row, dict) else getattr(row, "symbol", None)
                if symbol:
                    replay.capture(
                        self,
                        f"/quote/{GM_SYMBOL_RESOLVER.to_axile(symbol)}",
                        lambda: replay.quote(row, source=source),
                        receipt=receipt,
                    )
            elif operation == "get_execution_reports":
                replay.capture(self, "/trade", lambda: replay.trade(self, row, source=source), receipt=receipt)
            else:
                replay.capture(
                    self,
                    "/order",
                    lambda: {
                        **replay.order(row, source=source),
                        "query_basis": token.get("query_basis") if token else None,
                    },
                    receipt=receipt,
                )

    def replay_context_metadata(self) -> dict[str, str]:
        """连接方式不证明实盘或模拟，历史环境保留未知。"""
        return {"environment": "unknown"}

    def _call_bridge_impl(self, operation: GMSdkOperation, *, timeout: float = 30.0, **kwargs: Any) -> Any:
        """统一通过当前执行器持有的 bridge 调用 GM SDK."""
        if getattr(self, "_gm_config", None) is None:
            raise RuntimeError("GMExecutor 尚未初始化连接配置，无法调用 GM bridge")
        bridge = self._strategy_bridge
        if bridge is None or not (
            bridge.is_running() if operation in GM_MARKET_OPERATIONS else self._verify_connection()
        ):
            raise ConnectionError("GM 交易连接不可用，请通过账户连接入口恢复；本次请求未提交")
        # GM 对无效账户也可能返回空列表；空持仓/订单不能证明账户有效。
        if operation == "get_cash" and kwargs.get("account_id") in {None, self.account_id}:
            with connection_monitor(self).accessing():
                cash = bridge.call(operation, timeout=timeout, **kwargs)
                returned_account = cash.get("account_id") if isinstance(cash, dict) else None
                if not cash or returned_account not in {None, "", self.account_id}:
                    error = RuntimeError(
                        f"未获取到指定账户的有效资金信息，请检查账户 ID、登录状态和访问权限（账户 ID：{self.account_id}）"
                    )
                    report_gm_failure(
                        connection_monitor(self),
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

    # ==================== 实现 UnifiedCallbackClient 接口 ====================

    def register_order_callback(self, callback: OrderUpdateCallback) -> None:
        """注册订单更新回调函数."""
        self._callback_dispatcher.register_order_callback(callback)

    def register_trade_callback(self, callback: TradeRecordCallback) -> None:
        """注册成交记录回调函数."""
        self._callback_dispatcher.register_trade_callback(callback)

    def register_price_callback(self, callback: PriceDataCallback) -> None:
        """注册价格数据回调函数."""
        self._callback_dispatcher.register_price_callback(callback)

    def unregister_order_callback(self, callback: OrderUpdateCallback) -> None:
        """注销订单更新回调函数."""
        self._callback_dispatcher.unregister_order_callback(callback)

    def unregister_trade_callback(self, callback: TradeRecordCallback) -> None:
        """注销成交记录回调函数."""
        self._callback_dispatcher.unregister_trade_callback(callback)

    def unregister_price_callback(self, callback: PriceDataCallback) -> None:
        """注销价格数据回调函数."""
        self._callback_dispatcher.unregister_price_callback(callback)

    def is_monitoring(self) -> bool:
        """检查是否正在监控."""
        return self._callback_monitoring

    def stop(self) -> None:
        """停止回调客户端并清理资源."""
        connection_monitor(self).close()
        try:
            self.stop_callback_monitoring()
        finally:
            self._terminal_audit.close()
        self._callback_dispatcher.clear_all_callbacks()
        logger.info("执行器已停止")

    def get_callback_count(self) -> dict[str, int]:
        """获取当前注册的回调函数数量."""
        return self._callback_dispatcher.get_callback_count()

    def get_callback_stats(self) -> dict[str, int]:
        """获取回调统计信息."""
        stats = self._callback_dispatcher.get_stats()
        if self._strategy_bridge:
            bridge_stats = self._strategy_bridge.get_stats()
            stats.update(bridge_stats)
        return stats

    # ==================== 核心交易方法 ====================

    def estimate_equity(self, *, subscribed: bool = True) -> dict[str, object] | None:
        """只读取当前账户策略线程生成的展示估值。"""
        context = get_gm_strategy_runtime_context()
        if context is None or context.account_id != self.account_id:
            return None
        return context.equity.sample(subscribed, self.account_orders)

    def get_account_assets(self, *, positions: Literal["local", "broker"] = "broker") -> UnifiedAccountAssets:
        """获取账户资产，持仓与资金查询共用执行剩余时间。"""
        if not self.account_id:
            raise ValueError("账户ID未初始化")

        runtime = self.get_active_execution_runtime()

        def query_timeout() -> float:
            if runtime is None or (remaining := runtime.deadline_remaining_seconds()) is None:
                return 10.0
            if remaining <= 0:
                raise TimeoutError("GM 资产查询已到截止时间")
            return min(10.0, remaining)

        if positions == "local":
            revision = self.ledger.revision
            cash = self._call_bridge("get_cash", account_id=self.account_id, timeout=query_timeout())
            total, available, diagnostics = _gm_cash_snapshot(cash)
            assets = self.account_orders.refresh_cash(revision, total, available)
            assets.extra["gm_cash"] = diagnostics
            return assets

        if not self.account_orders.complete:
            watermark = self.account_orders.begin_sync()
            orders = self._query_order_records(timeout=query_timeout())
            self.account_orders.replace(orders, watermark, drop_missing=True)
        revision = self.ledger.revision
        fills = self._query_trade_records(timeout=query_timeout())
        logger.info(f"开始获取账户资产: account_id={self.account_id}")
        logger.info(f"准备查询持仓: account_id={self.account_id}")
        raw_positions = cast(
            "list[Any]",
            self._call_bridge("get_position", account_id=self.account_id, timeout=query_timeout()),
        )
        logger.info(f"持仓查询完成: account_id={self.account_id}, positions={len(raw_positions)}")
        logger.info(f"准备查询资金: account_id={self.account_id}")
        raw_cash = self._call_bridge("get_cash", account_id=self.account_id, timeout=query_timeout())
        logger.info(f"资金查询完成: account_id={self.account_id}, has_cash={bool(raw_cash)}")
        total_asset, available_cash, cash_diagnostics = _gm_cash_snapshot(raw_cash)

        unified_positions: list[Position] = []
        for pos in raw_positions:  # pyright: ignore[reportUnknownVariableType]
            pos_dict = cast("dict[str, Any]", pos)
            direction = PositionDirection.LONG if pos_dict.get("side", 1) == 1 else PositionDirection.SHORT

            position = Position(
                symbol=GM_SYMBOL_RESOLVER.to_axile(str(pos_dict.get("symbol", ""))),
                volume=float(pos_dict.get("volume", 0)),
                available_volume=_gm_available_volume(pos_dict),
                market_value=float(pos_dict.get("market_value", 0)),
                direction=direction,
                avg_price=0.0,
                extra={
                    "channel_type": TradeChannel("gm"),
                    "position_attributes": native_position_attributes(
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
                    ),
                    "gm_symbol": str(pos_dict.get("symbol", "")),
                    "raw_position_data": pos_dict,
                },
            )
            unified_positions.append(position)

        market_value = sum(cast(float, p.market_value) for p in unified_positions)

        logger.info(
            f"账户资产构建完成: account_id={self.account_id}, "
            f"available_cash={available_cash}, positions={len(unified_positions)}, market_value={market_value}"
        )

        assets = UnifiedAccountAssets(
            available_cash=available_cash,
            total_asset=total_asset,
            market_value=market_value,
            positions=unified_positions,
            currency="CNY",
            extra={
                "channel_type": TradeChannel("gm"),
                "total_asset_source": "gm.cash.nav",
                "gm_cash": cash_diagnostics,
            },
        )

        rows = [
            p.ledger_row(price=p.market_value / p.volume if p.market_value is not None else None, unit=1.0)
            for p in unified_positions
            if p.volume
        ]
        self.account_orders.observe_assets(
            assets,
            self.account_execution_id,
            revision=revision,
            rows=rows,
            confirmed=[confirmed_fill(t, _gm_fill_side(t)) for t in fills],
        )
        context = get_gm_strategy_runtime_context()
        if context is not None and context.account_id == self.account_id:
            context.equity.frame = None
        return assets

    def record_trade(self, trade: TradeRecord) -> bool:
        """股票买入记今仓，仍以柜台可卖量和原有卖出前检查为准。"""
        if trade.extra.get("account_id") != self.account_id:
            return False
        return self.account_orders.trade(trade, _gm_fill_side(trade), 1.0, t_plus_one=True)

    def market_data_error(self, quote, *, purpose="order", now=None):
        """竞价行情必须来自本交易日、本阶段，再检查公共时效和所需价格。"""
        if self.market_data_status() == "disconnected":
            return "掘金行情通道已断开"
        now = self.market_data_now() if now is None else now
        error = super().market_data_error(quote, purpose=purpose, now=now)
        if error or quote is None:
            return error
        current = datetime.fromtimestamp(now, SHANGHAI)
        quoted = datetime.fromtimestamp(quote.timestamp / 1000, SHANGHAI)
        if quoted.date() != current.date():
            return "行情不属于当前交易日"
        if gm_phase(current) in {"opening_cancelable", "opening_locked", "closing_auction"}:
            if gm_phase(quoted) != gm_phase(current):
                return "行情不属于当前竞价阶段"
        return None

    def get_market_data(self, symbols: list[str]) -> dict[str, UnifiedPriceData]:
        """获取市场数据."""
        normalized_symbols = [self._normalize_symbol(symbol) for symbol in symbols]
        gm_symbols = [GM_SYMBOL_RESOLVER.to_gm(symbol) for symbol in normalized_symbols]
        logger.info(f"开始获取以下标的的实时行情快照: {normalized_symbols}")

        market_data: dict[str, UnifiedPriceData] = {}
        try:
            logger.info(f"准备调用 current 获取行情快照, symbol_count={len(gm_symbols)}")
            current_ticks = self._call_bridge("current", symbols=gm_symbols, timeout=10.0)
            logger.info(
                f"current 调用完成, symbol_count={len(gm_symbols)}, tick_count={len(current_ticks) if current_ticks else 0}"
            )

            if not current_ticks:
                logger.warning("实时行情数据为空或格式异常")
                return market_data

            for tick in current_ticks:
                tick_dict: dict[str, Any] = dict(tick)  # pyright: ignore
                try:
                    unified_price = from_gm_current(tick_dict)
                    market_data[unified_price.symbol] = unified_price
                    logger.success(f"{unified_price.symbol} 的快照数据获取成功")

                except Exception as e_inner:
                    logger.exception(f"处理 {tick_dict.get('symbol', 'UNKNOWN')} 的快照数据时发生异常: {e_inner}")

        except Exception as e_outer:
            logger.exception(f"获取实时快照数据时发生异常: {e_outer}")

        return market_data

    def _query_unfinished_order_records(self, account_id: str | None = None) -> list[UnifiedOrder]:
        """获取账户级 unfinished-order 统一订单快照，不处理账户控制."""
        query_account_id = account_id or self.account_id
        if not query_account_id:
            return []
        return [
            convert_gm_order_to_unified(order)
            for order in cast(
                "list[dict[str, Any]]",
                self._call_bridge("get_unfinished_orders", account_id=self.account_id, timeout=10.0),
            )
            if order.get("account_id") == query_account_id
        ]

    def _query_trade_records(self, account_id: str | None = None, *, timeout: float = 10.0) -> list[TradeRecord]:
        """获取账户级 execution reports 统一成交快照，不处理账户控制."""
        query_account_id = account_id or self.account_id
        if not query_account_id:
            return []
        return [
            converted
            for trade in cast(
                "list[dict[str, Any]]",
                self._call_bridge("get_execution_reports", account_id=self.account_id, timeout=timeout),
            )
            if trade.get("account_id") == query_account_id
            and (converted := convert_gm_trade_to_trade_record(trade)) is not None
        ]

    def _query_order_records(self, account_id: str | None = None, *, timeout: float = 10.0) -> list[UnifiedOrder]:
        """获取账户级 all-orders 统一订单快照，不处理账户控制."""
        query_account_id = account_id or self.account_id
        if not query_account_id:
            return []
        return [
            convert_gm_order_to_unified(order)
            for order in cast(
                "list[dict[str, Any]]",
                self._call_bridge("get_orders", account_id=self.account_id, timeout=timeout),
            )
            if order.get("account_id") == query_account_id
        ]

    def _query_recent_orders_impl(self, symbol: str | None = None) -> list[UnifiedOrder]:
        """读取 GM 当前可查询的账户委托。"""
        return [order for order in self._query_order_records() if symbol is None or order.symbol == symbol]

    def _query_recent_trades_impl(self, symbol: str | None = None) -> list[TradeRecord]:
        """读取 GM 当前可查询的账户成交。"""
        return [trade for trade in self._query_trade_records() if symbol is None or trade.symbol == symbol]

    def _submit_cancel_request(
        self,
        *,
        wait_cancel_orders: list[dict[str, str]],
    ) -> None:
        """执行纯 GM 撤单请求，不处理账户控制."""
        check_gm_operation(clock_now(tz=SHANGHAI), cancel=True)
        self._call_bridge("order_cancel", wait_cancel_orders=wait_cancel_orders, timeout=10.0)

    def _cancel_order_impl(self, symbol: str, order_id: str) -> bool:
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
        symbol = self._normalize_symbol(symbol)
        if not self.account_id:
            logger.warning("无法撤销订单：账户ID未设置")
            return False

        try:
            self._submit_cancel_request(
                wait_cancel_orders=[{"cl_ord_id": order_id, "account_id": self.account_id}],
            )
            logger.info(f"撤销订单请求已提交: {symbol} 订单ID {order_id}")
            return True
        except CancelNotAllowedError:
            raise
        except Exception as e:
            logger.error(f"撤销订单失败: {symbol} 订单ID {order_id}, 错误: {e}")
            return False

    @override
    def _query_trades_impl(self, symbol: str, order_id: str) -> list[TradeRecord]:
        """获取指定订单的成交明细."""
        symbol = self._normalize_symbol(symbol)
        return [
            trade
            for trade in self._query_trade_records()
            if trade.symbol == symbol
            and order_id
            in {
                trade.order_id,
                str(trade.extra.get("cl_ord_id") or ""),
                str(trade.extra.get("exchange_order_id") or ""),
            }
        ]

    @override
    def _get_execution_pending_orders_snapshot_fetcher(self):
        """返回 Execution 内部共享的账户级 unfinished-orders snapshot."""
        return lambda: self._run_execution_shared_fetch(
            operation="query_order",
            shared_query_key=("pending_orders_snapshot",),
            query_scope="snapshot",
            fetcher=self._query_unfinished_order_records,
        )

    @override
    def _get_execution_trades_snapshot_fetcher(self):
        """返回 execution 内部共享的账户级成交原始快照 fetcher."""
        return lambda: self._run_execution_shared_fetch(
            operation="query_trades",
            shared_query_key=("trades_snapshot",),
            query_scope="snapshot",
            fetcher=self._fetch_trade_records_snapshot_for_execution,
        )

    def _fetch_trade_records_snapshot_for_execution(self) -> list[TradeRecord]:
        """将账户级 execution reports 转成统一成交快照，供 execution runtime 过滤复用."""
        return self._query_trade_records()

    def _register_execution_query_runtime_callback_observers(self) -> None:
        """注册 execution 共享查询失效观察者."""
        if getattr(self, "_execution_query_runtime_observers_registered", False):
            return
        bridge = self.get_execution_query_runtime_bridge()
        self._callback_dispatcher.register_order_observer(bridge.observe_order_update)
        self._callback_dispatcher.register_order_observer(self._audit_terminal_order)
        self._callback_dispatcher.register_trade_observer(bridge.observe_trade_record)
        self._callback_dispatcher.register_trade_observer(self.account_orders.activity.observe_trade)
        self._execution_query_runtime_observers_registered = True

    def _audit_terminal_order(self, order: UnifiedOrder) -> None:
        """仅接受当前 GM 账户已登记委托的真实终态。"""
        if self.account_id and order.extra.get("account_id") == self.account_id:
            self._terminal_audit.emit(order)

    @property
    def connection_recovery_in_progress(self) -> bool:
        """策略桥仍在运行时由 SDK 恢复登录，避免宿主重复启动。"""
        bridge = self._strategy_bridge
        return bridge is not None and bridge.is_running() and not bridge.is_ready()

    def _place_order_impl(
        self,
        symbol: str,
        direction: OrderDirection,
        order_type: OrderType,
        volume: float,
        price: float = 0,
        **_kwargs: object,
    ) -> UnifiedOrder:
        """下单，返回统一订单模型."""
        context = getattr(self, "_gm_session", None)
        check_gm_operation(clock_now(tz=SHANGHAI), limit=order_type == OrderType.LIMIT, context=context)
        if order_type == OrderType.LIMIT and (not math.isfinite(price) or price <= 0):
            raise ValueError("限价委托需要有效的正数报价")
        symbol = self._normalize_symbol(symbol)
        if not self.account_id:
            raise ValueError("账户ID未初始化")

        side = OrderSide_Buy if direction == OrderDirection.BUY else OrderSide_Sell
        position_effect = PositionEffect_Open if direction == OrderDirection.BUY else PositionEffect_Close
        gm_order_type = OrderType_Limit if order_type == OrderType.LIMIT else OrderType_Market
        order_price = price if order_type == OrderType.LIMIT and price > 0 else 0
        gm_volume = int(volume)
        if side == OrderSide_Sell and position_effect == PositionEffect_Close:
            self._ensure_gm_sell_close_supported(symbol=symbol, requested_volume=gm_volume)

        logger.info(
            f"准备下单: symbol={symbol}, volume={volume}, "
            f"side={'买开' if side == OrderSide_Buy else '卖平'}, order_type={order_type}, 价格={order_price}"
        )

        execution_runtime = self.get_active_execution_runtime()
        audit_context = get_order_submission_context()
        order_result = self._call_bridge(
            "order_volume",
            symbol=GM_SYMBOL_RESOLVER.to_gm(symbol),
            volume=gm_volume,
            side=side,
            order_type=gm_order_type,
            position_effect=position_effect,
            price=order_price,
            account=self.account_id,
            session=context,
            submission_validator=get_order_submission_validator(),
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
        order_id = provisional_order.order_id
        if self._terminal_audit.register(order_id, execution_runtime, audit_context, symbol=symbol):
            # GM 返回委托 ID 前可能已推送终态，先登记再读取回报留在账本中的快照。
            early_terminal = self.account_orders.terminal_order(symbol, order_id)
            if early_terminal is not None:
                self._audit_terminal_order(early_terminal)
        logger.info(
            f"委托已提交，返回临时订单视图: "
            f"order_id={provisional_order.order_id}, symbol={symbol}, status={provisional_order.status}"
        )
        return provisional_order

    def _ensure_gm_sell_close_supported(self, symbol: str, requested_volume: int) -> None:
        """校验 GM A 股卖平单不会越过当前可平多头数量."""
        if not self.account_id or requested_volume <= 0 or not _is_gm_ashare_symbol(symbol):
            return

        available_long_volume = self._get_available_long_volume(symbol)
        if available_long_volume + 1e-9 >= requested_volume:
            return

        raise ValueError(
            "GM A股账户不支持空仓卖平或超出可平数量: "
            f"symbol={symbol}, requested={requested_volume}, available={available_long_volume}"
        )

    def _get_available_long_volume(self, symbol: str) -> float:
        """获取指定标的当前可平的多头数量."""
        symbol = self._normalize_symbol(symbol)
        if not self.account_id:
            return 0.0

        positions = cast(
            "list[Any]",
            self._call_bridge("get_position", account_id=self.account_id, timeout=10.0),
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

    def reconcile_terminal_order(self, symbol: str, order_id: str) -> UnifiedOrder | None:
        """按完整订单身份核实实际终态，不以挂单列表缺失代替撤单回报。"""
        for order in self._query_order_records():
            if order.order_id == order_id and order.symbol == symbol and order.is_completed():
                self._audit_terminal_order(order)
                return order
        return None

    def _get_pending_orders_impl(self, symbol: str | None = None) -> list[UnifiedOrder]:
        """获取未完成订单."""
        if symbol is not None:
            symbol = self._normalize_symbol(symbol)
        return [order for order in self._query_unfinished_order_records() if symbol is None or order.symbol == symbol]

    @override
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

    def _cleanup(self) -> None:
        """清理资源."""
        self.stop_callback_monitoring()

    # ==================== 辅助方法 ====================

    @override
    def _get_account_mark(self) -> str:
        """获取GM账户标识."""
        if self.account_id:
            return self.account_id
        if isinstance(self.account_config, GMAccountConfig):
            return self.account_config.account_id
        raise ValueError("账户配置未初始化")

    def _get_operation_display(self, order: UnifiedOrder) -> str:
        """获取GM的操作类型显示."""
        position_effect = order.extra.get("position_effect", "")
        position_side = order.extra.get("position_side", "")

        if position_effect and position_side:
            if position_effect == "PositionEffect_Open":
                if position_side == "PositionSide_Long":
                    return "开多"
                else:
                    return "开空"
            elif position_effect == "PositionEffect_Close":
                if position_side == "PositionSide_Long":
                    return "平多"
                else:
                    return "平空"

        return "买入" if order.direction == OrderDirection.BUY else "卖出"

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
                    connection_monitor(self),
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
                connection_monitor(self),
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
    ) -> UnifiedOrder:
        """根据下单返回的 cl_ord_id 构建可追踪的临时订单视图."""
        if not result or "cl_ord_id" not in result[0]:
            raise ValueError("下单结果缺少 cl_ord_id，无法构建临时订单")

        cl_ord_id = str(result[0]["cl_ord_id"])
        provisional_order = UnifiedOrder.create(
            order_id=cl_ord_id,
            symbol=symbol,
            direction=direction.value,
            order_type=order_type.value,
            volume=float(volume),
            price=float(price),
            channel_type=TradeChannel("gm"),
            status=OrderStatus.SUBMITTED,
            raw_order_data={"submit_result": result},
        )
        provisional_order.extra.update(
            {
                "cl_ord_id": cl_ord_id,
                "exchange_order_id": None,
                "gm_symbol": GM_SYMBOL_RESOLVER.to_gm(symbol),
            }
        )
        return provisional_order

    # ==================== 重写父类方法 ====================

    def _calculate_generic_sizing(
        self,
        weight: float,
        price: float,
        account_assets: UnifiedAccountAssets,
        trade_rule: dict[str, Any],
        *,
        symbol: str | None = None,
    ) -> TargetSizingDecision:
        """按股票整手规则生成目标股数及换算证据."""
        total_asset = account_assets.total_asset
        mode = "quantity" if trade_rule.get("sizing_mode") == "quantity" else "weight"
        if mode == "weight" and total_asset < 0 and weight != 0:
            return TargetSizingDecision(
                symbol=symbol or "",
                status=TargetSizingStatus.UNAVAILABLE,
                reason_code="GM.SIZING.NEGATIVE_EQUITY",
                account_weight=weight,
                equity=total_asset,
                reference_price=price,
            )
        raw_lot_size = trade_rule.get("一手数量", 100)
        lot_size = float(raw_lot_size) if isinstance(raw_lot_size, int | float) else 100.0
        raw_quantity = weight if mode == "quantity" else total_asset * weight / price
        target_quantity = (
            math.trunc(raw_quantity / lot_size) if mode == "quantity" else math.floor(raw_quantity / lot_size)
        ) * lot_size
        reason_code = "COMMON.SIZING.EXACT"
        if raw_quantity != 0 and target_quantity == 0:
            reason_code = "COMMON.SIZING.BELOW_MIN_QUANTITY"
        elif abs(raw_quantity - target_quantity) > 1e-12:
            reason_code = "COMMON.SIZING.QUANTIZED"
        return TargetSizingDecision(
            symbol=symbol or "",
            sizing_mode=mode,
            account_weight=weight if mode == "weight" else 0.0,
            equity=total_asset,
            reference_price=price,
            unit_multiplier=1.0,
            unit_notional=price,
            target_notional=abs(total_asset * weight) if mode == "weight" else abs(raw_quantity * price),
            raw_quantity=raw_quantity,
            target_quantity=float(target_quantity),
            quantity_step=lot_size,
            min_quantity=lot_size,
            reason_code=reason_code,
        )

    def _get_default_trade_rules_for_empty(self, _symbols: list[str]) -> dict[str, Any]:
        """获取清仓时的默认交易规则."""
        return {}
