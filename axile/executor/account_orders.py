"""跨 execution 保存账户委托；读取快照只访问内存。"""

from __future__ import annotations

from collections import OrderedDict
from copy import deepcopy
from threading import RLock
from typing import Any

from axile.common.serialization import copy_data
from axile.executor.account_activity import AccountActivityBook
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.executor.models.unified_order import UnifiedOrder
from axile.executor.order_observation import merge_order


class AccountOrderBook:
    """合并完整查询与并发回报，保留有限终态以拒绝迟到的活跃状态。"""

    def __init__(self) -> None:
        self.activity = AccountActivityBook()
        self._lock = RLock()
        self._orders: OrderedDict[tuple[str, str], UnifiedOrder] = OrderedDict()
        self._terminal_keys: OrderedDict[tuple[str, str], None] = OrderedDict()
        self._changed: dict[tuple[str, str], int] = {}
        self._active: dict[str, dict[str, UnifiedOrder]] = {}
        self._metadata: OrderedDict[tuple[str, str], dict[str, Any]] = OrderedDict()
        self.version = 0
        self._conflicted: set[tuple[str, str]] = set()
        self._invalidated_at = 0
        self._baseline_version = 0
        self.complete = False
        self.error: str | None = "账户委托尚未同步"
        self.sampled_at = clock_now_iso()

    def invalidate(self, message: str) -> None:
        """断线或恢复期间保留最后已知委托，但撤销完整性。"""
        with self._lock:
            if not self.complete and self.error == message:
                return
            self.complete, self.error = False, message
            self.version += 1
            self._invalidated_at = self.version

    def idle_version(self) -> int | None:
        """仅当已取得完整基线、所有委托均已终结时返回版本。"""
        with self._lock:
            if self.complete and len(self._orders) == len(self._terminal_keys):
                return self.version
            return None

    def begin_sync(self) -> int:
        """记录查询开始水位；后到的回报在查询完成时仍优先保留。"""
        with self._lock:
            return self.version

    def active_for_symbol(self, symbol: str) -> list[UnifiedOrder]:
        """只投影当前品种的非终态（含未知），不缓存成交均价，不作为已撤单证明。"""
        with self._lock:
            active = self._active.get(symbol)
            if not active:
                return []
            projected, _ = self.activity.enrich_orders(list(active.values()))
            return projected

    @staticmethod
    def _conflicts(old: UnifiedOrder, new: UnifiedOrder) -> bool:
        if old.direction != new.direction or old.volume != new.volume:
            return True
        for field in ("account_id", "trading_day", "session_id", "exchange_order_id", "cl_ord_id"):
            a, b = old.extra.get(field), new.extra.get(field)
            if a not in (None, "") and b not in (None, "") and str(a) != str(b):
                return True
        if old.is_completed() and not new.is_completed() and new.filled_volume > old.filled_volume:
            return True
        return old.is_completed() and new.is_completed() and old.status != new.status

    def apply(self, order: UnifiedOrder) -> bool:
        """应用原生回报，返回是否接纳；累计成交和终态回退时返回 False。"""
        with self._lock:
            key = order.symbol, order.order_id
            previous = self._orders.get(key)
            value = merge_order(previous, order)
            completed = value.is_completed()
            if previous is not None:
                if self._conflicts(previous, value):
                    self._conflicted.add(key)
                    self.invalidate("委托身份或终态冲突，请重新核对")
                    return False
                if key in self._terminal_keys and not completed:
                    return False
                if value.filled_volume < previous.filled_volume:
                    return False
                if value == previous:
                    return True
            self.version += 1
            self.sampled_at = clock_now_iso()
            self._orders[key] = value
            self.activity.observe_order(value)
            self._orders.move_to_end(key)
            self._changed[key] = self.version
            if completed:
                active = self._active.get(order.symbol)
                if active is not None:
                    active.pop(order.order_id, None)
                    if not active:
                        del self._active[order.symbol]
                self._terminal_keys[key] = None
                self._terminal_keys.move_to_end(key)
                self._trim()
            else:
                active = self._active.setdefault(order.symbol, {})
                active.pop(order.order_id, None)
                active[order.order_id] = value
            return True

    def replace(self, orders: list[UnifiedOrder], watermark: int, *, drop_missing: bool = False) -> None:
        """安装完整基线；重放查询期间的回报，缺失旧挂单保持未知。"""
        with self._lock:
            if watermark < self._baseline_version:
                return
            incoming: dict[tuple[str, str], UnifiedOrder] = {}
            for order in orders:
                key = (order.symbol, order.order_id)
                prior = incoming.get(key)
                if prior is not None:
                    if self._conflicts(prior, order):
                        self._conflicted.add(key)
                        self.invalidate("全量委托快照含冲突身份或终态")
                        return
                    if prior.filled_volume > order.filled_volume or (prior.is_completed() and not order.is_completed()):
                        continue
                incoming[key] = order
            for key, previous in list(self._orders.items()):
                newer = incoming.get(key)
                if newer is not None and self._conflicts(previous, newer):
                    self._conflicted.add(key)
                    self.invalidate("委托身份或终态冲突，请重新核对")
                    return
                # 回调优先，但不得吞掉同一终态的更大累计成交，也不得恢复旧挂单。
                higher_terminal = (
                    newer is not None and newer.is_completed() and newer.filled_volume > previous.filled_volume
                )
                if not higher_terminal and (
                    self._changed.get(key, 0) > watermark
                    or previous.is_completed()
                    or (newer is not None and previous.filled_volume > newer.filled_volume)
                ):
                    incoming[key] = previous
                elif key not in incoming and not drop_missing:
                    incoming[key] = copy_data(previous, update={"status": "状态未知"}, deep=True)
            self._orders = OrderedDict(
                (key, merge_order(self._orders.get(key), value)) for key, value in incoming.items()
            )
            self._terminal_keys = OrderedDict.fromkeys(
                key for key, order in self._orders.items() if order.is_completed()
            )
            self._active.clear()
            for order in self._orders.values():
                if not order.is_completed():
                    self._active.setdefault(order.symbol, {})[order.order_id] = order
                self.activity.observe_order(order)
            if self._invalidated_at <= watermark:
                # 只有新查询中明确返回同一身份的终态才解除冲突，缺席不能证明已结单。
                self._conflicted.difference_update((o.symbol, o.order_id) for o in orders if o.is_completed())
                if not self._conflicted:
                    self.complete, self.error = True, None
            self.version += 1
            self._baseline_version = self.version
            self._changed = {key: self._changed.get(key, self.version) for key in self._orders}
            self.sampled_at = clock_now_iso()
            self._trim()

    def snapshot(self) -> dict[str, Any]:
        """复制订单与可信状态，不调用渠道、guard 或执行期 runtime。"""
        with self._lock:
            active = [order for order in self._orders.values() if not order.is_completed()]
            terminal = [order for order in self._orders.values() if order.is_completed()]
            projected, trade_version = self.activity.enrich_orders(active + terminal[-512:])
            active_count = len(active)
            active = projected[:active_count]
            complete = self.complete and all(order.is_active() for order in active)
            return {
                "data": active,
                "resolved": projected[active_count:],
                "complete": complete,
                "error": self.error,
                "version": self.version + trade_version,
                "sampled_at": self.sampled_at,
            }

    def known_symbols(self) -> list[str]:
        """只读缓存内非终态订单的品种，用于有界采集兴趣，不证明订单状态。"""
        with self._lock:
            if len(self._orders) > 8192:
                raise ValueError("replay_interest_budget")
            symbols = sorted({order.symbol for order in self._orders.values() if not order.is_completed()})
            if len(symbols) > 4096:
                raise ValueError("replay_interest_budget")
            return symbols

    def terminal_order(self, symbol: str, order_id: str) -> UnifiedOrder | None:
        """读取指定订单已观察到的终态。"""
        with self._lock:
            if (symbol, order_id) in self._conflicted:
                return None
            order = self._orders.get((symbol, order_id))
            return copy_data(order, deep=True) if order is not None and order.is_completed() else None

    def remember_metadata(self, order_id: str, metadata: dict[str, Any]) -> None:
        """保留订单的执行归属，执行结束后的回报仍可关联原 execution。"""
        with self._lock:
            key = str(metadata.get("symbol") or ""), order_id
            if self._metadata.get(key) != metadata:
                self.version += 1
            self._metadata[key] = deepcopy(metadata)
            self._metadata.move_to_end(key)
            while len(self._metadata) > 4096:
                self._metadata.popitem(last=False)

    def metadata(self, order_id: str, symbol: str | None = None) -> dict[str, Any]:
        """读取订单归属，不创建新的 execution runtime。"""
        with self._lock:
            if symbol is not None:
                value = self._metadata.get((symbol, order_id))
                if value is not None:
                    return deepcopy(value)
            values = [value for key, value in self._metadata.items() if key[1] == order_id]
            if len(values) != 1 or symbol is not None and values[0].get("symbol") not in {None, "", symbol}:
                return {}
            return deepcopy(values[0])

    def _trim(self) -> None:
        while len(self._terminal_keys) > 4096:
            key, _ = self._terminal_keys.popitem(last=False)
            del self._orders[key]
            self._changed.pop(key, None)
