"""一个账户的常驻资源。交易、连接恢复和实时采样使用不同的生命周期。"""

from __future__ import annotations

import asyncio
import os
import threading
from contextlib import contextmanager
from functools import partial
from uuid import uuid4

from loguru import logger

from axile.channels import get_channel
from axile.channels.gm_sessions import GMSessionSettings
from axile.common.serialization import from_payload, parse_input
from axile.executor.abstract_executor.base import AbstractExecutor
from axile.executor.algorithms.utils.clock import clock_monotonic, clock_now
from axile.executor.connection_state import connection_observer_scope
from axile.executor.models.order_channel_health import OrderChannelHealth
from axile.executor.termination import ExecutionTerminationController
from axile.executor.trading_calendar import ShinnyTradingCalendar
from axile.server.account_orders_runtime import order_control_scope, run_order_command, terminal_order
from axile.server.account_runtime import connection, providers, replay
from axile.server.account_runtime.catalog import CatalogProvider
from axile.server.account_runtime.mirror import QuotaStream
from axile.server.account_runtime.quota import ResidentQuota, _close_executor, _finalize_executor, _prepare_executor
from axile.server.account_runtime.state import AccountState
from axile.server.account_runtime.transport import Busy
from axile.server.connection_state import AccountConnectionUnavailable, connection_config_key
from axile.server.cron import SCHEDULER_TIMEZONE
from axile.server.db.models import AccountSnapshot
from axile.server.execution.catalog_control import catalog_control_scope
from axile.server.execution.notification_state import record_notification_result
from axile.server.execution.resources import close_executor
from axile.server.native_store import native_call, native_operation
from axile.server.order_submissions import create_order_submission_recorder
from axile.server.trading_calendar import CalendarDecisionStatus, evaluate_channel_calendar_moment, schedule_windows


async def bounded(call, *args, seconds, progress=None):
    """RPC 等待不拥有 SDK 生命周期。仅无进展的同步任务触发账户进程硬上限。"""
    loop = asyncio.get_running_loop()

    def expire():
        nonlocal alarm
        left = progress() + seconds - clock_monotonic() if progress else 0
        if left > 0:
            alarm = loop.call_later(left, expire)
        else:
            os._exit(124)

    alarm = loop.call_later(seconds, expire)
    try:
        return await native_call(call, *args)
    finally:
        alarm.cancel()


