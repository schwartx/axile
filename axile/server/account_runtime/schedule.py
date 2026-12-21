"""每个账户只等待最近的一个动作。执行期间不消费调仓点，空闲后只追最新一次。"""

from __future__ import annotations

import asyncio
from datetime import datetime, timedelta
from uuid import NAMESPACE_URL, uuid5

from loguru import logger

from axile.brokers.gm_sessions import GMSessionSettings
from axile.brokers.rebalance_signal import schedule_broker as market_broker
from axile.brokers.schedule_clock import (
    CN_FUTURES_DAY_PREPARE,
    CN_FUTURES_NIGHT_PREPARE,
    SCHEDULER_TIMEZONE,
    parse_hhmm,
)
from axile.common.cron import Cron
from axile.common.market_calendar import CalendarDecisionStatus, evaluate_broker_calendar_moment, schedule_windows
from axile.common.schedule import account_cron
from axile.common.scheduler import Scheduler
from axile.executor.algorithms.utils.clock import clock_now
from axile.server._native import _core
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.transport import Busy
from axile.server.execution import supplements
from axile.server.native_store import native_operation


def _now() -> datetime:
    return clock_now(tz=SCHEDULER_TIMEZONE)


def _windows(account, clear=False):
    broker_type = market_broker(account)
    sessions = None if clear else GMSessionSettings.from_broker_options(account.broker_options)
    return broker_type, schedule_windows(broker_type, sessions)


def market_session(account, point=None, *, clear=False):
    """自动、手动和清仓在连接账户之前确定本次可交易窗口。"""
    point = point or _now()
    broker_type, windows = _windows(account, clear)
    return evaluate_broker_calendar_moment(broker_type, point, windows=windows)


def opening_delay(account):
    """休市时等到下一个交易窗口，日历不可用时允许立即核对。"""
    broker_type, windows = _windows(account)
    now = _now()
    decision = evaluate_broker_calendar_moment(broker_type, now, windows=windows)
    if decision.status != CalendarDecisionStatus.AVAILABLE_CLOSED:
        return 0
    starts = [datetime.combine(now.date(), parse_hhmm(start), tzinfo=now.tzinfo) for start, _ in windows]
    opening = min(
        (point if point > now else point + timedelta(days=1) for point in starts),
        default=now.replace(hour=0, minute=0, second=0, microsecond=0) + timedelta(days=1),
    )
    return (opening - now).total_seconds()


def _prepare_after(now: datetime) -> datetime:
    for at in (CN_FUTURES_DAY_PREPARE, CN_FUTURES_NIGHT_PREPARE):
        point = datetime.combine(now.date(), at, tzinfo=SCHEDULER_TIMEZONE)
        if point > now:
            return point
    return datetime.combine(now.date() + timedelta(days=1), CN_FUTURES_DAY_PREPARE, tzinfo=SCHEDULER_TIMEZONE)


def _timestamp(point):
    return point.timestamp() if point is not None else None


def _point(value):
    return datetime.fromtimestamp(value, SCHEDULER_TIMEZONE) if value is not None else None


