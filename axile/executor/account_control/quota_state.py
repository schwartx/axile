"""同一账户运行时的额度总量与调度队列，独立于各上下文的审计增量。"""

from __future__ import annotations

from _thread import RLock as RLockType
from collections.abc import Callable
from dataclasses import dataclass, field, replace
from threading import RLock

from axile.common.trade_channel import TradeChannel
from axile.server._native import _core


@dataclass(frozen=True)
class AccountControlQueuedRequest:
    """同一额度状态内按优先级和入队顺序调度的请求。"""

    seq: int
    priority: int
    operation: str
    symbol: str | None
    entered_at_ms: int


@dataclass
class AccountControlQuotaState:
    """同一进程内账户操作共用的绝对计数，不用于生成落库增量。

    Notes
    -----
    宿主须在 guard 的首个操作前绑定本状态。所有放行在同一锁内检查并预占，
    各 guard 仍只导出自己的审计增量。后续上下文读取的数据库基线可能已经包含
    本状态计入的操作，因此按桶取较大值补齐基线，不能把持久化总量再次相加。
    """

    lock: RLockType = field(default_factory=RLock, repr=False)
    identity: tuple[int, TradeChannel] | None = None
    quota: _core.Quota = field(default_factory=_core.Quota)
    signals: dict[int, Callable[[], None]] = field(default_factory=dict)
    monitor_waits: dict[int, dict[str, object]] = field(default_factory=dict)

    def bind(self, account_id: int, channel: TradeChannel) -> None:
        """拒绝把不同账户或渠道的额度状态混用。"""
        identity = account_id, channel
        if self.identity is not None and self.identity != identity:
            raise ValueError("共享额度状态不能跨账户或渠道复用")
        self.identity = identity

    def snapshot(self) -> AccountControlQuotaState:
        """调用方持锁冻结展示数据，不复制任何可唤醒的请求。"""
        return replace(
            self, lock=RLock(), quota=self.quota.snapshot(), signals={}, monitor_waits=dict(self.monitor_waits)
        )
