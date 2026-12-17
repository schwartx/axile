"""实盘渠道契约和与回放共用的执行能力。"""

from __future__ import annotations

import math
import os
from abc import ABC, abstractmethod
from collections.abc import Callable, Mapping
from datetime import date, datetime
from typing import TYPE_CHECKING, Any, Literal, cast

from loguru import logger

from axile.channels import get_channel
from axile.common.order_param_model import OrderParamModel
from axile.common.serialization import parse_input
from axile.common.trade_channel import TradeChannel
from axile.executor.abstract_executor.support import _coerce_object_dict, _coerce_trade_rules
from axile.executor.account_orders import LedgerAdapter
from axile.executor.algorithms.utils import clock_now
from axile.executor.algorithms.utils.clock import get_default_clock
from axile.executor.audit import ExecutionAuditSink, audit_account_id
from axile.executor.callbacks import OrderUpdateCallback, PriceDataCallback, TradeCallback
from axile.executor.connection_state import connection_monitor
from axile.executor.constants.trading import OrderDirection, OrderType
from axile.executor.execution_runtime import ExecutionRuntime, ExecutionRuntimeBindings
from axile.executor.feishu_notifications import (
    FeishuNotificationSource,
    build_execution_notification_context,
    enqueue_execute_results_to_feishu,
)
from axile.executor.futures_close_policy import FuturesClosePolicy
from axile.executor.market_data_validation import (
    DEFAULT_QUOTE_MAX_AGE_SECONDS,
    QUOTE_FUTURE_TOLERANCE_SECONDS,
    MarketDataPurpose,
    MarketDataUnavailableError,
    market_data_error,
)
from axile.executor.models.account_config import AccountConfig
from axile.executor.models.cash_flow import ChannelCashFlow, IncomeEntry
from axile.executor.models.execution_result import (
    AlgorithmResult,
    ExecutionStatus,
    TargetSizingDecision,
    TargetSizingStatus,
)
from axile.executor.models.value_conversion import PriceValueConversion
from axile.executor.order_cancellation import CancelNotAllowedError
from axile.executor.order_input_validation import normalize_order_enums
from axile.executor.order_submission_context import (
    get_order_submission_context,
    get_order_submission_validator,
    order_submission_context,
)
from axile.executor.pricing import Pricing
from axile.executor.quota import Quota, dispatch, scoped_session
from axile.executor.replay_actions import replay_operation
from axile.executor.request import DEFAULT_EXECUTION_TIMEOUT_SECONDS, as_timeout_int
from axile.executor.session_closed import COMMON_SESSION_CLOSED, SESSION_CLOSED_MESSAGE
from axile.executor.termination import ExecutionTerminated, ExecutionTerminationController
from axile.server._native._trading import AccountAssets, Order, PriceData, StandardInput, StandardOutput, Trade

if TYPE_CHECKING:
    from loguru import Logger

    from axile.executor.execution_engine import ExecutionEngine
    from axile.executor.trading_calendar import TradingCalendar
    from axile.server._native._trading import AccountLedger

type ObjectDict = dict[str, object]
type AuditContext = ObjectDict
type OrderAuditMetadata = ObjectDict
type TargetVolumeValue = int | float
type TargetVolumes = dict[str, TargetVolumeValue]

# 清仓可能串行处理多个品种，预留比调仓更长的执行时间。
DEFAULT_CLEAR_TIMEOUT = 10 * DEFAULT_EXECUTION_TIMEOUT_SECONDS


def _available_cpu_count() -> int:
    """返回当前进程可用的 CPU 数，并兼容不支持 affinity 的平台."""
    try:
        affinity = os.sched_getaffinity(0)
    except (AttributeError, OSError):
        affinity = None
    if affinity:
        return len(affinity)
    return max(1, os.cpu_count() or 1)


def _system_max_parallel_symbol_workers() -> int:
    """根据执行环境推导单次调度的 symbol worker 保护上限."""
    return min(32, max(8, _available_cpu_count() * 4))


