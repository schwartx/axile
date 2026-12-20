"""一个账户的常驻资源。交易、连接恢复和实时订阅使用不同的生命周期。"""

from __future__ import annotations

import asyncio
import os
import threading
from dataclasses import fields
from datetime import datetime, timedelta
from typing import Literal

from loguru import logger

from axile.channels import ChannelPlugin, get_channel
from axile.channels.gm_sessions import GMSessionSettings
from axile.channels.rebalance_signal import schedule_channel as market_channel
from axile.channels.schedule_clock import SCHEDULER_TIMEZONE, parse_hhmm
from axile.common.market_calendar import CalendarDecisionStatus, evaluate_channel_calendar_moment, schedule_windows
from axile.common.serialization import from_payload
from axile.domain.execution import ExecutionKind
from axile.executor import asset_observations, catalog_execution, order_recovery
from axile.executor.algorithms.utils.clock import clock_async_sleep, clock_monotonic, clock_now
from axile.executor.broker import Broker
from axile.executor.execution_pump import Executor
from axile.executor.models.portfolio_target import PortfolioTarget
from axile.executor.quota import dispatch
from axile.executor.replay_actions import record_quote
from axile.ledger import Ledger
from axile.server._native._trading import AccountAssets, Order, PriceData, Trade
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import connection, replay
from axile.server.account_runtime.catalog import CatalogProvider
from axile.server.account_runtime.mirror import QuotaStream
from axile.server.account_runtime.quota import Risk
from axile.server.account_runtime.state import AccountState
from axile.server.account_runtime.timeouts import watch_deadline
from axile.server.account_runtime.transport import Busy
from axile.server.connection_state import AccountConnectionUnavailable, connection_config_key
from axile.server.db.models import Account, now_str
from axile.server.execution.receipts import busy
from axile.server.native_store import native_call, native_operation


async def bounded(call, *args, seconds, progress=None):
    """同步调用持有账户槽直到线程收尾；软超时只结束 RPC 等待。"""
    with watch_deadline(seconds, progress):
        return await native_call(call, *args)


_CONFIG_TYPES = {field.name: field.type for field in fields(Account)}


