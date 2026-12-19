"""每个账户只等待最近的一个动作。执行期间不消费调仓点，空闲后只追最新一次。"""

from __future__ import annotations

import asyncio
from datetime import datetime, timedelta
from uuid import NAMESPACE_URL, uuid5

from loguru import logger

from axile.channels.gm_sessions import GMSessionSettings
from axile.channels.rebalance_signal import schedule_channel as market_channel
from axile.channels.schedule_clock import CN_FUTURES_DAY_PREPARE, CN_FUTURES_NIGHT_PREPARE, SCHEDULER_TIMEZONE
from axile.common.cron import Cron
from axile.common.market_calendar import (
    CalendarDayDecision,
    CalendarDecisionStatus,
    evaluate_channel_calendar_moment,
    schedule_windows,
)
from axile.common.schedule import account_cron
from axile.executor.algorithms.utils.clock import clock_async_sleep, clock_now
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.transport import Busy
from axile.server.execution import supplements
from axile.server.native_store import native_operation
from axile.server.supplement_plan import session_end


def _now() -> datetime:
    return clock_now(tz=SCHEDULER_TIMEZONE)


def _prepare_after(now: datetime) -> datetime:
    for at in (CN_FUTURES_DAY_PREPARE, CN_FUTURES_NIGHT_PREPARE):
        point = datetime.combine(now.date(), at, tzinfo=SCHEDULER_TIMEZONE)
        if point > now:
            return point
    return datetime.combine(now.date() + timedelta(days=1), CN_FUTURES_DAY_PREPARE, tzinfo=SCHEDULER_TIMEZONE)


async def _record_schedule_skip(
    account_id: int,
    channel: str,
    triggered_at: datetime,
    decision: CalendarDayDecision | None,
    reason_code: str,
) -> None:
    """日历判断完成后以独立短事务保存跳过原因。"""
    await native_operation(
        "runtime_sync_record_schedule_skip",
        {
            "account_id": account_id,
            "channel": channel,
            "triggered_at": triggered_at.isoformat(),
            "calendar_id": decision.calendar_id if decision else "",
            "calendar_day": (decision.day if decision else triggered_at.date()).isoformat(),
            "calendar_label": decision.label if decision and decision.label else "",
            "reason_code": reason_code,
        },
    )


