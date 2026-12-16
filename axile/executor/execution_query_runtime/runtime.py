"""同一执行内仅合并在途请求，完成后释放结果。"""

from collections.abc import Callable
from concurrent.futures import Future
from threading import Lock
from typing import cast

from axile.executor.account_orders import LedgerAdapter
from axile.executor.algorithms.utils.clock import clock_monotonic, get_default_clock
from axile.executor.models.unified_order import TradeRecord, UnifiedOrder


class ExecutionQueryRuntime:
    """只合并同一执行内同时发起的渠道查询。"""

    def __init__(
        self,
        *,
        account: LedgerAdapter,
        fetch_pending_orders_snapshot: Callable[[], list[UnifiedOrder]] | None,
        fetch_pending_orders_by_symbol: Callable[[str], list[UnifiedOrder]],
        fetch_trades_snapshot: Callable[[], list[TradeRecord]] | None,
        fetch_trades_by_order: Callable[[str, str], list[TradeRecord]] | None,
    ) -> None:
        self._account = account
        self._clock = get_default_clock()
        self._orders = fetch_pending_orders_snapshot
        self._symbol_orders = fetch_pending_orders_by_symbol
        self._trades = fetch_trades_snapshot
        self._order_trades = fetch_trades_by_order
        self._lock = Lock()
        self._inflight: dict[tuple[str, ...], Future[object]] = {}

    def _share[T](self, key: tuple[str, ...], fetch: Callable[[], T]) -> T:
        with self._lock:
            future = self._inflight.get(key)
            leader = future is None
            if future is None:
                future = self._inflight[key] = Future[object]()
        if not leader:
            return cast(T, future.result())
        try:
            result = fetch()
            future.set_result(result)
            return result
        except BaseException as exc:
            future.set_exception(exc)
            raise
        finally:
            with self._lock:
                del self._inflight[key]

    def get_pending_orders_for_symbol(self, symbol: str) -> list[UnifiedOrder]:
        """同步后读取指定品种的挂单。"""
        self.refresh_pending_orders(symbol)
        return self._account.pending(symbol)

    def refresh_pending_orders(self, symbol: str) -> None:
        """按渠道查询范围将挂单写入账户账本。"""
        snapshot = self._orders
        scope = None if snapshot else symbol

        def refresh() -> None:
            watermark = self._account.begin_sync()
            started = clock_monotonic(self._clock)
            rows = snapshot() if snapshot else self._symbol_orders(symbol)
            self._account.replace(rows, watermark, symbol=scope, started=started)

        if snapshot and self._account.ledger.orders_fresh(clock_monotonic(self._clock)):
            return
        self._share(("orders", scope or "", str(self._account.ledger.invalidated_version)), refresh)

    def get_trades_for_order(self, symbol: str, order_id: str) -> list[TradeRecord]:
        """通过账户快照或按单查询取得指定委托的逐笔。"""
        if snapshot := self._trades:
            rows = self._share(("trades",), snapshot)
            return [row for row in rows if row.symbol == symbol and row.order_id == order_id]
        if fetch := self._order_trades:
            return list(self._share(("trades", symbol, order_id), lambda: fetch(symbol, order_id)))
        raise NotImplementedError("渠道未提供成交查询")
