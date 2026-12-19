"""单个唤醒点，每个实例在所属事件循环中串行运行。"""

import asyncio
from collections.abc import Awaitable, Callable
from datetime import datetime, timedelta

from loguru import logger

from axile.channels.schedule_clock import SCHEDULER_TIMEZONE
from axile.common.cron import Cron
from axile.executor.algorithms.utils.clock import clock_async_sleep, clock_now


class Scheduler:
    """等待最近的动作，配置变化或执行结束可提前唤醒。"""

    def __init__(self) -> None:
        self.changed = asyncio.Event()
        self.waiting_until: datetime | None = None

    async def _wait(self, deadline: datetime | None) -> None:
        if deadline is None:
            await self.changed.wait()
            return
        self.waiting_until = deadline
        delay = (deadline - clock_now(tz=deadline.tzinfo)).total_seconds()
        tasks = [asyncio.create_task(self.changed.wait()), asyncio.create_task(clock_async_sleep(max(0, delay)))]
        try:
            done, _ = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
            for task in done:
                task.result()
        finally:
            self.waiting_until = None
            for task in tasks:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)


class Periodic(Scheduler):
    """按 Cron 或固定间隔唤醒一个服务，合并过期点，最多迟到一秒。"""

    def __init__(self) -> None:
        super().__init__()
        self.rule: Cron | timedelta | None = None
        self.next_run: datetime | None = None

    def configure(self, rule: Cron | timedelta | None) -> None:
        """在事件循环中替换未来的计划，不打断正在运行的回调。"""
        now = clock_now(tz=SCHEDULER_TIMEZONE)
        self.rule = rule
        self.next_run = rule.next(now) if isinstance(rule, Cron) else now + rule if rule else None
        self.changed.set()

    async def run(self, callback: Callable[[], Awaitable[None]]) -> None:
        """提前推进下次触发时间，回调可以按业务需要重设它。"""
        while True:
            self.changed.clear()
            point, rule = self.next_run, self.rule
            now = clock_now(tz=SCHEDULER_TIMEZONE)
            if point is None or rule is None or point > now:
                await self._wait(point)
                continue
            if isinstance(rule, Cron):
                point = rule.latest_due(point, now)
                self.next_run = rule.next(point, exclusive=True)
            else:
                point += ((now - point) // rule) * rule
                self.next_run = point + rule
            if now - point <= timedelta(seconds=1):
                try:
                    await callback()
                except Exception:
                    logger.exception("定时任务执行失败 {}", callback)
