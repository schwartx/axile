"""跨算法测试复用的轻量执行器与时钟替身。"""

from __future__ import annotations

import threading


class ClockStub:
    """以推进逻辑时间代替真实等待。"""

    def __init__(self) -> None:
        self.current = 0.0

    def monotonic(self) -> float:
        """返回仿真计时值。"""
        return self.time()

    def time(self) -> float:
        return self.current

    def sleep(self, seconds: float) -> None:
        self.current += seconds

    async def wait_execution(self, event, wake, pending):
        """推进交易时钟到下一次唤醒。"""
        if pending or wake is None:
            await event.wait()
            return
        self.current = max(self.current, wake)

    def event_wait(self, event: threading.Event, timeout: float) -> bool:
        if event.is_set():
            return True
        self.current += timeout
        return event.is_set()