class AccountRuntime:
    """账户独占执行器和 Ledger。资源锁只保护切换、人工委托和会话收尾。"""

    def __init__(self, account, binding):
        self.executor: AbstractExecutor | None = None
        self.resource_lock = threading.RLock()
        self.disconnected = binding.manually_disconnected
        self.connection_attempted = self.disconnected
        self.reconciled = False
        self.reconciled_revision = None
        self.connection_error: BaseException | None = None
        self.next_connect_at = 0.0
        self.account = account
        self.state = AccountState(binding)
        self.quota = QuotaStream(binding)
        self.catalog = CatalogProvider(account.is_started)
        self.generation = 0
        self._pending = set()
        self.slot = asyncio.Lock()
        self.execution: asyncio.Task[None] | None = None
        self.admission = asyncio.Lock()
        self.command = None
        self.pending = None
        self.controller: ExecutionTerminationController | None = None
        self.termination_timer: asyncio.TimerHandle | None = None
        self.closing = False
        self.retired = False
        self.replay_lock = threading.RLock()
        self.replay_config = self.replay_resources = self.replay_recorder = None
        self.replay_error = self.replay_execution_id = None
        self.replay_execution_symbols = ()
        self.replay_connection_ready = False
        replay.configure_replay(self, replay.replay_config(account))

    @property
    def account_id(self) -> int:
        """账户身份固定到进程启动时注册的连接实例。"""
        return self.state.binding.account_id

    @property
    def order_instance(self):
        """进程与实际执行器的联合身份。"""
        return f"{self.state.binding.instance_id}:{self.generation}"

    @property
    def unresolved(self):
        """仅保留被替换会话尚无回报的订单身份。"""
        return bool(self._pending)

    @property
    def ready(self):
        """渠道登录、同代核对及 Ledger 可用性缺一不可。"""
        return (
            self.reconciled
            and self.executor is not None
            and not self.disconnected
            and not self.retired
            and not self.closing
            and not self.unresolved
            and self.connection_error is None
            and not self.state.needs_reconciliation
            and self.reconciled_revision == getattr(self.executor, "connection_revision", None)
            and not getattr(self.executor, "connection_recovery_in_progress", False)
            and not self.executor.account_orders.ledger.error
        )

    async def current(self):
        """配置变化需由主管在旧进程退出后创建新实例。"""
        value = await native_operation("account_get", {"account_id": self.account_id})
        state = (value or {}).get("connection_state") or {}
        if not value or value.get("archived_at") or state.get("instance_id") != self.state.binding.instance_id:
            self.retired = True
            raise AccountConnectionUnavailable("账户已停用或实例已失效")
        account = from_payload(AccountSnapshot, value)
        if connection_config_key(account.trade_channel, account.account_config) != self.state.binding.config_key:
            self.retired = True
            self.state.changed.set()
            raise AccountConnectionUnavailable("账户已删除或连接配置已变更，请重建账户进程")
        if self.closing or self.retired:
            raise AccountConnectionUnavailable("账户进程停止受理新操作")
        self.account = account
        self.catalog.enabled = account.is_started
        return account

    def _create(self):
        account = self.account
        try:
            plugin = get_channel(account.trade_channel)
        except KeyError as exc:
            raise ValueError(f"未注册交易渠道: {account.trade_channel}") from exc
        factory = plugin.create_executor
        if factory is None:
            raise ValueError("该渠道不支持交易执行")
        config_data = dict(account.account_config)
        config_data["channel_type"] = account.trade_channel
        config = parse_input(plugin.account_config_model, config_data)
        executor = factory(config)
        try:
            if str(account.trade_channel) == "ctp":
                setattr(
                    executor,
                    "order_submission_recorder",
                    create_order_submission_recorder(self.account_id, source="main_program"),
                )
            setattr(executor, "_notification_result_callback", partial(record_notification_result, self.account_id))
            setattr(executor, "_requires_connection_initialization", plugin.requires_pre_connect_guard)
            set_trading_calendar = getattr(executor, "set_trading_calendar", None)
            if callable(set_trading_calendar):
                set_trading_calendar(ShinnyTradingCalendar())
            declaration = plugin.descriptor.calendar
            set_channel_calendar = getattr(executor, "set_channel_calendar", None)
            if callable(set_channel_calendar):
                set_channel_calendar(declaration.calendar_id if declaration is not None else None)
        except BaseException:
            close_executor(executor)
            raise
        self.generation += 1
        executor.resident_quota = ResidentQuota(self, executor)
        try:
            if str(self.account.trade_channel) == "ctp":
                executor.logger = getattr(executor, "logger", logger).bind(account_id=self.account_id)
                executor._catalog_control_factory = partial(catalog_control_scope, executor)
            provider = getattr(executor, "set_instrument_catalog_provider", None)
            if provider:
                provider(self.catalog)
            monitor = getattr(executor, "_connection_monitor", None)
            if monitor:
                monitor.bind(partial(self._observe, executor))
            return executor
        except BaseException:
            _close_executor(executor)
            raise

    def _observe(self, executor, observation):
        if self.executor is not executor:
            return
        self.state.observe(observation)
        if observation.status == "error":
            executor.account_orders.invalidate("账户连接异常，委托状态待确认")
            replay.sync_replay_connection(self, False)

    def _close(self, executor):
        book = executor.account_orders
        self._pending.update((row.symbol, row.order_id) for row in book.snapshot()["data"])
        replay.sync_replay_connection(self, False)
        self.executor = None
        try:
            self.catalog.close()
        finally:
            _close_executor(executor)

    def _reconcile(self, executor):
        from axile.executor.connection_progress import current_connection_progress
        from axile.executor.connection_reconciliation import reconcile_account_connection

        progress = current_connection_progress()
        # CTP 首次登录已核对，原生重连仍须主动补查。
        if not (progress and progress.run.channel == "ctp" and progress.run.purpose == "connect"):
            reconcile_account_connection(executor, terminal_order)
        snapshot = executor.account_orders.snapshot()
        active = {(row.symbol, row.order_id) for row in snapshot["data"] if row.is_active()}
        resolved = {(row.symbol, row.order_id) for row in snapshot["resolved"]}
        self._pending.update((row.symbol, row.order_id) for row in snapshot["data"])
        self._pending.difference_update(active, resolved)
        for key in tuple(self._pending):
            if terminal_order(executor, *key) is not None:
                self._pending.remove(key)
        if self._pending or not snapshot["complete"] or self._unhealthy(executor):
            executor.account_orders.invalidate("委托尚未完成核对")
            raise AccountConnectionUnavailable("订单回报通道或跨会话委托尚未核清")

    @staticmethod
    def _unhealthy(executor):
        health = getattr(executor, "get_order_channel_health", None)
        return health and health() in (OrderChannelHealth.DOWN, OrderChannelHealth.DEGRADED)

    async def connect(self, force=False, expected="", connect_account=False):
        """只有显式连接可以解除主动断开，查询从不自动重连。"""
        cooldown = self.next_connect_at
        async with self.slot:
            await self.current()
            # 并发重连等锁期间刚发生的失败不能被同批请求绕过。
            if self.next_connect_at > cooldown and clock_monotonic() < self.next_connect_at:
                raise connection.unavailable(self) from self.connection_error
            if connect_account:
                plugin = get_channel(self.account.trade_channel)
                if plugin.connect_account is None:
                    raise NotImplementedError("当前渠道不支持连接交易账户")
                config = from_payload(plugin.account_config_model, self.account.account_config)
                await bounded(plugin.connect_account, config, seconds=60)
            self.catalog.updated = clock_monotonic()
            await bounded(connection.connect, self, force, expected, seconds=60, progress=lambda: self.catalog.updated)
            return self.state.connection(self)

    async def disconnect(self):
        """已受理交易必须先完成或终止。"""
        if self.execution:
            raise Busy("执行期间无法断开账户")
        async with self.slot:
            await self.current()
            await native_call(connection.disconnect, self)
            value = await native_operation("account_get", {"account_id": self.account_id})
            if not (value.get("connection_state") or {}).get("manually_disconnected"):
                raise AccountConnectionUnavailable("主动断开意愿未能保存")
            self.state.changed.set()
            return self.state.connection(self)

    def _finish(self, keep_control=False):
        try:
            _finalize_executor(self.executor, keep_control=keep_control)
        except Exception:
            self.retired = True
            logger.exception("账户会话提交失败，暂停新请求并保留原交易结果")
        self.state.loop.call_soon_threadsafe(self.state.changed.set)

    @contextmanager
    def prepared(self, account, execution_id=None, **options):
        """借用已恢复的同代执行器，按现有规则打开和提交本地额度会话。"""
        with connection_observer_scope(self.state.observe):
            try:
                with self.resource_lock:
                    executor = connection.require_ready(self, account)
                    if execution_id is None:
                        options.update(context_kind="account_operation", source="account_assets")
                    _prepare_executor(
                        account=account, executor=executor, execution_id=execution_id or uuid4().hex, **options
                    )
                    if execution_id:
                        executor.set_progress_observer(partial(self.state.report, execution_id))
                yield executor
            finally:
                with self.resource_lock:
                    self._finish(
                        keep_control=bool(execution_id and options.get("trigger_source") == "portfolio_calculation")
                    )

    async def read(self, query):
        """普通查询与执行互斥，gRPC 取消后仍等同步操作收尾。"""

        def run(account):
            with self.prepared(account, trigger_source="account_assets") as executor:
                return query(executor)

        async with self.slot:
            return await bounded(run, await self.current(), seconds=30)

    async def order_command(self, account, payload):
        """人工操作可在交易中借用当前 guard，不改变执行上下文。"""

        def run():
            with self.resource_lock, connection_observer_scope(self.state.observe):
                executor = connection.require_ready(self, account)
                if "instance_id" in payload and payload["instance_id"] != self.order_instance:
                    raise ValueError("委托会话已变化，请重新核对")
                guard = providers.active_control(self.account_id)
                with order_control_scope(executor, account, guard, command=payload["command"]):
                    result = run_order_command(executor, payload)
                result.update(generation=self.generation, instance_id=self.order_instance)
                return result

        try:
            return await native_call(run)
        finally:
            self.state.changed.set()

    def _recovery_due(self):
        executor = self.executor
        if executor:
            if self._unhealthy(executor) or self.state.needs_reconciliation:
                if not executor.account_orders.ledger.error:
                    executor.account_orders.invalidate("订单回报通道异常，委托状态待确认")
            if self.ready or getattr(executor, "connection_recovery_in_progress", False):
                return False
        if self.slot.locked() or clock_monotonic() < self.next_connect_at:
            return False
        if self._pending or (executor and executor.account_orders.snapshot()["data"]):
            return True
        channel = self.account.trade_channel
        decision = evaluate_channel_calendar_moment(
            channel,
            clock_now(tz=SCHEDULER_TIMEZONE),
            windows=schedule_windows(channel, GMSessionSettings.from_channel_options(self.account.channel_options)),
        )
        return decision.status != CalendarDecisionStatus.AVAILABLE_CLOSED

    async def maintain(self):
        """独立于所有 Watch 订阅检查回报通道，单一协程串行恢复。"""
        retry_at = 0
        while True:
            await asyncio.sleep(1)
            if self.executor and not self.slot.locked():
                try:
                    await native_call(self.executor.resident_quota.flush_idle)
                except Exception:
                    logger.exception("后台额度提交失败，停止受理新请求")
                    self.retired = True
            if self.retired and not self.slot.locked() and not self.execution:
                return
            if self.disconnected or not self.connection_attempted or self.retired or self.closing:
                continue
            try:
                if clock_monotonic() >= retry_at and await asyncio.to_thread(self._recovery_due):
                    retry_at = clock_monotonic() + 30
                    if not self.slot.locked() and not self.execution:
                        await self.connect()
            except Exception:
                logger.exception("账户核对未完成 account_id={}", self.account_id)

    def close(self):
        """只关闭资源，进程正常退出不改变用户的主动断开意愿。"""
        with self.resource_lock:
            replay.close_replay(self)
            if self.executor is not None:
                self._close(self.executor)