class Executor:
    """实盘与仿真共享的运行时和订单操作。"""

    account_orders: LedgerAdapter
    channel_type: TradeChannel
    logger: Logger
    account_config: AccountConfig | None
    _runtime_bindings: ExecutionRuntimeBindings
    _active_execution_runtime: ExecutionRuntime | None
    _trading_calendar: TradingCalendar | None
    _channel_calendar_id: str | None

    # 回放只提供实际调用的渠道方法，实盘完整契约由 AbstractExecutor 强制。
    if TYPE_CHECKING:

        def _initialize_connection(self, account_config: AccountConfig) -> None: ...
        def _verify_connection(self) -> bool: ...
        def _check_trading_time(self) -> bool: ...
        def get_account_assets(self, *, positions: Literal["local", "broker"] = "broker") -> AccountAssets:
            """读取账户资产。"""
            ...

        def get_market_data(self, symbols: list[str]) -> dict[str, PriceData]:
            """获取市场行情。"""
            ...

        def _cleanup(self) -> None: ...
        def register_order_callback(self, callback: OrderUpdateCallback) -> None:
            """注册委托回调。"""
            ...

        def register_price_callback(self, callback: PriceDataCallback) -> None:
            """注册行情回调。"""
            ...

        def unregister_order_callback(self, callback: OrderUpdateCallback) -> None:
            """解除委托回调。"""
            ...

        def unregister_price_callback(self, callback: PriceDataCallback) -> None:
            """解除行情回调。"""
            ...

        def _place_order_impl(
            self,
            symbol: str,
            direction: OrderDirection,
            order_type: OrderType,
            volume: float,
            price: float = 0,
            **kwargs: object,
        ) -> Order: ...
        def _get_pending_orders_impl(self, symbol: str | None = None) -> list[Order]: ...
        def _query_trades_impl(self, symbol: str, order_id: str) -> list[Trade]: ...
        def _cancel_order_impl(self, symbol: str, order_id: str) -> bool: ...

    def __init__(self, channel_type: TradeChannel, account_config: AccountConfig | None = None) -> None:
        """初始化执行器宿主与 runtime 容器。"""
        self.channel_type = channel_type
        self.logger = logger
        self.account_config = account_config

        def wake_execution() -> None:
            runtime = self.get_active_execution_runtime()
            if runtime is not None:
                runtime.wake_event.set()

        self.account_orders = LedgerAdapter(wake_execution)
        self._runtime_bindings = ExecutionRuntimeBindings()
        self._active_execution_runtime = None
        self._trading_calendar = None
        self._channel_calendar_id = None
        connection_monitor(self)
        if account_config is not None:
            self._initialize_connection(account_config)

    def trading_disconnected(self, reason: str) -> None:
        """唤醒全部执行线程，并废弃此交易连接上的账本。"""
        runtime = self.get_active_execution_runtime()
        if runtime is not None:
            runtime.disconnect(reason)
        self.account_orders.disconnect(reason)

    @property
    def account_execution_id(self) -> str | None:
        """资金链、预执行和规划共用的执行编号。"""
        value = self.audit_context.get("execution_id")
        return str(value) if value else None

    def set_trading_calendar(self, calendar: TradingCalendar | None) -> None:
        """绑定执行器使用的轻量交易日历。"""
        self._trading_calendar = calendar

    def set_channel_calendar(self, calendar_id: str | None) -> None:
        """绑定当前渠道声明的共享交易日历。"""
        self._channel_calendar_id = calendar_id

    def _is_channel_calendar_open(self, day: date | None = None) -> bool:
        """查询渠道日历；未覆盖或读取失败时沿用旧版 fail-open。"""
        calendar_id = cast("str | None", getattr(self, "_channel_calendar_id", None))
        if calendar_id is None:
            return True
        current = day or clock_now().date()
        calendar = cast("TradingCalendar | None", getattr(self, "_trading_calendar", None))
        if calendar is not None:
            try:
                is_open = calendar.is_open(calendar_id, current)
                if is_open is not None:
                    return is_open
                self.logger.warning("{} {} 缺少有效交易日历，继续放行", calendar_id, current)
            except Exception as exc:  # noqa: BLE001 - 日历故障沿用兼容口径放行
                self.logger.warning("读取 {} {} 交易日历失败，继续放行: {}", calendar_id, current, exc)
        else:
            self.logger.warning("未绑定本地交易日历，{} {} 继续放行", calendar_id, current)
        return True

    def _reset_execution_state(self, standard_input: StandardInput) -> None:
        """在每次新的执行开始前重置 active runtime。"""
        runtime = self.prepare_execution_runtime()
        runtime.reset_for_execute(execution_timeout=self._resolve_execution_deadline_seconds(standard_input))

    def _resolve_execution_deadline_seconds(self, standard_input: StandardInput) -> int:
        """
        解析本次执行的总超时秒数。

        Parameters
        ----------
        standard_input : StandardInput
            本次执行的统一输入。

        Returns
        -------
        int
            总超时秒数；``<= 0`` 表示本次执行不启用 deadline。

        Notes
        -----
        单独抽成钩子是为了让不按真实墙钟走的执行器（如仿真执行器，其时钟会在等待时
        直接推进仿真时间）能整体关闭 deadline，而不必要求每个调用方都记得传 ``0``。
        """
        return standard_input.execution_timeout

    def _ensure_runtime_host(self) -> None:
        """为绕过 `__init__` 的轻量实例补齐 runtime 宿主字段。"""
        # 测试和某些轻量构造路径会绕过标准初始化，这里只补最小运行时骨架。
        if "_runtime_bindings" not in self.__dict__:
            self._runtime_bindings = ExecutionRuntimeBindings()
        if "_active_execution_runtime" not in self.__dict__:
            self._active_execution_runtime = None

    def _ensure_connection(self) -> None:
        """确保连接有效，连接断开时抛出异常。"""
        if not self._verify_connection():
            raise ConnectionError(f"{str(self.channel_type)} 连接无效，请检查网络和账户配置")

    def get_active_execution_runtime(self) -> ExecutionRuntime | None:
        """仅读取当前 active execution runtime，不触发创建。"""
        self._ensure_runtime_host()
        return self._active_execution_runtime

    def require_execution_runtime(self) -> ExecutionRuntime:
        """获取当前 execution runtime；不存在时显式创建。"""
        runtime = self.get_active_execution_runtime()
        if runtime is None:
            # binding 先挂在宿主上，真正需要 runtime 时再实例化，避免只读路径平白制造状态。
            runtime = ExecutionRuntime(owner=self, bindings=self._runtime_bindings)
            self._active_execution_runtime = runtime
        return runtime

    @property
    def start_time(self) -> datetime | None:
        """返回当前 execution runtime 的开始时间。"""
        runtime = self.get_active_execution_runtime()
        if runtime is not None:
            return runtime.start_time
        return None

    @start_time.setter
    def start_time(self, value: datetime | None) -> None:
        runtime = self.require_execution_runtime()
        runtime.start_time = value or clock_now()

    def prepare_execution_runtime(self) -> ExecutionRuntime:
        """创建或复用当前 execution runtime。"""
        return self.require_execution_runtime()

    def clear_execution_runtime(self) -> None:
        """释放请求绑定。组合计算、准备和交易请求共用同一轮账本。"""
        self._ensure_runtime_host()
        self._active_execution_runtime = None

    def get_control_session(self) -> Quota | None:
        """局部调用上下文优先于当前执行会话。"""
        local = scoped_session(self)
        if local is not None:
            return local
        self._ensure_runtime_host()
        return self._runtime_bindings.control_session

    def set_control_session(self, guard: Quota | None) -> None:
        """绑定本次执行的额度会话。"""
        if guard is not None:
            guard.bind(self.account_orders)
            guard.set_termination_checkpoint(self.handle_termination_checkpoint)
        self._ensure_runtime_host()
        self._runtime_bindings.control_session = guard

    def set_termination_controller(self, controller: ExecutionTerminationController | None) -> None:
        """设置本次执行的协作式终止控制器。"""
        self._ensure_runtime_host()
        self._runtime_bindings.termination_controller = controller

    def is_termination_requested(self) -> bool:
        """判断当前 execution 是否已收到 terminate 请求。"""
        runtime = self.get_active_execution_runtime()
        if runtime is not None:
            # 执行态优先读 runtime，保证看到的是当前请求内最新的 terminate 视图。
            return runtime.is_termination_requested()
        controller = self._runtime_bindings.termination_controller
        if controller is None:
            return False
        # 还没建 runtime 时，binding 上的 controller 负责支撑预执行阶段的 terminate 判定。
        return controller.is_requested()

    def get_termination_mode(self) -> str | None:
        """读取当前 terminate 模式。"""
        runtime = self.get_active_execution_runtime()
        if runtime is not None:
            return runtime.get_termination_mode()
        controller = self._runtime_bindings.termination_controller
        if controller is None:
            return None
        return controller.mode()

    @property
    def audit_context(self) -> AuditContext:
        """返回当前 self 持有的审计上下文。"""
        runtime = self.get_active_execution_runtime()
        if runtime is not None:
            return runtime.audit_context
        return self._runtime_bindings.audit_context

    @audit_context.setter
    def audit_context(self, value: Mapping[str, object]) -> None:
        self.set_audit_context({str(key): item for key, item in value.items()})

    def set_audit_context(self, context: AuditContext) -> None:
        """设置本次执行的审计上下文。"""
        self._ensure_runtime_host()
        self._runtime_bindings.audit_context = dict(context)

    def set_audit_sink(self, sink: ExecutionAuditSink | None) -> None:
        """设置本次执行使用的审计输出 sink。"""
        self._ensure_runtime_host()
        self._runtime_bindings.audit_sink = sink

    def set_progress_observer(self, observer: Callable[[str], None] | None) -> None:
        """绑定本次执行的内存进度观察者，传入 None 解除绑定。"""
        self._ensure_runtime_host()
        self._runtime_bindings.progress_observer = observer

    def next_audit_seq(self) -> int:
        """获取本次执行内单调递增的审计序号。"""
        return self.require_execution_runtime().next_audit_seq()

    def register_order_audit_metadata(self, order_id: str, metadata: OrderAuditMetadata) -> None:
        """为订单注册审计关联元数据。"""
        self.account_orders.remember_metadata(order_id, metadata)

    def emit_audit_event(
        self,
        *,
        event_type: object,
        status: object,
        reason_family: object,
        reason_code: str,
        symbol: str | None = None,
        intent_id: str | None = None,
        order_id: str | None = None,
        client_order_id: str | None = None,
        ts_exchange: str | None = None,
        seq: int | None = None,
        details: dict[str, object] | None = None,
        audit_context: AuditContext | None = None,
    ) -> bool:
        """写入执行审计事件。"""
        runtime = self.get_active_execution_runtime()
        if runtime is None:
            audit_context = audit_context or self.audit_context
            if (
                not audit_context.get("execution_id")
                or audit_account_id(audit_context.get("account_id")) is None
                or not audit_context.get("algorithm")
                or self._runtime_bindings.audit_sink is None
            ):
                return False
            runtime = self.require_execution_runtime()
        return runtime.emit_audit_event(
            event_type=event_type,
            status=status,
            reason_family=reason_family,
            reason_code=reason_code,
            symbol=symbol,
            intent_id=intent_id,
            order_id=order_id,
            client_order_id=client_order_id,
            ts_exchange=ts_exchange,
            seq=seq,
            details=details,
            audit_context=audit_context,
        )

    def execute(
        self,
        standard_input: StandardInput,
        cleanup: bool = True,
        retain_runtime: bool = False,
        notification_snapshot: dict[str, object] | None = None,
    ) -> StandardOutput:
        """
        执行统一交易流程入口.

        Parameters
        ----------
        standard_input : StandardInput
            本次执行使用的统一输入对象。
        cleanup : bool, default=True
            执行结束后是否调用资源清理逻辑。
        retain_runtime : bool, default=False
            执行结束后是否保留当前 execution runtime。

        Returns
        -------
        StandardOutput
            本次执行返回的统一输出对象。

        Raises
        ------
        TypeError
            当输入对象类型不匹配时抛出。
        ExecutionTerminated
            当执行在检查点被协作式终止时抛出。
        Exception
            当执行过程出现未处理异常时继续向上抛出。
        """
        try:
            # 入口层只做 execution 级前置检查，不直接处理 symbol 级策略细节。
            if not isinstance(standard_input, StandardInput):
                raise TypeError("standard_input 必须是 StandardInput")

            standard_input = self._normalize_standard_input(standard_input)

            self.logger.debug("开始执行交易")
            self._ensure_connection()
            # 总超时的计时零点：连接已就绪、planning 尚未开始，因此执行器构造与登录耗时
            # 不计入额度（要覆盖登录挂死需要另一个 pre-flight 超时）。
            self._reset_execution_state(standard_input)
            self._prepare_instrument_catalog(standard_input)
            standard_input = self._normalize_connected_standard_input(standard_input)

            # 非交易时间直接在入口层返回休市结果，避免继续进入规划和下单阶段。
            if not self._check_trading_time():
                self.logger.info("非交易时段")
                output = self._create_non_trading_output(standard_input)
            else:
                self._validate_input(standard_input)
                # 真正的 symbol 级 planning / dispatch 全部下沉给通用编排层。
                engine = self._execution_engine()
                output = engine.run(standard_input)

            # 通知是尾部副作用，不影响主执行结果的返回；投递到有界后台队列，
            # 统一经有界后台队列发送，隔离飞书网络延迟且避免线程随执行次数增长。
            if standard_input.server_notification:
                try:
                    notification_context = build_execution_notification_context(
                        cast("FeishuNotificationSource", self), output, notification_snapshot
                    )
                except Exception as exc:
                    notification_context = {}
                    self.logger.error(f"保存服务端通知快照失败: {exc}")
                output = output.with_context(server_notification_context=notification_context)
            elif standard_input.execution_notification_code:
                self.logger.info("异步处理执行通知")
                enqueue_execute_results_to_feishu(
                    cast("FeishuNotificationSource", self),
                    output,
                    standard_input.feishu_key,
                    standard_input.execution_notification_code,
                    notification_snapshot,
                )

            self.logger.debug(f"交易执行完成 - 成功: {output.success}")
            return output

        except ExecutionTerminated:
            self.logger.info("执行在检查点终止")
            raise
        except Exception as exc:
            self.logger.error(f"执行失败: {exc}")
            raise
        finally:
            if not retain_runtime:
                self.ledger.end_execution()
                self.clear_execution_runtime()
            self._release_instrument_catalog()
            if cleanup:
                self._cleanup()

    def _execution_engine(self) -> ExecutionEngine:
        """创建本次执行使用的通用编排器."""
        from axile.executor.execution_engine import ExecutionEngine

        return ExecutionEngine(self, self.require_execution_runtime())

    @property
    def ledger(self) -> AccountLedger:
        """所有渠道与执行会话共用适配器绑定的原生账本。"""
        return self.account_orders.ledger

    def market_data_now(self) -> float:
        """返回行情校验时钟；仿真渠道覆盖为回放时间。"""
        return get_default_clock().time()

    def _get_planning_market_data(
        self,
        symbols: list[str],
        reference_symbols: tuple[str, ...],
        capture_references: Callable[[float, dict[str, PriceData]], None],
    ) -> dict[str, PriceData]:
        """获取必需报价；渠道可以回调交付采样时刻和已有参考价，无需等待参考价。"""
        return dict(self.get_market_data(symbols)) if symbols else {}

    def read_execution_assets(self, execution: str | None, symbol: str | None = None) -> AccountAssets:
        """按执行会话读取本品种已核清的持仓。"""
        if execution is None:
            raise RuntimeError("当前执行未绑定账户")
        return self.ledger.read_assets(symbol, execution=execution)

    def initial_account_assets(self, standard_input: StandardInput | None = None) -> AccountAssets:
        """资金链、清仓和规划复用同一轮起始观测，禁止从新连接续跑旧资金链。"""
        execution = self.ledger.initial_execution(
            self.account_execution_id, bool(standard_input and standard_input.require_portfolio_positions)
        )
        if execution is not None:
            return self.read_execution_assets(execution)
        return self._load_initial_assets(standard_input)

    def _load_initial_assets(self, standard_input: StandardInput | None) -> AccountAssets:
        return self.get_account_assets()

    def market_data_error(
        self, quote: PriceData | None, *, purpose: MarketDataPurpose = "order", now: float | None = None
    ) -> str | None:
        """复用追价的默认时效；具体渠道可补充交易日和盘口约束。"""
        # 无账户连接的回放执行器按回放时间校验，防止使用未来行情。
        live_account = getattr(self, "account_config", None) is not None
        return market_data_error(
            quote,
            now=self.market_data_now() if now is None else now,
            max_age=DEFAULT_QUOTE_MAX_AGE_SECONDS,
            purpose=purpose,
            future_tolerance=QUOTE_FUTURE_TOLERANCE_SECONDS if live_account else 0.0,
        )

    def _create_non_trading_output(self, standard_input: StandardInput) -> StandardOutput:
        """创建休市跳过输出；有待核对的委托或仓位时返回受阻。"""
        runtime = self.require_execution_runtime()
        empty_assets = AccountAssets.unavailable()
        reason_code, error, retained, status = self.ledger.closed_session(standard_input)
        symbol_results = {
            symbol: AlgorithmResult(
                symbol=symbol,
                status=ExecutionStatus.BLOCKED,
                error="非交易时段，仍有未决委托",
                reason_code=COMMON_SESSION_CLOSED,
                orders=orders,
            )
            for symbol, orders in retained.items()
        }

        return StandardOutput(
            account_assets=empty_assets,
            memory={"message": SESSION_CLOSED_MESSAGE},
            symbol_results=symbol_results,
            outcome_reason=error or SESSION_CLOSED_MESSAGE,
            status=ExecutionStatus(status),
            error=error,
            reason_code=reason_code,
            execution_time=runtime.elapsed_seconds(),
            channel_type=self.channel_type,
            inputs=standard_input,
        )

    def _max_parallel_symbol_workers(self) -> int:
        """返回系统保护与渠道能力共同允许的最大品种并发数."""
        try:
            channel_limit = get_channel(self.channel_type).max_parallel_symbols
        except KeyError:
            return 1
        system_limit = _system_max_parallel_symbol_workers()
        return system_limit if channel_limit is None else min(system_limit, channel_limit)

    @property
    def order_param_model(self) -> OrderParamModel:
        """返回当前渠道的订单参数模型."""
        try:
            return get_channel(self.channel_type).order_param_model
        except KeyError:
            return OrderParamModel.UNKNOWN

    def _normalize_symbol(self, symbol: str) -> str:
        """返回当前渠道在统一层使用的规范 symbol."""
        return symbol

    def _market_data_order_symbols(self, symbol: str) -> tuple[str, str]:
        """返回公开下单行情的查询代码和统一代码。"""
        return symbol, symbol

    def _market_data_matches_order_symbol(self, symbol: str, quote: PriceData) -> bool:
        """检查报价是否属于公开下单品种。"""
        return quote.symbol == self._market_data_order_symbols(symbol)[1]

    def _normalize_standard_input(self, standard_input: StandardInput) -> StandardInput:
        """返回当前渠道在 planning 前使用的标准输入."""
        return standard_input

    def _normalize_connected_standard_input(self, standard_input: StandardInput) -> StandardInput:
        """在渠道连接及其运行时目录就绪后规范化标准输入."""
        return standard_input

    def _prepare_instrument_catalog(self, standard_input: StandardInput) -> None:
        """渠道可在 planning 前准备本次所需合约资料。"""

    def _release_instrument_catalog(self) -> None:
        """渠道可在执行结束时解除固定资料副本。"""

    def _validate_input(self, standard_input: StandardInput) -> None:
        """
        执行通用输入验证.

        Parameters
        ----------
        standard_input : StandardInput
            待校验的统一输入对象。

        Raises
        ------
        ValueError
            当账户配置缺失时抛出。
        """
        # 空字典是合法空仓目标，已有持仓由 planning 补为零权重。
        if not standard_input.account_config:
            raise ValueError("账户配置不能为空")

        self.logger.info(f"输入参数验证通过 - 目标持仓: {standard_input.curr_target}")

    def sizing_inputs(
        self, symbol: str, weight: float, price: float, assets: AccountAssets, rule: dict[str, object]
    ) -> Pricing | TargetSizingDecision:
        """读取渠道提供的外部定量条件。"""
        volume = rule.get("最小交易单位", 1)
        step = float(volume) if isinstance(volume, int | float) and not isinstance(volume, bool) else 1.0
        precision = rule.get("quantity_precision")
        mode = "quantity" if rule.get("sizing_mode") == "quantity" else "weight"
        return Pricing(
            "spot",
            mode,
            price,
            step=step,
            precision=precision if type(precision) is int else None,
            notional=self.get_min_notional(symbol) if weight else None,
        )

    def pricing(
        self,
        symbol: str,
        weight: float,
        assets: AccountAssets,
        quote: PriceData | None,
        rule: dict[str, object],
    ) -> Pricing | TargetSizingDecision:
        """换算和校验共用同一帧，零目标不要求等到新报价。"""
        if not weight:
            return self.sizing_inputs(symbol, weight, 0.0, assets, rule)
        if quote is None:
            code = "COMMON.SIZING.MISSING_MARKET_DATA"
        elif quote.symbol != symbol or self.market_data_error(quote, purpose="sizing"):
            code = (
                "COMMON.SIZING.INVALID_PRICE"
                if not math.isfinite(quote.last_price) or quote.last_price <= 0
                else "COMMON.MARKET_DATA.UNAVAILABLE"
            )
        else:
            return self.sizing_inputs(symbol, weight, quote.last_price, assets, rule)
        return TargetSizingDecision(
            symbol=symbol,
            status=TargetSizingStatus.UNAVAILABLE,
            reason_code=code,
            account_weight=weight,
            equity=assets.total_asset,
        )

    def replay_interest_symbols(self) -> dict[str, list[str]]:
        """只返回缓存关联品种，不生成回放事实或查询交易柜台。"""
        return {"orders": self.ledger.known_symbols(), "positions": []}

    @replay_operation("place_order")
    def place_order(
        self,
        symbol: str,
        direction: OrderDirection,
        order_type: OrderType,
        volume: float,
        price: float = 0,
        *,
        _reservation: int | None = None,
        _conversion: PriceValueConversion | None = None,
        **kwargs: object,
    ) -> Order:
        """按账本占用发送委托并登记回执。"""
        normalized_symbol = self._normalize_symbol(symbol)
        return dispatch(
            self,
            "place_order",
            lambda confirm: self._submit_order(
                confirm, normalized_symbol, direction, order_type, volume, price, _reservation, _conversion, kwargs
            ),
            symbol=normalized_symbol,
            ticket=_reservation,
        )

    def _submit_order(
        self, confirm, normalized_symbol, direction, order_type, volume, price, _reservation, _conversion, kwargs
    ):
        validator = get_order_submission_validator()
        reservation = _reservation if validator is not None else None
        with self.account_orders.sending(normalized_symbol, reservation):
            try:
                direction, order_type = normalize_order_enums(direction, order_type)
                if validator is not None:
                    validator()

                    def at_send() -> None:
                        validator()
                        confirm()
                        if reservation is not None:
                            self.ledger.sending(normalized_symbol, reservation)
                        else:
                            self.ledger.check_submission(normalized_symbol)

                    with order_submission_context(get_order_submission_context() or {}, validate=at_send):
                        order = self._place_order_impl(
                            normalized_symbol, direction, order_type, volume, price, **kwargs
                        )
                else:
                    query_symbol, quote_symbol = self._market_data_order_symbols(normalized_symbol)
                    quote = self.get_market_data([query_symbol]).get(quote_symbol)
                    purpose = "sizing" if order_type == OrderType.MARKET else "order"

                    def validate() -> None:
                        self.ledger.check_submission(normalized_symbol)
                        error = (
                            "行情品种不匹配"
                            if quote is not None
                            and not self._market_data_matches_order_symbol(normalized_symbol, quote)
                            else self.market_data_error(quote, purpose=purpose)
                        )
                        if error is not None:
                            raise MarketDataUnavailableError(normalized_symbol, error)

                    validate()

                    def direct_send():
                        validate()
                        confirm()

                    with order_submission_context(get_order_submission_context() or {}, validate=direct_send):
                        order = self._place_order_impl(
                            normalized_symbol, direction, order_type, volume, price, **kwargs
                        )
                if _conversion is not None:
                    order = order.with_conversion(_conversion)
                self.account_orders.submitted(normalized_symbol, reservation, order)
            except Exception as exc:
                unknown = not isinstance(exc, MarketDataUnavailableError)
                if reservation is not None:
                    unknown = self.ledger.fail_send(
                        normalized_symbol,
                        reservation,
                        getattr(exc, "return_code", None) is not None or getattr(exc, "order_rejected", False),
                    )
                self.account_orders.activity.record_failure(
                    "place_order",
                    normalized_symbol,
                    None,
                    getattr(exc, "execution_error", None) or "下单未确认成功，请查看执行详情；未据此认定订单已结束",
                    outcome="unknown" if unknown else "blocked",
                )
                raise
        return order

    def refresh_pending_orders(self, symbol: str | None = None, *, _reservation: int | None = None) -> None:
        """一次柜台查询更新同一账户委托索引，执行引擎无需导出订单列表。"""
        normalized = None if symbol is None else self._normalize_symbol(symbol)

        def refresh():
            watermark = self.ledger.order_version
            orders = self._get_pending_orders_impl(normalized)
            self.account_orders.replace(orders, watermark, symbol=normalized)

        dispatch(
            self,
            "query_order",
            refresh,
            symbol=normalized,
            ticket=_reservation,
            metadata={"query_scope": "snapshot" if symbol is None else "symbol"},
        )

    def get_pending_orders(self, symbol: str | None = None) -> list[Order]:
        """对外提供完成查询后的最新委托。"""
        self.refresh_pending_orders(symbol)
        return self.ledger.pending(None if symbol is None else self._normalize_symbol(symbol))

    def query_trades(self, symbol: str, order_id: str, *, _reservation: int | None = None) -> list[Trade]:
        """获取指定订单的成交明细."""
        symbol = self._normalize_symbol(symbol)
        return dispatch(
            self,
            "query_trades",
            lambda: self._query_trades_impl(symbol, order_id),
            symbol=symbol,
            ticket=_reservation,
            metadata={"order_id": str(order_id)},
        )

    def cancel_all_orders(self) -> dict[tuple[str, str], float]:
        """
        撤销当前账户全部未完成订单，返回撤单期间各委托新增成交的有符号数量。

        Raises
        ------
        RuntimeError
            当存在订单撤销失败时抛出。
        """
        from axile.executor.execution_pump import failure

        self.refresh_pending_orders(None)
        sweep = self.ledger.begin_cancel()
        issue = None
        try:
            while (cmd := sweep.advance(self.ledger, issue)) is not None:
                issue = None
                try:
                    if cmd.kind == "cancel":
                        if not self.cancel_order(*cmd.key):
                            issue = ("COMMON.CANCEL.FAILED", "撤单失败，订单终态尚未确认", True, None)
                    elif cmd.kind == "reconcile":
                        self.reconcile_terminal_order(*cmd.key)
                    else:
                        self.repair_order_trades(*cmd.key)
                except (MemoryError, ExecutionTerminated):
                    raise
                except Exception as exc:
                    if getattr(exc, "requires_session_recovery", False):
                        raise
                    issue = failure(exc)
        finally:
            deltas, pending = sweep.finish(self.ledger)
        if pending is not None:
            restricted, details = pending
            message = f"旧委托尚未确认结束，停止新增委托: {details}"
            error = CancelNotAllowedError(message) if restricted else RuntimeError(message)
            setattr(error, "execution_error", message)
            raise error
        return deltas

    def reconcile_terminal_order(
        self, symbol: str, order_id: str, *, _reservation: int | None = None, **kwargs: Any
    ) -> Order | None:
        """执行核对、管理查询及清理共用一次单笔查询授权。"""
        symbol = self._normalize_symbol(symbol)

        def reconcile():
            watermark = self.ledger.order_version
            report = self._reconcile_terminal_order_impl(symbol, order_id, **kwargs)
            return self._accept_order_query((symbol, order_id), report, watermark, project=_reservation is None)

        return dispatch(
            self, "query_order", reconcile, symbol=symbol, ticket=_reservation, metadata={"order_id": str(order_id)}
        )

    def _reconcile_terminal_order_impl(self, symbol: str, order_id: str) -> Order | None:
        """返回柜台单笔事实。渠道无查询接口时账本沿用已确认的回报。"""
        return None

    def _accept_order_query(
        self, key: tuple[str, str], report: Order | None, watermark: int, *, project: bool
    ) -> Order | None:
        terminal, repair = self.account_orders.confirm(key, report, watermark, project=project)
        if repair:
            try:
                self.repair_order_trades(*key)
            except (MemoryError, ExecutionTerminated):
                raise
            except Exception as exc:
                self.logger.warning(f"订单 {key} 已确认终态，但成交明细补查失败: {exc}")
        return terminal

    def record_trade(self, trade: Trade) -> bool:
        """常驻账本渠道在推送和执行补查中复用同一个成交入口。"""
        raise NotImplementedError

    def repair_order_trades(self, symbol: str, order_id: str, *, reservation: int | None = None) -> None:
        """执行账本下发的成交补查，按实时成交入口逐笔交付。"""
        rows = (
            self.query_trades(symbol, order_id)
            if reservation is None
            else self.query_trades(symbol, order_id, _reservation=reservation)
        )
        for trade in rows:
            if (trade.symbol, trade.order_id) != (symbol, order_id):
                raise ValueError("补查成交与查询委托身份不一致")
            self.record_trade(trade)

    def handle_termination_checkpoint(self, symbol: str | None = None) -> None:
        """在执行检查点响应 terminate 请求."""
        runtime = self.get_active_execution_runtime()
        if runtime is not None:
            runtime.handle_termination_checkpoint(symbol)
            return

        self.require_execution_runtime().handle_termination_checkpoint(symbol)

    def register_order_callback_for_symbol(
        self,
        callback: OrderUpdateCallback,
        symbol: str,
    ) -> None:
        """
        按品种注册订单回调.

        Parameters
        ----------
        callback : OrderUpdateCallback
            订单回调函数。
        symbol : str
            目标品种代码。

        Notes
        -----
        默认实现会回退到全局注册。
        """
        _ = symbol
        self.register_order_callback(callback)

    def register_price_callback_for_symbol(
        self,
        callback: PriceDataCallback,
        symbol: str,
    ) -> None:
        """
        按品种注册价格回调.

        Parameters
        ----------
        callback : PriceDataCallback
            价格回调函数。
        symbol : str
            目标品种代码。

        Notes
        -----
        默认实现会回退到全局注册。
        """
        _ = symbol
        self.register_price_callback(callback)

    def unregister_order_callback_for_symbol(
        self,
        callback: OrderUpdateCallback,
        symbol: str,
    ) -> None:
        """
        按品种注销订单回调.

        Parameters
        ----------
        callback : OrderUpdateCallback
            订单回调函数。
        symbol : str
            目标品种代码。

        Notes
        -----
        默认实现会回退到全局注销。
        """
        _ = symbol
        self.unregister_order_callback(callback)

    def unregister_price_callback_for_symbol(
        self,
        callback: PriceDataCallback,
        symbol: str,
    ) -> None:
        """
        按品种注销价格回调.

        Parameters
        ----------
        callback : PriceDataCallback
            价格回调函数。
        symbol : str
            目标品种代码。

        Notes
        -----
        默认实现会回退到全局注销。
        """
        _ = symbol
        self.unregister_price_callback(callback)

    def register_trade_callback_for_symbol(
        self,
        callback: TradeCallback,
        symbol: str,
    ) -> None:
        """
        按品种注册成交回调.

        Parameters
        ----------
        callback : TradeCallback
            成交回调函数。
        symbol : str
            目标品种代码。

        Notes
        -----
        默认实现会回退到全局注册。
        """
        _ = symbol
        register_trade_callback = getattr(self, "register_trade_callback", None)
        if callable(register_trade_callback):
            register_trade_callback(callback)

    def unregister_trade_callback_for_symbol(
        self,
        callback: TradeCallback,
        symbol: str,
    ) -> None:
        """
        按品种注销成交回调.

        Parameters
        ----------
        callback : TradeCallback
            成交回调函数。
        symbol : str
            目标品种代码。

        Notes
        -----
        默认实现会回退到全局注销。
        """
        _ = symbol
        unregister_trade_callback = getattr(self, "unregister_trade_callback", None)
        if callable(unregister_trade_callback):
            unregister_trade_callback(callback)

    def get_tick_size(self, symbol: str) -> float | None:
        """获取交易品种的最小价格变动单位."""
        _ = symbol
        return None

    def get_min_notional(self, symbol: str) -> float | None:
        """获取交易品种下单的最小名义价值."""
        _ = symbol
        return None

    @replay_operation("cancel_order")
    def cancel_order(self, symbol: str, order_id: str, *, _reservation: int | None = None) -> bool:
        """
        撤销指定订单.

        Parameters
        ----------
        symbol : str
            品种代码。
        order_id : str
            需要撤销的订单标识。

        Returns
        -------
        bool
            撤单提交成功时返回 ``True``。

        Raises
        ------
        CancelNotAllowedError
            当前明确禁止撤单且请求未发送；原委托仍须跟踪。
        """
        normalized_symbol = self._normalize_symbol(symbol)
        return dispatch(
            self,
            "cancel_order",
            lambda confirm: self._submit_cancel(confirm, normalized_symbol, order_id),
            symbol=normalized_symbol,
            ticket=_reservation,
            metadata={"order_id": str(order_id)},
        )

    def _submit_cancel(self, confirm, normalized_symbol: str, order_id: str) -> bool:
        try:
            validator = get_order_submission_validator()

            def check_cancel():
                if validator is not None:
                    validator()
                confirm()

            with order_submission_context(get_order_submission_context() or {}, validate=check_cancel):
                canceled = self._cancel_order_impl(normalized_symbol, order_id)
        except Exception as exc:
            rejected = getattr(exc, "cancel_rejected", False)
            outcome = "blocked" if isinstance(exc, CancelNotAllowedError) else "unknown"
            self.account_orders.activity.record_failure(
                "cancel_order",
                normalized_symbol,
                order_id,
                getattr(exc, "execution_error", None) or "撤单未确认成功，请核对订单状态",
                outcome="rejected" if rejected else outcome,
            )
            if rejected:
                return False
            raise
        if canceled:
            self.ledger.expire_orders()
        else:
            self.account_orders.activity.record_failure(
                "cancel_order", normalized_symbol, order_id, "撤单未提交成功或结果待确认", outcome="unknown"
            )
        return canceled

    def query_recent_orders(self, symbol: str | None = None) -> list[Order]:
        """读取渠道可查询的近期委托，具体时间范围由渠道声明。"""
        normalized = None if symbol is None else self._normalize_symbol(symbol)
        return dispatch(self, "query_order", lambda: self._query_recent_orders_impl(symbol), symbol=normalized)

    def _query_recent_orders_impl(self, symbol: str | None = None) -> list[Order]:
        """外部渠道未实现历史查询时明确报告能力缺失。"""
        raise NotImplementedError("渠道尚未支持近期委托查询")

    def query_recent_trades(self, symbol: str | None = None) -> list[Trade]:
        """读取账户近期逐笔成交，不按某一次 execution 过滤。"""
        normalized = None if symbol is None else self._normalize_symbol(symbol)
        return dispatch(self, "query_trades", lambda: self._query_recent_trades_impl(symbol), symbol=normalized)

    def _query_recent_trades_impl(self, symbol: str | None = None) -> list[Trade]:
        """外部渠道未实现历史查询时明确报告能力缺失。"""
        raise NotImplementedError("渠道尚未支持近期成交查询")

    def _get_operation_display(self, order: Order) -> str:
        """返回默认的订单操作显示文本."""
        return "买入" if order.direction == OrderDirection.BUY else "卖出"

    def empty_positions(
        self,
        cleanup: bool = True,
        retain_runtime: bool = False,
        **kwargs: object,
    ) -> StandardOutput:
        """
        执行统一清仓流程.

        Parameters
        ----------
        cleanup : bool, default=True
            执行完成后是否清理资源。
        retain_runtime : bool, default=False
            执行完成后是否保留当前 runtime。
        **kwargs : object
            透传给清仓流程的扩展配置，例如算法、交易规则和通知配置。

        Returns
        -------
        StandardOutput
            清仓流程返回的统一输出对象。

        Raises
        ------
        ValueError
            当账户配置缺失时抛出。
        """
        try:
            return self._empty_positions(cleanup, retain_runtime, kwargs)
        finally:
            if not retain_runtime and self.ledger.execution is not None:
                self.ledger.end_execution()

    def _empty_positions(self, cleanup: bool, retain_runtime: bool, kwargs: dict[str, object]) -> StandardOutput:
        notification_snapshot = kwargs.pop("notification_snapshot", None)
        if not isinstance(notification_snapshot, dict):
            notification_snapshot = None
        account_assets = self.initial_account_assets()
        curr_target, last_target = self.ledger.clear_targets(
            self.order_param_model in (OrderParamModel.OFFSET, OrderParamModel.POSITION_SIDE)
        )
        if not self.account_config and not (
            curr_target
            or kwargs.get("pending_order_terminals")
            or kwargs.get("pending_positions")
            or self.ledger.needs_recovery()
        ):
            return self._create_empty_positions_noop_output(account_assets)

        account_config = self.account_config
        if not account_config:
            raise ValueError("账户配置不能为空，请确保在初始化时传入account_config")

        standard_input = self._build_empty_positions_standard_input(
            account_config=account_config,
            last_target=last_target,
            curr_target=curr_target,
            kwargs=kwargs,
        )

        if notification_snapshot:
            return self.execute(
                standard_input,
                cleanup=cleanup,
                retain_runtime=retain_runtime,
                notification_snapshot=notification_snapshot,
            )
        return self.execute(standard_input, cleanup=cleanup, retain_runtime=retain_runtime)

    def _build_empty_positions_standard_input(
        self,
        *,
        account_config: AccountConfig,
        last_target: dict[str, float],
        curr_target: dict[str, float],
        kwargs: dict[str, object],
    ) -> StandardInput:
        """解析清仓配置并直接构造标准输入."""
        forbidden_symbols_raw = kwargs.get("forbidden_symbols", [])
        forbidden_symbols = (
            [symbol for symbol in forbidden_symbols_raw if isinstance(symbol, str)]
            if isinstance(forbidden_symbols_raw, list)
            else []
        )
        feishu_key_raw = kwargs.get("feishu_key")
        notification_code_raw = kwargs.get("execution_notification_code")
        timeout_raw = kwargs.get("execution_timeout")
        result = StandardInput(
            curr_target=curr_target,
            last_target=last_target,
            trade_rules=_coerce_trade_rules(kwargs.get("trade_rules", {})),
            futures_close_policy=parse_input(
                FuturesClosePolicy, _coerce_object_dict(kwargs.get("futures_close_policy", {}))
            ),
            algorithm=_coerce_object_dict(kwargs.get("algorithm", self._get_default_algorithm())),
            forbidden_symbols=forbidden_symbols,
            feishu_key=feishu_key_raw if isinstance(feishu_key_raw, str) else None,
            execution_notification_code=notification_code_raw if isinstance(notification_code_raw, str) else None,
            feishu_account=_coerce_object_dict(kwargs.get("feishu_account", {})),
            close_all_positions=True,
            pending_positions=kwargs.get("pending_positions"),
            pending_order_terminals=kwargs.get("pending_order_terminals"),
            audit=kwargs.get("audit"),
            server_notification=kwargs.get("server_notification", False),
            execution_timeout=as_timeout_int(timeout_raw, DEFAULT_CLEAR_TIMEOUT),
            channel_type=self.channel_type,
            account_config=account_config,
            risk_symbols=[],
        )
        return result

    def _create_empty_positions_noop_output(self, account_assets: AccountAssets) -> StandardOutput:
        """在当前无持仓时返回 noop 输出."""
        account_config = self.account_config
        empty_input = (
            StandardInput(
                channel_type=self.channel_type,
                account_config=account_config,
                curr_target={},
                last_target={},
                feishu_key=None,
            )
            if account_config
            else None
        )
        return StandardOutput(
            account_assets=account_assets,
            memory={"message": "当前账户无持仓，无需清仓"},
            symbol_results={},
            status=ExecutionStatus.NOOP,
            channel_type=self.channel_type,
            inputs=empty_input,
        )

    def _get_default_algorithm(self) -> dict[str, object]:
        """返回默认算法配置."""
        return {
            "method": "SINGLE-MAKER",
            "params": {"max_wait_seconds": 60},
        }


