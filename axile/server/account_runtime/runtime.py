"""一个账户的常驻资源。交易、连接恢复和实时采样使用不同的生命周期。"""

from __future__ import annotations

import asyncio
import os
import threading
from functools import partial

from loguru import logger

from axile.channels import get_channel
from axile.channels.gm_sessions import GMSessionSettings
from axile.channels.schedule_clock import SCHEDULER_TIMEZONE
from axile.common.serialization import from_payload, to_payload
from axile.domain.execution import ExecutionKind
from axile.executor.abstract_executor.base import Broker
from axile.executor.algorithms.utils.clock import clock_async_sleep, clock_monotonic, clock_now
from axile.executor.execution_pump import Execution
from axile.executor.feishu_notifications import notification_fields
from axile.executor.models.portfolio_target import PortfolioTarget
from axile.executor.request import ExecutionPolicy
from axile.executor.termination import ExecutionTerminated, ExecutionTerminationController
from axile.server.account_runtime import connection, replay
from axile.server.account_runtime.catalog import CatalogProvider
from axile.server.account_runtime.mirror import QuotaStream
from axile.server.account_runtime.quota import Risk
from axile.server.account_runtime.state import AccountState
from axile.server.account_runtime.transport import Busy
from axile.server.connection_state import AccountConnectionUnavailable, connection_config_key
from axile.server.core import db
from axile.server.db.models import AccountSnapshot, now_str
from axile.server.native_store import native_call, native_operation
from axile.server.trading_calendar import CalendarDecisionStatus, evaluate_channel_calendar_moment, schedule_windows


async def bounded(call, *args, seconds, progress=None):
    """RPC 等待不拥有 SDK 生命周期。仅无进展的同步任务触发账户进程硬上限。"""
    loop = asyncio.get_running_loop()

    def expire():
        nonlocal alarm
        left = progress() + seconds - loop.time() if progress else 0
        if left > 0:
            alarm = loop.call_later(left, expire)
        else:
            os._exit(124)

    alarm = loop.call_later(seconds, expire)
    try:
        return await native_call(call, *args)
    finally:
        alarm.cancel()