class AccountRuntime:
    """账户常驻柜台、账本和交易操作，执行器只存在于单次交易期间。资源锁只保护切换、人工委托和会话收尾。"""

    logger = logger

    def __init__(self, account: Account, binding):
        """装配常驻账户资源。"""
        self.target: PortfolioTarget | None = None
        self.broker: Broker | None = None
        self.ledger: Ledger | None = None
        self.equity = None
        self.executor: Executor | None = None
        self.resource_lock = threading.RLock()
        self.reconciled = False
        self.config = account
        self.plugin: ChannelPlugin | None = None
        self.channel_type = account.trade_channel
        self._callback_dispatcher = None
        from axile.server.account_runtime.schedule import Schedule

        self.schedule = Schedule(self)
        self.disconnected = False
        self.connection_attempted = False
        self.reconciled_revision = None
        self.connection_error: BaseException | None = None
        self.next_connect_at = 0.0
        self.state = AccountState(binding)
        self.quota = QuotaStream(binding)
        self.risk = Risk(self)
        self.catalog = CatalogProvider(account)
        self.generation = 0
        self.unresolved_orders: set[tuple[str, str]] = set()
        self.slot = asyncio.Lock()
        self.order_lock = asyncio.Lock()
        self.task: asyncio.Task | None = None
        self.config_task: asyncio.Task | None = None
        self.repair = None
        self.terminating: asyncio.Task | None = None
        self.termination_timer: asyncio.TimerHandle | None = None
        self.closing = False
        self._retired = False
        self.replay_lock = threading.RLock()
        self.replay_context, self.replay_supported = replay.replay_declaration(account)
        self.replay_recorder = None
        self.replay_error = self.replay_execution_id = None
        self.replay_connection_ready = False
        replay.configure_replay(self)

    def get_account_assets(self, *, positions: Literal["local", "broker"] = "broker") -> AccountAssets:
        """读取账户资产。"""
        return asset_observations.get_account_assets(self, positions=positions)

    def get_market_data(self, symbols: list[str]) -> dict[str, PriceData]:
        """获取市场行情。"""
        catalog_execution.prepare_quotes(self, symbols)
        if self.channel_type not in ("ctp", "tq", "rebalance_signal"):
            quotes = dispatch(self, "query_depth_market_data", lambda: self.broker.get_market_data(symbols))
            for quote in quotes.values():
                record_quote(self, quote)
            return quotes
        return self.broker.get_market_data(symbols)

    def get_pending_orders(self, symbol: str | None = None) -> list[Order]:
        """对外提供完成查询后的最新委托。"""
        return order_recovery.get_pending_orders(self, symbol)

    def query_trades(self, symbol: str, order_id: str) -> list[Trade]:
        """获取指定订单的成交明细."""
        return order_recovery.query_trades(self, symbol, order_id)

    @property
    def retired(self):
        """实例停用后，等在途操作结束再退出。"""
        return self._retired

    @retired.setter
    def retired(self, value):
        self._retired = value
        self.state.session_changed()

    @property
    def account_id(self) -> int:
        """账户身份固定到进程启动时注册的连接实例。"""
        return self.state.binding.account_id

    @property
    def order_instance(self):
        """进程与渠道会话的联合身份。"""
        return f"{self.state.binding.instance_id}:{self.generation}"

    @property
    def ready(self):
        """渠道登录、同代核对及 Ledger 可用性缺一不可。"""
        return (
            self.reconciled
            and not self.disconnected
            and not self.retired
            and not self.closing
            and not self.unresolved_orders
            and self.connection_error is None
            and not self.state.needs_reconciliation
            and self.broker is not None
            and self.reconciled_revision == self.broker.connection_revision()
            and not self.broker.connection_recovery_in_progress()
            and self.ledger is not None
            and not self.ledger.error
        )

    def market_session(self, point=None, *, clear=False):
        """自动、手动和清仓在连接账户之前确定本次可交易窗口。"""
        channel = market_channel(self.config)
        point = point or clock_now(tz=SCHEDULER_TIMEZONE)
        sessions = None if clear else GMSessionSettings.from_channel_options(self.config.channel_options)
        return evaluate_channel_calendar_moment(channel, point, windows=schedule_windows(channel, sessions))

    async def scheduled_market(self, point, now):
        """只在原排程窗口内追调，过期或休市保留跳过记录。"""
        market = self.market_session(point)
        if market.allows(now):
            return market
        reason = market.reason_code or "CALENDAR.SESSION_CLOSED"
        if market.status == CalendarDecisionStatus.UNAVAILABLE:
            reason = "CALENDAR.UNAVAILABLE"
        await native_operation(
            "record_schedule_skip",
            {
                "account_id": self.account_id,
                "channel": market.channel,
                "triggered_at": point.isoformat(),
                "calendar_id": market.calendar_id or "",
                "calendar_day": market.day.isoformat(),
                "calendar_label": market.label or "",
                "reason_code": reason,
            },
        )
        return None

    async def current(self):
        """只核对进程所有权，读操作不能覆盖正在使用的配置。"""
        if self.closing or self.retired:
            raise AccountConnectionUnavailable("账户进程停止受理新操作")
        binding = self.state.binding
        portfolio_id = self.config.portfolio_id
        valid = await native_operation(
            "account_runtime_valid",
            {
                "account_id": self.account_id,
                "instance_id": binding.instance_id,
                "config_key": binding.config_key,
                "portfolio_id": portfolio_id,
            },
        )
        if portfolio_id != self.config.portfolio_id:
            return await self.current()
        if not valid:
            self.retired = True
            raise AccountConnectionUnavailable("账户已停用或实例已失效")
        return self.config

    async def update_config(self, data, public_fields):
        """持有账户槽提交局部修改。事务成功后同步更新唯一的账户对象。"""
        changes = {key: from_payload(_CONFIG_TYPES[key], value) for key, value in data.items()}
        saved = await native_operation(
            "account_update",
            {
                "account_id": self.account_id,
                "instance_id": self.state.binding.instance_id,
                "patch": data,
                "now": now_str(),
                **public_fields,
            },
        )
        try:
            account = self.config
            if saved["portfolio_id"] != account.portfolio_id:
                self.target = None
            for name, value in changes.items():
                setattr(account, name, value)
            account.updated_at = saved["updated_at"]
            if (
                changes.keys() & {"trade_channel", "account_config"}
                and connection_config_key(account.trade_channel, account.account_config)
                != self.state.binding.config_key
            ):
                self.retired = True
                self.schedule.changed.set()
                return saved
            if changes.keys() & {"is_started", "cron_expr", "supplement", "channel_options", "portfolio_id", "market"}:
                self.schedule.configure(account)
            if "replay_recording_enabled" in changes:
                await native_call(replay.configure_replay, self)
            self.state.notify(pb.WatchRequest.BASIC)
            if changes.keys() & {"portfolio_id", "market", "account_config"}:
                self.state.notify(pb.WatchRequest.TARGET, pb.WatchRequest.PERFORMANCE)
            if "is_started" in changes:
                self.state.maintenance.set()
        except Exception:
            self.retired = True
            raise
        return saved

    async def require_idle(self):
        """拒绝与在途执行或渠道操作争用账户。"""
        if await busy(self.account_id) or self.task or self.terminating or self.slot.locked():
            raise Busy("账户正在执行或查询")

    async def connect(self, force=False, *, connect_account=False):
        """手动连接或执行前建立会话，查询不建立连接。"""
        if connect_account and not force:
            raise ValueError("登录交易账户需要显式连接")
        cooldown = self.next_connect_at
        async with self.slot:
            await self.current()
            # 并发重连等锁期间刚发生的失败不能被同批请求绕过。
            if self.next_connect_at > cooldown and clock_monotonic() < self.next_connect_at:
                raise connection.unavailable(self) from self.connection_error
            if connect_account:
                plugin = get_channel(self.config.trade_channel)
                if plugin.connect_account is None:
                    raise NotImplementedError("当前渠道不支持连接交易账户")
                config = from_payload(plugin.account_config_model, self.config.account_config)
                await bounded(plugin.connect_account, config, seconds=60)
            self.catalog.updated = self.catalog.loop.time()
            await bounded(connection.connect, self, force, seconds=60, progress=lambda: self.catalog.updated)

    async def disconnect(self):
        """断开只释放本代柜台资源。"""
        async with self.slot:
            await self.current()
            if not self.disconnected or self.broker is not None:
                await bounded(connection.disconnect, self, seconds=60)

    @property
    def clearing(self):
        """清仓由已受理的命令决定，不能通过空目标推断。"""
        return self.state.progress.kind == ExecutionKind.CLEAR_POSITIONS

    def update_target(self, target):
        """验证并替换目标，不启动交易，也不改写已在执行的目标。"""
        self.target = PortfolioTarget.from_result(target)

    def bind_execution(self, account, execution_id, *, trigger_source, algorithm=None):
        """首次访问柜台时绑定本轮交易。组合计算后复核连接，只补齐实际下单信息。"""
        with self.resource_lock:
            connection.require_ready(self, account)
            current = self.executor
            if current is None or current.execution_id != execution_id:
                raise RuntimeError("本轮执行已失效")
            guard = self.risk.primary
            if guard is not None:
                if guard.execution_id != execution_id or current.execution_context.get("execution_id") != execution_id:
                    raise RuntimeError("上一额度会话尚未提交")
                current.execution_context.update(algorithm=algorithm, trigger_source=trigger_source)
                return

            self.ledger.prepare_execution(execution_id)
            current.execution_context.update(
                execution_id=execution_id, account_id=account.id, algorithm=algorithm, trigger_source=trigger_source
            )
            self.risk.open(account, execution_id)

    def end_execution(self):
        """释放当轮执行，迟到回报仍由连接绑定的账本处理。"""
        with self.resource_lock:
            try:
                if self.executor.execution_context.get("execution_id") is not None:
                    try:
                        self.risk.finish()
                    finally:
                        self.ledger.end_execution()
            finally:
                self.executor = None

    def read_sync(self, account, query):
        """已占用账户槽的查询和组合试算共用只读路径。"""
        with self.resource_lock:
            connection.require_ready(self, account)
        with self.risk.operation(account, "account_assets"):
            return query(self)

    async def read(self, query, *, seconds=30):
        """普通查询与执行互斥，gRPC 取消后仍等同步操作收尾。"""
        async with self.slot:
            return await bounded(self.read_sync, await self.current(), query, seconds=seconds)

    async def order_operation(self, account, operation, *, cancel_instance: str | None = None):
        """人工操作可与交易并行，借用期间禁止结束额度会话。"""

        def run():
            with self.resource_lock:
                connection.require_ready(self, account)
                if cancel_instance is not None and cancel_instance != self.order_instance:
                    raise ValueError("委托会话已变化，请重新核对")
                with self.risk.orders(account, cancel=cancel_instance is not None):
                    return operation(self)

        try:
            return await native_call(run)
        finally:
            self.state.notify(pb.WatchRequest.ORDERS, pb.WatchRequest.ACTIVITY)

    def _recovery_delay(self):
        """异常会话只等 SDK 回调、冷却结束或下一交易窗。"""
        if self.broker is not None:
            if self.state.needs_reconciliation or not self.broker.is_connected():
                if not self.ledger.error:
                    self.ledger.orders_uncertain("订单回报通道异常，委托状态待确认")
            if self.ready or self.broker.connection_recovery_in_progress():
                return None
        if self.unresolved_orders or (self.ledger and self.ledger.order_snapshot()[0]):
            return 0
        channel = market_channel(self.config)
        windows = schedule_windows(channel, GMSessionSettings.from_channel_options(self.config.channel_options))
        now = clock_now(tz=SCHEDULER_TIMEZONE)
        decision = evaluate_channel_calendar_moment(channel, now, windows=windows)
        if decision.status != CalendarDecisionStatus.AVAILABLE_CLOSED:
            return 0
        starts = [datetime.combine(now.date(), parse_hhmm(start), tzinfo=now.tzinfo) for start, _ in windows]
        opening = min(
            (point if point > now else point + timedelta(days=1) for point in starts),
            default=now.replace(hour=0, minute=0, second=0, microsecond=0) + timedelta(days=1),
        )
        return (opening - now).total_seconds()

    async def maintain(self):
        """每次只等待真实事件或已经确定的截止点。"""
        changed = self.state.maintenance
        retry_at = 0
        priority = None
        while True:
            changed.clear()
            if (self.config.is_started, self.catalog.last_execution) != priority:
                priority = self.config.is_started, self.catalog.last_execution
                await self.catalog.update_priority()
            if self.slot.locked():
                async with self.slot:
                    continue
            if self.retired:
                if not (self.task or self.terminating or self.config_task):
                    return
                await changed.wait()
                continue
            deadline = self.risk.deadline()
            if deadline is not None and deadline <= clock_monotonic():
                try:
                    await native_call(self.risk.flush_idle)
                except Exception:
                    logger.exception("后台额度提交失败，停止受理新请求")
                    self.retired = True
                continue
            if self.connection_attempted and not (self.disconnected or self.closing or self.task or self.ready):
                try:
                    due = max(retry_at, self.next_connect_at)
                    if due <= clock_monotonic():
                        delay = await asyncio.to_thread(self._recovery_delay)
                        if delay == 0:
                            if not (self.task or self.slot.locked() or self.disconnected or self.retired):
                                retry_at = clock_monotonic() + 30
                                await self.connect()
                            continue
                        due = clock_monotonic() + delay if delay is not None else None
                    if due is not None:
                        deadline = min(deadline, due) if deadline is not None else due
                except connection.RestartRequired:
                    if not (self.task or self.terminating or self.retired or self.closing):
                        self.closing = True
                        return
                except Exception:
                    logger.exception("账户核对未完成 account_id={}", self.account_id)
                    retry_at = clock_monotonic() + 30
                    continue
            try:
                await asyncio.wait_for(
                    changed.wait(), None if deadline is None else max(0, deadline - clock_monotonic())
                )
            except TimeoutError:
                pass

    async def collect_trace(self):
        """执行期的 Trace 采集独立于业务状态，不触发账户检查。"""
        from axile.server.execution_trace import collect_process

        while True:
            await self.state.trace.wait()
            self.state.trace.clear()
            await asyncio.to_thread(collect_process, os.getpid())
            if self.state.progress.execution_id:
                await clock_async_sleep(1, background=True)
                self.state.trace.set()

    def close(self, orders=None):
        """关闭本进程持有的资源。"""
        with self.resource_lock:
            try:
                replay.close_replay(self)
            finally:
                connection.close(self, orders)