class AbstractExecutor(Executor, ABC):
    """实盘渠道必须实现的连接、行情和订单接口。"""

    @abstractmethod
    def _initialize_connection(self, account_config: AccountConfig) -> None:
        """
        初始化并建立连接.

        Parameters
        ----------
        account_config : AccountConfig
            账户配置信息，包含认证和连接所需字段。
        """

    @abstractmethod
    def _verify_connection(self) -> bool:
        """
        验证当前连接是否有效.

        Returns
        -------
        bool
            连接有效时返回 ``True``，否则返回 ``False``。
        """

    @abstractmethod
    def _check_trading_time(self) -> bool:
        """
        检查当前是否处于可交易时间.

        Returns
        -------
        bool
            可交易时返回 ``True``，否则返回 ``False``。
        """

    @abstractmethod
    def get_account_assets(self, *, positions: Literal["local", "broker"] = "broker") -> AccountAssets:
        """
        获取账户资产快照。CTP 按 positions 选择持仓来源，其他渠道沿用原读取方式。

        Returns
        -------
        AccountAssets
            统一格式的账户资产信息。
        """

    def get_account_cash_flows(self) -> list[ChannelCashFlow]:
        """查询渠道可提供的已发生出入金；未支持的渠道明确拒绝。"""
        raise NotImplementedError("该渠道暂不支持出入金流水查询")

    def get_income_statement(self, day: str) -> list[IncomeEntry]:
        """查询上海自然日内的全部记账流水，不提交交易。"""
        raise NotImplementedError("该渠道暂不支持损益流水查询")

    @abstractmethod
    def get_market_data(self, symbols: list[str]) -> dict[str, PriceData]:
        """
        获取指定品种的市场数据.

        Parameters
        ----------
        symbols : list[str]
            需要获取行情的品种代码列表。

        Returns
        -------
        dict[str, PriceData]
            品种代码到市场数据的映射字典。
        """

    @abstractmethod
    def _cleanup(self) -> None:
        """清理执行过程中产生的资源."""

    @abstractmethod
    def _get_account_mark(self) -> str:
        """
        获取账户标识.

        Returns
        -------
        str
            用于通知和日志展示的账户标识字符串。
        """

    @abstractmethod
    def register_order_callback(self, callback: OrderUpdateCallback) -> None:
        """
        注册订单更新回调函数.

        Parameters
        ----------
        callback : OrderUpdateCallback
            符合订单回调协议的可调用对象。
        """

    @abstractmethod
    def register_price_callback(self, callback: PriceDataCallback) -> None:
        """
        注册价格数据回调函数.

        Parameters
        ----------
        callback : PriceDataCallback
            符合价格回调协议的可调用对象。
        """

    @abstractmethod
    def unregister_order_callback(self, callback: OrderUpdateCallback) -> None:
        """
        注销订单更新回调函数.

        Parameters
        ----------
        callback : OrderUpdateCallback
            待注销的回调函数。
        """

    @abstractmethod
    def unregister_price_callback(self, callback: PriceDataCallback) -> None:
        """
        注销价格数据回调函数.

        Parameters
        ----------
        callback : PriceDataCallback
            待注销的回调函数。
        """

    @abstractmethod
    def initialize_websocket(self, symbols: list[str] | None = None) -> None:
        """
        初始化 WebSocket 连接.

        Parameters
        ----------
        symbols : list[str] | None, default=None
            需要订阅行情的品种代码列表；为空时由实现类自行决定订阅范围。
        """

    @abstractmethod
    def is_monitoring(self) -> bool:
        """
        返回当前是否处于监控状态.

        Returns
        -------
        bool
            正在监控时返回 ``True``，否则返回 ``False``。
        """

    @abstractmethod
    def _place_order_impl(
        self,
        symbol: str,
        direction: OrderDirection,
        order_type: OrderType,
        volume: float,
        price: float = 0,
        **kwargs: object,
    ) -> Order:
        """
        执行渠道原生下单.

        Parameters
        ----------
        symbol : str
            下单品种代码。
        direction : OrderDirection
            买卖方向。
        order_type : OrderType
            订单类型。
        volume : float
            委托数量。
        price : float, default=0
            委托价格。
        **kwargs : object
            透传给渠道实现的扩展字段。

        Returns
        -------
        Order
            渠道返回并规范化后的订单对象。
        """

    @abstractmethod
    def _get_pending_orders_impl(self, symbol: str | None = None) -> list[Order]:
        """
        执行渠道原生挂单查询.

        Parameters
        ----------
        symbol : str | None, default=None
            需要查询的品种代码；为空时查询全部未完成订单。

        Returns
        -------
        list[Order]
            渠道返回的未完成订单列表。
        """

    @abstractmethod
    def _query_trades_impl(self, symbol: str, order_id: str) -> list[Trade]:
        """
        执行渠道原生的按单成交查询.

        Parameters
        ----------
        symbol : str
            品种代码。
        order_id : str
            订单标识。

        Returns
        -------
        list[Trade]
            该订单对应的成交明细列表。
        """

    @abstractmethod
    def _cancel_order_impl(self, symbol: str, order_id: str) -> bool:
        """
        执行渠道原生撤单.

        Parameters
        ----------
        symbol : str
            品种代码。
        order_id : str
            需要撤销的订单标识。

        Returns
        -------
        bool
            仅表示请求提交成功，不代表订单已撤销；未确认成功时返回 ``False``。

        Raises
        ------
        CancelNotAllowedError
            当前明确禁止撤单且请求未发送，原委托仍须跟踪。
        """