class Schedule:
    """一个账户一个唤醒点，交易执行与补发串行。"""

    def __init__(self, runtime):
        self.runtime = runtime
        self.changed = asyncio.Event()
        self.revision = -1
        self.cron: Cron | None = None
        self.master: datetime | None = None
        self.prepare: datetime | None = None
        self.pending: dict | None = None
        self.refresh = False
        self.dispatching = False
        self.waiting_until: datetime | None = None

    def stop(self):
        """清仓受理后立即撤销自动调度。"""
        self.cron = None
        self.master = self.prepare = self.pending = None
        self.refresh = False
        self.changed.set()

    def configure(self, account):
        """只应用更新的已提交计划。"""
        revision = account.replay_config_version
        if revision <= self.revision:
            return
        now = _now()
        cron = account_cron(account)
        if cron != self.cron:
            self.master = cron.next(now) if cron else None
            self.cron = cron
        self.revision = revision
        self.prepare = _prepare_after(now) if account.is_started and account.trade_channel in {"ctp", "tq"} else None
        self.pending = None
        self.refresh = bool(account.supplement and cron)
        self.changed.set()

    def idle(self) -> bool:
        """整库传输仅在无追单且下一分钟没有交易或盘前准备时启动。"""
        r = self.runtime
        if (
            r.task
            or r.terminating
            or r.slot.locked()
            or r.closing
            or r.retired
            or self.pending
            or self.refresh
            or self.dispatching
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

    async def _wait(self, deadline):
        if deadline is None:
            await self.changed.wait()
            return
        self.waiting_until = deadline
        tasks = [
            asyncio.create_task(self.changed.wait()),
            asyncio.create_task(clock_async_sleep((deadline - _now()).total_seconds())),
        ]
        try:
            done, _ = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
            for task in done:
                task.result()
        finally:
            self.waiting_until = None
            for task in tasks:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)

    async def run(self):
        """等待配置、最近到期点或当前执行结束。"""
        r = self.runtime
        while True:
            self.changed.clear()
            try:
                if r.closing or r.retired:
                    await self.changed.wait()
                    continue
                if task := r.task or r.terminating:
                    await asyncio.wait([task])
                    continue
                if self.refresh:
                    group = await supplements.pending_group(r.account_id)
                    if not self.changed.is_set():
                        self.pending = group
                        self.refresh = False
                    continue
                deadline = self._next()
                if deadline is None or deadline > _now():
                    await self._wait(deadline)
                    continue
                if r.slot.locked():
                    async with r.slot:
                        continue
                self.dispatching = True
                if await self._dispatch(_now()):
                    r.closing = True
                    return True
            except Exception:
                logger.exception("账户排程处理失败 account_id={}", r.account_id)
                await self._wait(_now() + timedelta(seconds=5))
            finally:
                self.dispatching = False

    async def _dispatch(self, now):
        r = self.runtime
        if self.pending and now >= datetime.fromisoformat(self.pending["group"]["expires_at"]):
            self.refresh = True
            return
        if self.cron and self.master and self.master <= now:
            point = self.cron.latest_due(self.master, now)
            following = self.cron.next(point, exclusive=True)
            if r.disconnected:
                self.master = following
                return
            if await self._allowed(point, now):
                if r.config.supplement:
                    group = await supplements.create_group(r.config, point, following)
                    if self.changed.is_set():
                        return
                    self.pending = group
                elif not await self._accept(point):
                    return
            if not self.changed.is_set():
                self.master = following
            return
        if self.pending:
            step = self.pending["steps"][0]
            point = datetime.fromisoformat(step["scheduled_at"]).astimezone(SCHEDULER_TIMEZONE)
            if point <= now:
                if r.disconnected or not await self._allowed(point, now):
                    await supplements.cancel_groups(r.account_id, "schedule_interrupted", pending_step=step["id"])
                else:
                    await self._accept(point, step["id"])
                self.refresh = True
                return
        if self.prepare and self.prepare <= now:
            from axile.server.execution.catalog_preheat import preheat_window

            self.prepare = _prepare_after(now)
            return not r.disconnected and bool(preheat_window(now))

    async def _allowed(self, point, now):
        account = self.runtime.config
        channel = market_channel(account)
        decision = None
        reason = "CALENDAR.UNAVAILABLE"
        try:
            sessions = GMSessionSettings.from_channel_options(account.channel_options)
            windows = schedule_windows(channel, sessions)
            decision = evaluate_channel_calendar_moment(channel, point, windows=windows)
            if decision.status in {CalendarDecisionStatus.NOT_REQUIRED, CalendarDecisionStatus.AVAILABLE_OPEN}:
                end = session_end(channel, point, sessions)
                if end is None or now < end:
                    return True
                reason = "CALENDAR.SESSION_CLOSED"
            elif decision.status == CalendarDecisionStatus.AVAILABLE_CLOSED:
                reason = decision.reason_code or "CALENDAR.CLOSED"
        except Exception:
            logger.exception("交易日历判断失败，跳过排程")
        await _record_schedule_skip(self.runtime.account_id, channel, point, decision, reason)
        return False

    async def _accept(self, point, step_id=None):
        from axile.server.account_runtime.execution import accept

        r = self.runtime
        command_id = step_id or uuid5(NAMESPACE_URL, f"axile:{r.account_id}:{point.isoformat()}").hex
        request = pb.ExecuteRequest(
            kind=pb.ExecuteRequest.REBALANCE,
            trigger_source="scheduler",
            command_id=command_id,
            supplement_step_id=step_id,
        )
        try:
            # terminate 等待的是本次受理，不得等待常驻调度协程。
            await asyncio.create_task(accept(r, request, schedule_revision=self.revision))
        except Busy:
            # 有新的手动任务抢先占位时仍保留到期点。配置失效时等待主管通知重载。
            return not (r.task or r.terminating or r.slot.locked())
        return True
