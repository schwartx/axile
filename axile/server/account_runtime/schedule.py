"""每个账户只等待最近的一个动作。执行期间不消费调仓点，空闲后只追最新一次。"""

from __future__ import annotations

import asyncio
from datetime import datetime, timedelta
from uuid import NAMESPACE_URL, uuid5

from loguru import logger

from axile.channels.gm_sessions import GMSessionSettings
from axile.channels.rebalance_signal import schedule_channel as market_channel
from axile.channels.schedule_clock import (
    CN_FUTURES_DAY_PREPARE,
    CN_FUTURES_NIGHT_PREPARE,
    SCHEDULER_TIMEZONE,
    parse_hhmm,
)
from axile.common.cron import Cron
from axile.common.market_calendar import CalendarDecisionStatus, evaluate_channel_calendar_moment, schedule_windows
from axile.common.schedule import account_cron
from axile.common.scheduler import Scheduler
from axile.executor.algorithms.utils.clock import clock_now
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.transport import Busy
from axile.server.execution import supplements
from axile.server.native_store import native_operation


def _now() -> datetime:
    return clock_now(tz=SCHEDULER_TIMEZONE)


def _windows(account, clear=False):
    channel = market_channel(account)
    sessions = None if clear else GMSessionSettings.from_channel_options(account.channel_options)
    return channel, schedule_windows(channel, sessions)


def market_session(account, point=None, *, clear=False):
    """自动、手动和清仓在连接账户之前确定本次可交易窗口。"""
    point = point or _now()
    channel, windows = _windows(account, clear)
    return evaluate_channel_calendar_moment(channel, point, windows=windows)


def opening_delay(account):
    """休市时等到下一个交易窗口，日历不可用时允许立即核对。"""
    channel, windows = _windows(account)
    now = _now()
    decision = evaluate_channel_calendar_moment(channel, now, windows=windows)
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


class Schedule(Scheduler):
    """一个账户一个唤醒点，交易执行与补发串行。"""

    def __init__(self, account, notify):
        super().__init__()
        self.account = account
        self._notify = notify
        self.cron: Cron | None = None
        self.master: datetime | None = None
        self.prepare: datetime | None = None
        self.pending: dict | None = None
        self.refresh = False
        self.dispatch_lock = asyncio.Lock()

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
                "channel": market.channel,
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
        self.cron = None
        self.master = self.prepare = self.pending = None
        self.refresh = False
        self.changed.set()
        self._notify()

    def configure(self):
        """按已保存的配置重算排程，规则未变时保留到期点。"""
        account = self.account
        now = _now()
        cron = account_cron(account)
        if cron != self.cron:
            self.master = cron.next(now) if cron else None
            self.cron = cron
        self.prepare = _prepare_after(now) if account.is_started and account.trade_channel in {"ctp", "tq"} else None
        self.pending = None
        self.refresh = bool(account.supplement and cron)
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
            or self.pending
            or self.refresh
            or self.dispatch_lock.locked()
            or runtime.config_task
        ):
            return False
        cutoff = _now() + timedelta(minutes=1)
        return all(t is None or t > cutoff for t in (self.master, self.prepare))

    def _next(self):
        points = [t for t in (self.master, self.prepare) if t]
        if self.pending:
            points.extend(
                (
                    datetime.fromisoformat(self.pending["steps"][0]["scheduled_at"]),
                    datetime.fromisoformat(self.pending["group"]["expires_at"]),
                )
            )
        return min(points, default=None)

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
                        self.pending = group
                        self.refresh = False
                    continue
                deadline = self._next()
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
        if self.pending and now >= datetime.fromisoformat(self.pending["group"]["expires_at"]):
            self.refresh = True
            return
        if self.cron and self.master and self.master <= now:
            point = self.cron.latest_due(self.master, now)
            following = self.cron.next(point, exclusive=True)
            if market := await self._scheduled_market(point, now):
                if runtime.config.supplement:
                    group = await supplements.create_group(runtime.config, point, following, market.closes_at)
                    if self.changed.is_set():
                        return
                    self.pending = group
                    if group:
                        await self._accept(runtime, point, market, group["steps"][0]["id"])
                        self.refresh = True
                elif not await self._accept(runtime, point, market):
                    return
            if not self.changed.is_set():
                self.master = following
                self._notify()
            return
        if self.pending:
            step = self.pending["steps"][0]
            point = datetime.fromisoformat(step["scheduled_at"]).astimezone(SCHEDULER_TIMEZONE)
            if point <= now:
                if not (market := await self._scheduled_market(point, now)):
                    await supplements.cancel_groups(runtime.account_id, "schedule_interrupted", pending_step=step["id"])
                else:
                    await self._accept(runtime, point, market, step["id"])
                self.refresh = True
                return
        if self.prepare and self.prepare <= now:
            from axile.server.execution.catalog_preheat import preheat_window

            self.prepare = _prepare_after(now)
            if preheat_window(now) and runtime.ready:
                from axile.server.settlement_fees import sync_latest_fees

                await runtime.catalog.update_priority(preheat=True)
                if runtime.config.trade_channel == "ctp" and not runtime.task and not runtime.slot.locked():
                    await sync_latest_fees(runtime)

    async def _accept(self, runtime, point, market, step_id=None):
        from axile.server.account_runtime.execution import accept

        command_id = step_id or uuid5(NAMESPACE_URL, f"axile:{runtime.account_id}:{point.isoformat()}").hex
        request = pb.ExecuteRequest(
            kind=pb.ExecuteRequest.REBALANCE,
            trigger_source="scheduler",
            command_id=command_id,
            supplement_step_id=step_id,
        )
        try:
            # terminate 等待的是本次受理，不得等待常驻调度协程。
            await asyncio.create_task(accept(runtime, request, market=market))
        except Busy:
            # 有新的手动任务抢先占位时仍保留到期点。配置失效时由账户停止旧排程。
            return not (runtime.config_task or runtime.task or runtime.terminating or runtime.slot.locked())
        return True
