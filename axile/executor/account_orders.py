"""跨 execution 保存账户委托；读取快照只访问内存。"""

from __future__ import annotations

from collections import OrderedDict
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from copy import deepcopy
from dataclasses import replace
from threading import RLock
from typing import Any

from axile.common.serialization import copy_data
from axile.executor.account_activity import AccountActivityBook
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.executor.constants.order_status import OrderStatus
from axile.executor.models.unified_account_assets import (
    Position,
    PositionDirection,
    PositionQuantities,
    UnifiedAccountAssets,
    is_degraded_snapshot_source,
)
from axile.executor.models.unified_order import OrderDirection, TradeRecord, UnifiedOrder
from axile.executor.order_observation import merge_order

type FillSide = tuple[bool, bool, float | None]
type ConfirmedFill = tuple[str, str, str, str, float, tuple[bool, bool]]


def confirmed_fill(trade: TradeRecord, side: FillSide | None) -> ConfirmedFill:
    """查询与回调使用同一个交易所、合约和成交编号。"""
    if side is None:
        raise ValueError("无法核对成交的持仓方向和开平")
    return (
        trade.symbol,
        trade.order_id,
        str(trade.extra.get("exchange_id") or ""),
        trade.trade_id.strip(),
        trade.trade_volume,
        (side[0], side[1]),
    )


class AccountRevisionChanged(RuntimeError):
    """查询期间账户已经更新，本次资金不能配给新持仓。"""