class Schedule(_core.Schedule, Scheduler):
    """一个账户一个唤醒点，交易执行与补发串行。"""

    def __new__(cls, account, notify):
        """每个实例独占一份原生调度状态。"""
        return super().__new__(cls)

    def __init__(self, account, notify):
        Scheduler.__init__(self)
        self.account = account
        self._notify = notify
        self.cron: Cron | None = None
        self.dispatch_lock = asyncio.Lock()

    @property
    def master(self):
        """下一次主调仓点。"""
        return _point(self.next_run)

    def _pending(self, group):
        if not group:
            self.set_pending(None)
            return
        step = group["steps"][0]
        self.set_pending(
            (
                step["id"],
                datetime.fromisoformat(step["scheduled_at"]).timestamp(),
                datetime.fromisoformat(group["group"]["expires_at"]).timestamp(),
            )
        )

    async def _scheduled_market(self, point, now):
        """只在原排程窗口内追调，过期或休市保留跳过记录。"""
        market = market_session(self.account, point)
        if market.allows(now):
            return market
        reason = market.reason_code or "CALENDAR.SESSION_CLOSED"
        if market.status == CalendarDecisionStatus.UNAVAILABLE:
            reason = "CALENDAR.UNAVAILABLE"
        await native_operation(
            "record_schedule_skip",
            {
                "account_id": self.account.id,
                "broker_type": market.broker_type,
                "triggered_at": point.isoformat(),
                "calendar_id": market.calendar_id or "",
                "calendar_day": market.day.isoformat(),
                "calendar_label": market.label or "",
                "reason_code": reason,
            },
        )
        return None

    def stop(self):
        """清仓受理后立即撤销自动调度。"""
        self.account.is_started = False
        self.configure()

    def configure(self):
        """按已保存的配置重算排程，规则未变时保留到期点。"""
        account = self.account
        now = _now()
        cron = account_cron(account)
        master = self.master if cron == self.cron else cron.next(now) if cron else None
        self.cron = cron
        prepare = _prepare_after(now) if account.is_started and account.broker_type in {"ctp", "tq"} else None
        self.configure_points(_timestamp(master), _timestamp(prepare), bool(account.supplement and cron))
        self.changed.set()
        self._notify()

    def idle(self, runtime) -> bool:
        """整库传输仅在无追单且下一分钟没有交易或盘前准备时启动。"""
        if (
            runtime.task
            or runtime.terminating
            or runtime.slot.locked()
            or runtime.closing
            or runtime.retired
            or self.dispatch_lock.locked()
            or runtime.config_task
        ):
            return False
        return self.idle_window(_now().timestamp())

    async def run(self, runtime):
        """等待配置、最近到期点或当前执行结束。"""
        while True:
            self.changed.clear()
            try:
                if runtime.closing or runtime.retired:
                    await self.changed.wait()
                    continue
                if task := runtime.config_task or runtime.task or runtime.terminating:
                    await asyncio.wait([task])
                    continue
                if self.refresh:
                    group = await supplements.pending_group(runtime.account_id)
                    if not self.changed.is_set():
                        self._pending(group)
                    continue
                deadline = _point(self.deadline)
                if deadline is None or deadline > _now():
                    await self._wait(deadline)
                    continue
                if runtime.slot.locked():
                    async with runtime.slot:
                        continue
                async with self.dispatch_lock:
                    await self._dispatch(runtime, _now())
            except Exception:
                logger.exception("账户排程处理失败 account_id={}", runtime.account_id)
                await self._wait(_now() + timedelta(seconds=5))

    async def _dispatch(self, runtime, now):
        action = self.due(now.timestamp())
        if not action:
            return
        kind, at, step_id = action
        point = _point(at)
        if kind == "master":
            await self._master(runtime, self.cron.latest_due(point, now), now)
        elif kind == "supplement":
            if market := await self._scheduled_market(point, now):
                await self._accept(runtime, point, market, step_id)
            else:
                await supplements.cancel_groups(runtime.account_id, "schedule_interrupted", pending_step=step_id)
        else:
            from axile.server.execution.catalog_preheat import preheat_account

            self.prepared(_prepare_after(now).timestamp())
            await preheat_account(runtime, now)

    async def _master(self, runtime, point, now):
        following = self.cron.next(point, exclusive=True)
        market = await self._scheduled_market(point, now)
        supplement = bool(market and runtime.config.supplement)
        if supplement:
            group = await supplements.create_group(runtime.config, point, following, market.closes_at)
            if self.changed.is_set():
                return
            # 同一触发点已建组时仍要读取原组，恢复未受理的步骤。
            if group:
                self._pending(group)
                self.invalidate_pending()
                await self._accept(runtime, point, market, group["steps"][0]["id"])
        elif market and not await self._accept(runtime, point, market):
            return
        if not self.changed.is_set():
            self.advance(_timestamp(following), supplement)
            self._notify()

    async def _accept(self, runtime, point, market, step_id=None):
        from axile.server.account_runtime.execution import accept

        command_id = step_id or uuid5(NAMESPACE_URL, f"axile:{runtime.account_id}:{point.isoformat()}").hex
        command = runtime.command(command_id, pb.ExecuteRequest.REBALANCE, "scheduler", step_id)
        try:
            # terminate 等待的是本次受理，不得等待常驻调度协程。
            await asyncio.create_task(accept(runtime, command, market=market))
        except Busy:
            # 有新的手动任务抢先占位时仍保留到期点。配置失效时由账户停止旧排程。
            return not (runtime.config_task or runtime.task or runtime.terminating or runtime.slot.locked())
        return True
