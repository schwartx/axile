"""账户账本的渠道转换与执行唤醒。"""

from __future__ import annotations

from collections.abc import Callable, Iterator
from contextlib import contextmanager
from copy import deepcopy
from datetime import UTC, datetime
from threading import Event, RLock
from typing import Any

from axile.executor.account_activity import ActivityAdapter
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.server._native._trading import AccountAssets, Order, PositionQuantities, Trade


class AccountRevisionChanged(RuntimeError):
    """查询期间账户已经更新，本次资金不能配给新持仓。"""


def _metadata(row: tuple | None) -> dict[str, Any]:
    if row is None:
        return {}
    execution, intent, parent, side, (symbol, context) = row
    audit = deepcopy(context)
    if execution is not None:
        audit["execution_id"] = execution
    return {
        "symbol": symbol,
        "intent_id": intent,
        "parent_order_id": parent,
        "position_side": side,
        "audit_context": audit,
    }


class LedgerAdapter:
    """负责渠道调用和执行唤醒，交易事实由 AccountLedger 持有。"""

    def __init__(self, wake_execution: Callable[[], None] | None = None) -> None:
        from axile.server._native._trading import AccountLedger

        self.ledger = AccountLedger(clock_now_iso(tz=UTC))
        self.control_lock = RLock()
        self.control_signals: dict[int, Event] = {}
        self.activity = ActivityAdapter(self.ledger)
        self._wake_execution = wake_execution
        self.on_change: Callable[[], None] | None = None
        self.on_audit: Callable[[list[tuple[Order, Any]]], None] | None = None
        self.on_reconciled: Callable[[Order], None] | None = None
        self.on_order_snapshot: Callable[[list[Order]], None] | None = None

    @property
    def execution(self) -> str | None:
        """返回当前占用账本的执行编号。"""
        return self.ledger.execution

    @property
    def interruption(self) -> str | None:
        """返回账本要求中止执行的原因。"""
        return self.ledger.interruption

    @property
    def complete(self) -> bool:
        """委托同步是否已完整覆盖当前连接。"""
        return self.ledger.complete

    @property
    def error(self) -> str | None:
        """返回最近的委托同步错误。"""
        return self.ledger.error

    def end_execution(self) -> None:
        """结束本轮归属，保留待恢复证据。"""
        self.ledger.end_execution()

    def require_execution(self, execution: str | None) -> None:
        """检查调用者是否仍持有本次执行。"""
        self.ledger.require_execution(execution)

    @contextmanager
    def sending(self, symbol: str, reservation: int | None) -> Iterator[None]:
        """标记渠道发送窗口，退出时处理尚未归属的回报。"""
        execution = self.ledger.begin_send(symbol, reservation)
        try:
            yield
        finally:
            self.notify(self.ledger.end_send(symbol, execution))

    def notify(self, interrupted: bool) -> None:
        """账本判定中断时唤醒等待中的执行。"""
        if interrupted and self._wake_execution:
            self._wake_execution()
        if (notify := self.on_change) is not None:
            notify()

    def deliver(self, effects: tuple[bool | None, list[tuple[Order, Any]] | None]) -> None:
        """只交付账本已领取的审计任务和已发生的状态变化。"""
        wake, tasks = effects
        if tasks and self.on_audit is not None:
            self.on_audit(tasks)
        if wake is not None:
            self.notify(wake)

    def invalidate(self, message: str) -> None:
        """标记委托快照需要重新同步。"""
        self.ledger.invalidate_orders(message)
        self.notify(False)

    def disconnect(self, message: str) -> None:
        """清除连接级数据，保留跨连接恢复约束。"""
        self.ledger.disconnect(message, clock_now_iso(tz=UTC))
        with self.control_lock:
            for event in self.control_signals.values():
                event.set()
        self.notify(False)

    def trade(
        self,
        trade: Trade,
        unit: float | None,
        *,
        cash_stock: bool,
        require_close_split: bool,
        order: Order | None = None,
    ) -> bool:
        """提交单笔成交，仅首次交付时返回真。"""
        delivered, effects = self.ledger.record_trade(
            trade,
            (unit, cash_stock, require_close_split),
            (order, clock_now_iso(tz=UTC)) if order is not None else None,
        )
        self.deliver(effects)
        return delivered

    def remember_assets(
        self,
        assets: AccountAssets,
        execution: str | None,
        *,
        revision: int | None = None,
        confirmed: list[Trade] | None = None,
        ctp: tuple | None = None,
        trading_day: str | None = None,
    ) -> AccountAssets:
        """将同一观测时点的资产、持仓和成交交给账本采纳。"""
        if not self.ledger.install_assets(
            assets,
            trading_day,
            (execution, revision),
            confirmed,
            ctp,
        ):
            raise AccountRevisionChanged("账户执行已开始或委托成交未对齐，无法采纳本次快照")
        return assets

    def check_submission(self, symbol: str) -> None:
        """在交给渠道前核对当前品种的下单条件。"""
        self.ledger.check_submission(symbol)

    @property
    def basis_current(self) -> bool:
        """最近观测是否仍对应当前账本版本。"""
        return self.ledger.basis_current

    def read_position(self, symbol: str, execution: str | None) -> PositionQuantities | None:
        """读取本次执行中指定品种的持仓和可用量。"""
        return self.ledger.execution_position(symbol, execution)

    def read_assets(self, symbol: str | None = None, *, execution: str | None = None) -> AccountAssets:
        """为资产查询接口投影账本当前状态。"""
        return self.ledger.read_assets(symbol, execution)

    def refresh_cash(
        self,
        revision: int,
        total: float,
        available: float,
        *,
        trading_day: str = "",
        commission: float | None = None,
        commission_currency: str | None = None,
        cash_balance: tuple[float | None, float | None] | None = None,
        raw: str = "",
    ) -> AccountAssets:
        """资金与对应的核对字段按同一账户版本更新。"""
        stamp = clock_now_iso(tz=UTC)
        update = (
            (stamp, datetime.fromisoformat(stamp).timestamp() * 1000),
            raw,
            trading_day,
            commission,
            commission_currency,
            cash_balance,
        )
        row = self.ledger.refresh_cash(revision, (total, available), update)
        if row is None:
            raise AccountRevisionChanged("资金查询期间委托或成交发生变化，请重新读取账户")
        return row

    def idle_version(self) -> int | None:
        """无未决委托时返回可用于同步的版本。"""
        return self.ledger.idle_version()

    def begin_sync(self) -> int:
        """记录查询开始时的委托版本以辨识迟到结果。"""
        return self.ledger.order_version

    def submitted(self, symbol: str, token: int | None, order: Order) -> None:
        """将发送回执绑定到本轮预留。"""
        self.deliver(self.ledger.submitted(symbol, token, order, clock_now_iso(tz=UTC)))

    def apply(
        self,
        order: Order,
        *,
        queried: bool = False,
        closing: bool | None = None,
        watermark: int | None = None,
    ) -> bool:
        """提交一条回报，返回账本是否采纳。"""
        accepted, effects = self.ledger.report(order, closing, queried, clock_now_iso(tz=UTC), watermark)
        self.deliver(effects)
        return accepted

    def confirm(
        self, key: tuple[str, str], report: Order | None, watermark: int, *, project: bool
    ) -> tuple[Order | None, bool]:
        """合并查询事实，调用方仅在对外查询或交付渠道回执时需要订单对象。"""
        accepted, terminal, repair, effects = self.ledger.confirm_order(
            key, report, watermark, clock_now_iso(tz=UTC), project or self.on_reconciled is not None
        )
        if accepted and report is not None and self.on_order_snapshot is not None:
            self.on_order_snapshot([report])
        self.deliver(effects)
        if terminal is not None and self.on_reconciled is not None:
            self.on_reconciled(terminal)
        return terminal, repair

    def replace(
        self,
        orders: list[Order],
        watermark: int,
        *,
        drop_missing: bool = False,
        symbol: str | None = None,
    ) -> list[int]:
        """按查询起始版本合并委托，交付已采纳行的下标。"""
        accepted, effects = self.ledger.reconcile_orders(orders, watermark, drop_missing, symbol, clock_now_iso(tz=UTC))
        if self.on_order_snapshot is not None:
            self.on_order_snapshot([orders[i] for i in accepted])
        self.deliver(effects)
        return accepted

    def pending(self, symbol: str | None) -> list[Order]:
        """投影指定范围内尚在挂单的委托。"""
        return self.ledger.pending(symbol)

    @property
    def snapshot_version(self) -> int:
        """委托和成交都会更新监控视图，柜台查询水位只跟踪委托。"""
        return self.ledger.order_snapshot_version

    def snapshot(self) -> dict[str, Any]:
        """返回挂单、最近终态和同步进度。"""
        active, resolved, complete, error, version, sampled = self.ledger.order_snapshot()
        return {
            "data": active,
            "resolved": resolved,
            "complete": complete,
            "error": error,
            "version": version,
            "sampled_at": sampled,
        }

    def known_symbols(self) -> list[str]:
        """列出账本已知的委托品种。"""
        return self.ledger.known_symbols()

    def terminal_order(self, symbol: str, order_id: str) -> Order | None:
        """读取已确认终态的委托。"""
        return self.ledger.terminal_order((symbol, order_id))

    def claim_terminal(self, order: Order) -> tuple[str | None, dict, Order] | None:
        """领取基于账本最新成交证据的终态审计及其原执行上下文。"""
        claim = self.ledger.claim_terminal(order)
        if claim is None:
            return None
        execution, metadata, terminal = claim
        return execution, _metadata(metadata), terminal

    def remember_metadata(self, order_id: str, metadata: dict[str, Any]) -> Order | None:
        """按品种和委托号冻结审计归属，动态上下文不经过 JSON。"""
        context = deepcopy(metadata.get("audit_context") or {})
        symbol = str(metadata.get("symbol") or "")
        return self.ledger.remember_metadata(
            (symbol, order_id),
            (
                context.pop("execution_id", None),
                metadata.get("intent_id"),
                metadata.get("parent_order_id"),
                metadata.get("position_side"),
                (symbol, context),
            ),
        )

    def metadata(self, order_id: str, symbol: str | None = None) -> dict[str, Any]:
        """按品种与订单编号查询渠道标识。"""
        return _metadata(self.ledger.metadata(order_id, symbol))