class AccountOrderBook:
    """合并完整查询与并发回报，保留有限终态以拒绝迟到的活跃状态。"""

    def __init__(self, wake_execution: Callable[[], None] | None = None) -> None:
        from axile.server._native._simulation import AccountLedger

        self.ledger = AccountLedger()
        self._assets: UnifiedAccountAssets | None = None
        self._assets_revision = -1
        self._positions_revision = -1
        self._positions: dict[str | None, list[Position]] = {}
        self.execution: str | None = None
        self.interruption: str | None = None
        self._wake_execution = wake_execution
        self._submitted: set[tuple[str, str]] = set()
        self._sending: dict[str, int] = {}
        self._unclaimed: set[tuple[str, str]] = set()
        self.activity = AccountActivityBook()
        self._lock = RLock()
        self._orders: OrderedDict[tuple[str, str], UnifiedOrder] = OrderedDict()
        self._terminal_keys: OrderedDict[tuple[str, str], None] = OrderedDict()
        self._changed: dict[tuple[str, str], int] = {}
        self._metadata: OrderedDict[tuple[str, str], dict[str, Any]] = OrderedDict()
        self.version = 0
        self._invalidated_at = 0
        self._baseline_version = 0
        self.complete = False
        self.error: str | None = "账户委托尚未同步"
        self.sampled_at = clock_now_iso()

    def end_execution(self) -> None:
        """只释放本轮归属，保留账户事实和成交去重记录。"""
        with self._lock:
            self.execution = self.interruption = None
            self._submitted.clear()
            self._sending.clear()
            self._unclaimed.clear()

    def require_execution(self, execution: str | None) -> None:
        """拒绝已结束、被替换或已受外部交易影响的执行。"""
        if self.execution != execution:
            raise RuntimeError("账户执行已切换，禁止继续使用旧会话")
        if self.interruption:
            raise RuntimeError(self.interruption)

    def register_submission(self, symbol: str, order_id: str) -> None:
        """登记本轮原生订单号，允许回调先于 SDK 返回。"""
        with self._lock:
            if self.execution:
                key = (symbol, order_id)
                self._submitted.add(key)
                self._unclaimed.discard(key)

    def reject_submission(self, symbol: str, order_id: str) -> None:
        """仅同步明确拒绝时解除归属。"""
        with self._lock:
            self._submitted.discard((symbol, order_id))

    def owns_order(self, symbol: str, order_id: str) -> bool:
        """补单只允许引用本轮委托。"""
        with self._lock:
            return (symbol, order_id) in self._submitted

    @contextmanager
    def sending(self, symbol: str) -> Iterator[None]:
        """部分 SDK 在返回订单号前同步回调，等发送返回后再判定归属。"""
        with self._lock:
            execution = self.execution
            if execution:
                self.require_execution(execution)
                self._sending[symbol] = self._sending.get(symbol, 0) + 1
        try:
            yield
        finally:
            with self._lock:
                if execution and self.execution == execution:
                    self._sending[symbol] -= 1
                    if not self._sending[symbol]:
                        del self._sending[symbol]
                        for key in self._unclaimed:
                            if key[0] == symbol:
                                self._external(key)
                                break

    def _external(self, key: tuple[str, str]) -> None:
        if not self.execution or self.interruption or key in self._submitted:
            return
        if key[0] in self._sending:
            self._unclaimed.add(key)
            return
        self.interruption = f"检测到本轮之外的委托或成交 {key[0]} {key[1]}，停止调仓"
        if self._wake_execution:
            self._wake_execution()

    def invalidate(self, message: str) -> None:
        """断线或恢复期间保留最后已知委托，但撤销完整性。"""
        with self._lock:
            if not self.complete and self.error == message:
                return
            self.ledger.invalidate()
            self.complete, self.error = False, message
            self.version += 1
            self._invalidated_at = self.version

    def disconnect(self, message: str) -> None:
        """旧连接的成交去重集合、挂单和资产基准不能跨连接复用。"""
        with self._lock:
            self.ledger.disconnect()
            self._assets = None
            self._positions.clear()
            self.end_execution()
            self._orders.clear()
            self._terminal_keys.clear()
            self._changed.clear()
            self.complete, self.error = False, message
            self.version += 1
            self._invalidated_at = self._baseline_version = self.version

    def trade(
        self,
        trade: TradeRecord,
        side: tuple[bool, bool, float | None] | None,
        unit: float | None,
        *,
        freeze_open: bool,
        require_close_split: bool,
    ) -> bool:
        """只在首次收到明细时通知算法，持仓更新在通知前完成。"""
        identity = trade.trade_id.strip()
        exchange = str(trade.extra.get("exchange_id") or "")
        with self._lock:
            if not identity or not trade.order_id:
                self.ledger.invalidate()
                return False
            revision = self.ledger.revision
            delivered = self.ledger.trade(
                (trade.symbol, trade.order_id),
                (exchange, identity),
                (trade.trade_volume, trade.trade_price),
                side,
                unit,
                freeze_open=freeze_open,
                require_close_split=require_close_split,
            )
            if delivered and revision != self.ledger.revision:
                self._external((trade.symbol, trade.order_id))
            return delivered

    @contextmanager
    def _snapshot_update(self) -> Iterator[None]:
        with self._lock:
            if self.execution is not None:
                raise AccountRevisionChanged("执行期间禁止覆盖账户持仓基准")
            yield

    def observe_assets(
        self,
        assets: UnifiedAccountAssets,
        execution: str | None,
        *,
        revision: int,
        rows: list[tuple],
        confirmed: list[ConfirmedFill] | None,
    ) -> UnifiedAccountAssets:
        """SDK 查询跨越回报时丢弃整次观测，避免新仓配旧资金。"""
        with self._snapshot_update():
            if revision != self.ledger.revision or not self.ledger.sync(
                (assets.total_asset, assets.available_cash), rows, confirmed=confirmed
            ):
                raise RuntimeError("账户查询与委托或成交回报未对齐，请重新读取账户")
            return self._remember_assets(assets, execution, None)

    def remember_assets(
        self, assets: UnifiedAccountAssets, execution: str | None, *, revision: int | None = None
    ) -> UnifiedAccountAssets:
        """缓存原生字段供审计，柜台资金与可交易数量由账本给出。"""
        with self._snapshot_update():
            return self._remember_assets(assets, execution, revision)

    def _remember_assets(
        self, assets: UnifiedAccountAssets, execution: str | None, revision: int | None
    ) -> UnifiedAccountAssets:
        if not self.ledger.readable():
            raise RuntimeError("账户账本尚未核清，无法使用本次快照")
        snapshot = copy_data(assets, deep=True)
        if revision is not None and revision != self.ledger.revision:
            raise RuntimeError("账户快照已被新回报更新，请重新读取账户")
        self._assets = snapshot
        self._positions = {None: snapshot.positions}
        for pos in snapshot.positions:
            self._positions.setdefault(pos.symbol, []).append(pos)
        self._assets_revision = self.ledger.revision if revision is None else revision
        self.execution = execution
        return assets

    @property
    def basis(self) -> UnifiedAccountAssets | None:
        """估值只读取已安装的柜台元数据，持仓与成交仍由账本提供。"""
        return self._assets

    def check_submission(self, symbol: str) -> None:
        """发送前核对当前品种，CTP 在原生发送锁内另行占用补单额度。"""
        if self.interruption:
            raise RuntimeError(self.interruption)
        if (self.execution or self._assets is not None) and not self.ledger.readable(symbol):
            raise RuntimeError("账户持仓与成交尚未核清，已阻断本次下单")

    @property
    def basis_current(self) -> bool:
        """柜台明细是否仍对应当前账本。"""
        return self._assets is not None and self._assets_revision == self.ledger.revision

    def read_position(self, symbol: str, execution: str | None) -> PositionQuantities | None:
        """执行身份和数量在同一把账户锁下读取，降级快照不能视为空仓。"""
        with self._lock:
            if execution is None:
                raise RuntimeError("当前执行未绑定账户")
            self.require_execution(execution)
            if self._assets is None or is_degraded_snapshot_source(self._assets.source):
                return None
            return PositionQuantities(*self.ledger.position_quantities(symbol))

    def read_assets(self, symbol: str | None = None, *, execution: str | None = None) -> UnifiedAccountAssets:
        """资金按整户返回，持仓和市值按指定品种返回；省略品种时读取整户。"""
        with self._lock:
            if execution is not None:
                self.require_execution(execution)
            elif self.interruption:
                raise RuntimeError(self.interruption)
            basis = self._assets
            revision = self.ledger.revision
            current = self._assets_revision == revision
            if not current and self._positions_revision != revision:
                self._positions.clear()
                self._positions_revision = revision
            rebuild = not current and symbol not in self._positions
            rows = self.ledger.positions(symbol) if rebuild else None
            readable = rows is not None if rebuild else self.ledger.readable(symbol)
            if basis is None or not readable:
                raise RuntimeError("账户持仓与成交尚未核清，禁止按旧快照执行")
            if rows is not None:
                self._positions[symbol] = [_position(row) for row in rows]
            positions = self._positions.get(symbol, ())
            total, available = self.ledger.cash

        # 缓存中的持仓列表不原地修改，可在锁外复制。
        assets = replace(
            basis,
            total_asset=total,
            available_cash=available,
            extra=deepcopy(basis.extra),
            positions=[_copy_position(pos, current) for pos in positions],
        )
        if symbol is not None or not current:
            assets.market_value = assets.get_total_position_value()
        return assets

    def refresh_cash(self, revision: int, total: float, available: float) -> UnifiedAccountAssets:
        """阶段收尾只刷新资金。跨越委托或成交的资金查询不能配给新持仓。"""
        with self._lock:
            if revision != self.ledger.revision:
                raise AccountRevisionChanged("资金查询期间委托或成交发生变化，请重新读取账户")
            assets = self.read_assets()
            self.ledger.cash = (total, available)
            if self._assets_revision == revision:
                self._assets_revision = self.ledger.revision
            assets.total_asset, assets.available_cash = total, available
            assets.update_time = clock_now_iso()
            return assets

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

    def _observe(self, order: UnifiedOrder, *, queried: bool, closing: bool | None = None) -> bool:
        if order.status == OrderStatus.UNKNOWN:
            previous = self._orders.get((order.symbol, order.order_id))
            return previous is None or (not previous.is_completed() and order.filled_volume >= previous.filled_volume)
        if closing is None and order.extra.get("offset") in {"CLOSE", "CLOSETODAY", "CLOSEYESTERDAY"}:
            closing = order.direction == OrderDirection.SELL
        if order.extra.get("channel_type") == "gm" and order.direction == OrderDirection.SELL:
            closing = True
        return self.ledger.order(
            (order.symbol, order.order_id),
            order.volume,
            order.filled_volume,
            order.is_completed(),
            order.status == OrderStatus.CANCELED,
            closing,
            queried=queried,
        )

    def apply(
        self, order: UnifiedOrder, *, queried: bool = False, closing: bool | None = None, submitted: bool = False
    ) -> bool:
        """应用原生回报，返回是否接纳；累计成交和终态回退时返回 False。"""
        with self._lock:
            key = order.symbol, order.order_id
            previous = self._orders.get(key)
            if submitted:
                self.register_submission(*key)
            revision = self.ledger.revision
            # 原生调用返回前可能已经收到真实回报，不能再用本地受理覆盖。
            if submitted and order.status == OrderStatus.SUBMITTED:
                if previous is not None:
                    return False
            elif not self._observe(order, queried=queried, closing=closing):
                return False
            if not submitted and revision != self.ledger.revision:
                # 快照已覆盖的历史成交随后补到委托终态，不算本轮新增交易。
                increased = order.filled_volume > (previous.filled_volume if previous else 0)
                if not order.is_completed() or (increased and not (queried and self.ledger.order_ready(key))):
                    self._external(key)
            value = merge_order(previous, order)
            completed = value.is_completed()
            if value == previous:
                return True
            self.version += 1
            self.sampled_at = clock_now_iso()
            self._orders[key] = value
            self.activity.observe_order(value)
            self._orders.move_to_end(key)
            self._changed[key] = self.version
            if completed:
                self._terminal_keys[key] = None
                self._terminal_keys.move_to_end(key)
                self._trim()
            return True

    def replace(self, orders: list[UnifiedOrder], watermark: int, *, drop_missing: bool = False) -> None:
        """安装完整基线；重放查询期间的回报，缺失旧挂单保持未知。"""
        with self._lock:
            if watermark < self._baseline_version:
                return
            incoming = {(order.symbol, order.order_id): order for order in orders}
            for key, previous in list(self._orders.items()):
                if (
                    self._changed.get(key, 0) > watermark
                    or previous.is_completed()
                    or key in incoming
                    and previous.filled_volume > incoming[key].filled_volume
                ):
                    incoming[key] = previous
                elif key not in incoming:
                    if drop_missing:
                        self.ledger.forget_order(key)
                    else:
                        incoming[key] = copy_data(previous, update={"status": OrderStatus.UNKNOWN}, deep=True)
            self._orders = OrderedDict(
                (key, merge_order(self._orders.get(key), value)) for key, value in incoming.items()
            )
            self._terminal_keys = OrderedDict.fromkeys(
                key for key, order in self._orders.items() if order.is_completed()
            )
            for order in self._orders.values():
                self._observe(order, queried=True)
                self.activity.observe_order(order)
            if self._invalidated_at <= watermark:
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
            self.ledger.forget_order(key)
            self._changed.pop(key, None)


def _copy_position(pos: Position, native: bool) -> Position:
    if native:
        return replace(pos, extra=deepcopy(pos.extra))
    # _position 生成的明细只有 position_attributes 是嵌套字典。
    extra = pos.extra.copy()
    extra["position_attributes"] = extra["position_attributes"].copy()
    return replace(pos, extra=extra)


def _position(row: tuple) -> Position:
    symbol, long, volume, today, cost, frozen = row
    side = "long" if long else "short"
    return Position(
        symbol=symbol,
        direction=PositionDirection.LONG if long else PositionDirection.SHORT,
        volume=volume,
        available_volume=max(0.0, volume - frozen),
        market_value=None,
        extra={
            f"{side}_td": today,
            f"{side}_yd": None if today is None else volume - today,
            "position_attributes": {"today_volume": today, "position_cost": cost, "frozen": frozen},
        },
    )
