"""一个账户的常驻资源。交易、连接恢复和实时订阅使用不同的生命周期。"""

from __future__ import annotations

import asyncio
import threading
from functools import partial
from typing import TYPE_CHECKING

from loguru import logger

from axile.channels import ChannelPlugin
from axile.executor import catalog_execution
from axile.executor.algorithms.utils.clock import clock_monotonic
from axile.executor.broker import Broker
from axile.executor.quota import dispatch
from axile.executor.replay_actions import record_quote
from axile.ledger import Ledger
from axile.server._native._trading import PriceData
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import connection, replay
from axile.server.account_runtime.catalog import CatalogProvider
from axile.server.account_runtime.quota import Risk
from axile.server.account_runtime.state import AccountState
from axile.server.account_runtime.timeouts import watch_deadline
from axile.server.account_runtime.transport import Busy
from axile.server.connection_state import AccountConnectionUnavailable
from axile.server.db.models import Account
from axile.server.execution.receipts import busy
from axile.server.native_store import native_call, native_operation

if TYPE_CHECKING:
    from axile.executor.execution_pump import Executor


async def bounded(call, *args, seconds, progress=None):
    """同步调用持有账户槽直到线程收尾；软超时只结束 RPC 等待。"""
    with watch_deadline(seconds, progress):
        return await native_call(call, *args)


class AccountRuntime:
    """账户常驻柜台、账本和交易操作，执行器只存在于单次交易期间。资源锁只保护切换、人工委托和会话收尾。"""

    logger = logger

    def __init__(self, account: Account, binding):
        """装配常驻账户资源。"""
        self.broker: Broker | None = None
        self.ledger = Ledger()
        self.equity = None
        self.executor: Executor | None = None
        self.resource_lock = threading.RLock()
        self.config = account
        self.plugin: ChannelPlugin | None = None
        self._callback_dispatcher = None
        from axile.server.account_runtime.schedule import Schedule

        self.reconciled_revision = None
        self.connection_error: BaseException | None = None
        self.next_connect_at = 0.0
        self.retry_at = 0.0
        self.state = AccountState(binding)
        self.schedule = Schedule(account, partial(self.state.notify, pb.WatchRequest.SCHEDULE))
        self.risk = Risk(
            binding,
            self.resource_lock,
            self.retire,
            partial(self.state.loop.call_soon_threadsafe, self.state.maintenance.set),
        )
        self.catalog = CatalogProvider(account)
        self.generation = 0
        self.slot = asyncio.Lock()
        self.order_lock = asyncio.Lock()
        self.task: asyncio.Task | None = None
        self.config_task: asyncio.Task | None = None
        self.repair = None
        self.terminating: asyncio.Task | None = None
        self.closing = False
        self.retired = False
        self.replay_recorder = replay.create_recorder(account, self.state)

    def get_market_data(self, symbols: list[str]) -> dict[str, PriceData]:
        """获取市场行情。"""
        catalog_execution.prepare_quotes(self, symbols)
        if self.channel_type not in ("ctp", "tq", "rebalance_signal"):
            quotes = dispatch(self, "query_depth_market_data", lambda: self.broker.get_market_data(symbols))
            for quote in quotes.values():
                record_quote(self, quote)
            return quotes
        return self.broker.get_market_data(symbols)

    def retire(self):
        """停止受理新操作，等待已在途的任务收尾。"""
        if not self.retired:
            self.retired = True
            self.state.session_changed()
            self.state.loop.call_soon_threadsafe(self.schedule.changed.set)

    @property
    def channel_type(self):
        """连接存续期间渠道由本实例的配置确定。"""
        return self.config.trade_channel

    @property
    def account_id(self) -> int:
        """账户身份固定到进程启动时注册的连接实例。"""
        return self.state.binding.account_id

    @property
    def ready(self):
        """渠道登录、同代核对及 Ledger 可用性缺一不可。"""
        return not self.retired and not self.closing and connection.ready(self) and not self.ledger.error

    def require_active(self):
        """进程内读取沿用已绑定实例，停用后拒绝新请求。"""
        if self.closing or self.retired:
            raise AccountConnectionUnavailable("账户进程停止受理新操作")

    async def current(self):
        """在会话入口和柜台操作前向存储核对实例所有权。"""
        self.require_active()
        binding = self.state.binding
        while True:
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
            self.require_active()
            if portfolio_id == self.config.portfolio_id:
                break
        if not valid:
            self.retire()
            raise AccountConnectionUnavailable("账户已停用或实例已失效")
        return self.config

    async def require_idle(self):
        """拒绝与在途执行或渠道操作争用账户。"""
        if await busy(self.account_id) or self.task or self.terminating or self.slot.locked():
            raise Busy("账户正在执行或查询")

    async def connect(self, force=False, *, connect_account=False):
        """手动连接或执行前建立会话，查询不建立连接。"""
        cooldown = self.next_connect_at
        async with self.slot:
            await self.current()
            await connection.connect(self, force, connect_account=connect_account, cooldown=cooldown)

    async def disconnect(self):
        """断开只释放本代柜台资源。"""
        async with self.slot:
            await self.current()
            if not self.state.disconnected or self.broker is not None:
                await bounded(connection.disconnect, self, seconds=60)

    def read_sync(self, account, query):
        """已占用账户槽的查询和组合试算共用只读路径。"""
        with self.resource_lock:
            connection.require_ready(self, account)
        with self.risk.operation(account, "account_query"):
            return query(self)

    async def read(self, query, *, seconds=30):
        """普通查询与执行互斥，gRPC 取消后仍等同步操作收尾。"""
        async with self.slot:
            return await bounded(self.read_sync, await self.current(), query, seconds=seconds)

    async def maintain(self):
        """每次只等待真实事件或已经确定的截止点。"""
        changed = self.state.maintenance
        while True:
            changed.clear()
            await self.catalog.update_priority()
            if self.slot.locked():
                async with self.slot:
                    continue
            if self.retired:
                if not (self.task or self.terminating or self.config_task):
                    return
                await changed.wait()
                continue
            quota_due = await self.risk.maintain()
            if self.retired or self.slot.locked():
                continue
            try:
                recovery_due = await connection.maintain(self)
            except connection.RestartRequired:
                if not (self.task or self.terminating or self.retired or self.closing):
                    self.closing = True
                    return
                continue
            deadline = min((t for t in (quota_due, recovery_due) if t is not None), default=None)
            try:
                await asyncio.wait_for(
                    changed.wait(), None if deadline is None else max(0, deadline - clock_monotonic())
                )
            except TimeoutError:
                pass

    def close(self):
        """关闭本进程持有的资源。"""
        with self.resource_lock:
            try:
                self.replay_recorder.close(timeout=None)
            finally:
                connection.close(self)