class Account:
    """账户持有目标、策略和当前 Broker。资源锁只保护切换、人工委托和会话收尾。"""

    def __init__(self, account, binding):
        self.target: PortfolioTarget | None = None
        self.policy: ExecutionPolicy | None = None
        self.broker: Broker | None = None
        self.resource_lock = threading.RLock()
        self.disconnected = binding.manually_disconnected
        self.connection_attempted = False
        self.reconciled = False
        self.reconciled_revision = None
        self.connection_error: BaseException | None = None
        self.next_connect_at = 0.0
        self.config = account
        self.state = AccountState(binding)
        self.quota = QuotaStream(binding)
        self.risk = Risk(self)
        self.catalog = CatalogProvider(account.is_started)
        self.generation = 0
        self.unresolved_orders: set[tuple[str, str]] = set()
        self.slot = asyncio.Lock()
        self.execution: Execution | None = None
        self.task: asyncio.Task[None] | None = None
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
    def ledger(self):
        """只暴露当前连接代的账本，绝不复用已失效的原生回调。"""
        return self.broker.ledger if self.broker is not None else None

    @property
    def order_instance(self):
        """进程与渠道会话的联合身份。"""
        return f"{self.state.binding.instance_id}:{self.generation}"

    @property
    def ready(self):
        """渠道登录、同代核对及 Ledger 可用性缺一不可。"""
        return (
            self.reconciled
            and self.broker is not None
            and not self.disconnected
            and not self.retired
            and not self.closing
            and not self.unresolved_orders
            and self.connection_error is None
            and not self.state.needs_reconciliation
            and self.reconciled_revision == getattr(self.broker, "connection_revision", None)
            and not getattr(self.broker, "connection_recovery_in_progress", False)
            and not self.broker.ledger.error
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
        if self.controller is not None:
            if self.config.portfolio_id != account.portfolio_id:
                raise AccountConnectionUnavailable("执行期间账户组合已变更")
            return account
        if self.config.portfolio_id != account.portfolio_id:
            self.target = None
        self.config = account
        self.catalog.enabled = account.is_started
        return account

    async def connect(self, force=False, expected="", connect_account=False):
        """只有显式连接可以解除主动断开，查询从不自动重连。"""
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
            await bounded(connection.connect, self, force, expected, seconds=60, progress=lambda: self.catalog.updated)
            return self.state.connection(self)

    async def disconnect(self):
        """已受理交易必须先完成或终止。"""
        if self.task:
            raise Busy("执行期间无法断开账户")
        async with self.slot, self.admission:
            if self.task:
                raise Busy("执行期间无法断开账户")
            await self.current()
            try:
                await native_call(connection.disconnect, self)
                value = await native_operation("account_get", {"account_id": self.account_id})
                if not (value.get("connection_state") or {}).get("manually_disconnected"):
                    raise AccountConnectionUnavailable("主动断开意愿未能保存")
                return self.state.connection(self)
            finally:
                self.retired = True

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
            broker = connection.require_ready(self, account)
            guard = broker.primary_quota
            if guard is not None:
                if guard.execution_id != execution_id or broker.account_execution_id != execution_id:
                    raise RuntimeError("上一额度会话尚未提交")
                broker.execution_context.update(algorithm=algorithm, trigger_source=trigger_source)
                return broker

            broker.ledger.prepare_execution(execution_id)
            broker.execution_context = dict(
                execution_id=execution_id, account_id=account.id, algorithm=algorithm, trigger_source=trigger_source
            )
            broker.controller = self.controller
            broker.progress_observer = partial(self.state.report, execution_id)
            self.risk.open(account, execution_id)
            return broker

    def execute(self, row, evidence, notification):
        """只执行已受理的账户决策，不调用组合脚本或重新选择算法。"""
        from axile.server.execution import records

        account = self.config
        execution_id = row.execution_id
        if (
            self.policy is None
            or self.execution is not None
            or self.command is None
            or self.command.execution_id != execution_id
            or row.kind.value != self.state.progress.kind
        ):
            raise RuntimeError("执行与已受理命令不匹配")
        executor = self.bind_execution(
            account, execution_id, trigger_source=row.trigger_source, algorithm=self.policy.method_label
        )
        self.state.report(execution_id, "snapshot")
        reason = "failed"
        try:
            self.execution = pump = Execution(self)
            pump.prepare(evidence)
            if pump.close_all_positions:
                self.update_target(pump.target)
            symbols = (
                tuple(p.symbol for p in pump.snapshot.positions)
                if pump.close_all_positions
                else tuple(pump.target.targets)
            )
            replay.begin_replay_execution(self, execution_id, symbols)
            facts = (
                records.input_facts(pump.target, pump.policy, pump.last_target, account, clear=pump.close_all_positions)
                | evidence
            )
            facts.update(forbidden_symbols=pump.forbidden_symbols, risk_symbols=pump.risk_symbols)
            records.freeze_input(row, facts, to_payload(pump.snapshot, mode="json"))
            staged = _run_engine(pump, facts, row, notification)
            reason = staged["status"]
            return staged
        except ExecutionTerminated as exc:
            reason = "terminated"
            if exc.raw_result is not None:
                records.stage_termination(row, exc.raw_result)
            raise
        finally:
            try:
                self.execution = None
                executor._release_execution()
            finally:
                replay.end_replay_execution(self, reason)

    def end_execution(self, broker):
        """额度提交后解除本轮执行绑定，保留账户目标。"""
        with self.resource_lock:
            try:
                self.risk.finish()
            finally:
                broker.progress_observer = None
                broker.controller = None
                broker.execution_context = {}
                broker.ledger.end_execution()

    def read_sync(self, account, query):
        """已占用账户槽的查询和组合试算共用只读路径。"""
        with self.resource_lock:
            executor = connection.require_ready(self, account)
        with self.risk.operation(account, "account_assets"):
            return query(executor)

    async def read(self, query):
        """普通查询与执行互斥，gRPC 取消后仍等同步操作收尾。"""
        async with self.slot:
            return await bounded(self.read_sync, await self.current(), query, seconds=30)

    async def order_operation(self, account, operation, *, cancel_instance: str | None = None):
        """人工操作可与交易并行，借用期间禁止结束额度会话。"""

        def run():
            with self.resource_lock:
                executor = connection.require_ready(self, account)
                if cancel_instance is not None and cancel_instance != self.order_instance:
                    raise ValueError("委托会话已变化，请重新核对")
                with self.risk.orders(account, cancel=cancel_instance is not None):
                    return operation(executor)

        try:
            return await native_call(run)
        finally:
            self.state.changed.set()

    def _recovery_due(self):
        executor = self.broker
        if executor:
            if connection.unhealthy(executor) or self.state.needs_reconciliation:
                if not executor.account_orders.ledger.error:
                    executor.account_orders.invalidate("订单回报通道异常，委托状态待确认")
            if self.ready or getattr(executor, "connection_recovery_in_progress", False):
                return False
        if self.slot.locked() or clock_monotonic() < self.next_connect_at:
            return False
        if self.unresolved_orders or (executor and executor.account_orders.snapshot()["data"]):
            return True
        channel = self.config.trade_channel
        decision = evaluate_channel_calendar_moment(
            channel,
            clock_now(tz=SCHEDULER_TIMEZONE),
            windows=schedule_windows(channel, GMSessionSettings.from_channel_options(self.config.channel_options)),
        )
        return decision.status != CalendarDecisionStatus.AVAILABLE_CLOSED

    async def maintain(self):
        """独立于所有 Watch 订阅检查回报通道，单一协程串行恢复。"""
        retry_at = 0
        while True:
            await clock_async_sleep(1, background=True)
            if self.broker and not self.slot.locked():
                try:
                    await native_call(self.risk.flush_idle)
                except Exception:
                    logger.exception("后台额度提交失败，停止受理新请求")
                    self.retired = True
            if self.retired and not self.slot.locked() and not self.task and not self.admission.locked():
                return
            if self.disconnected or not self.connection_attempted or self.retired or self.closing:
                continue
            try:
                if clock_monotonic() >= retry_at and await asyncio.to_thread(self._recovery_due):
                    retry_at = clock_monotonic() + 30
                    if not self.slot.locked() and not self.task:
                        await self.connect()
            except connection.RestartRequired:
                if not (self.task or self.admission.locked() or self.retired or self.closing):
                    self.closing = True
                    return True
            except Exception:
                logger.exception("账户核对未完成 account_id={}", self.account_id)

    def close(self, orders=None):
        """只关闭资源，进程正常退出不改变用户的主动断开意愿。"""
        with self.resource_lock:
            try:
                replay.close_replay(self)
            finally:
                connection.close(self, orders)


def _run_engine(pump, facts, row, notification):
    """只在账户受理并冻结输入后进入，交易线程返回暂存回执。"""
    executor = pump.owner
    ledger = pump.book
    controller = executor.controller
    notify = None
    if facts.get("server_notification"):
        notify = (
            partial(notification_fields, executor, facts, notification),
            getattr(executor, "_get_operation_display", None),
        )
    closed = not executor._check_trading_time()
    if not closed:
        executor.handle_termination_checkpoint()
        executor.report_progress("planning")
        ledger.initial_execution(row.execution_id, bool(facts.get("require_portfolio_positions")))
        pump.run(deadline=controller.deadline, parallel=executor._max_parallel_symbol_workers(), persist=True)
        executor.report_progress("settling")
    request = {
        "database": str(db.database_path()),
        "account_id": row.account_id,
        "execution_id": row.execution_id,
        "created_at": now_str(),
        "raw_result": {
            "execution_kind": row.kind.value,
            "channel_type": executor.channel_type,
            "execution_time": controller.elapsed_seconds(),
            "memory": {},
        },
    }
    if closed:
        return ledger.stage_closed(bool(pump.pending_order_terminals), bool(pump.pending_positions), request, notify)
    return ledger.stage_execution(
        row.execution_id, request, pump.policy.method, pump.strategies, pump.reference_quotes, pump.snapshot, notify
    )
