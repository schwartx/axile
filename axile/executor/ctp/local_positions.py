"""本轮柜台持仓基线和本程序逐笔成交，仅用于执行中的读取。"""

from types import SimpleNamespace

from openctp_ctp import thosttraderapi as td

from axile.common.serialization import copy_data
from axile.executor.account_orders import AccountOrderBook
from axile.executor.ctp.accounting import apply_fill, snapshot_row
from axile.executor.models.unified_account_assets import UnifiedAccountAssets
from axile.executor.models.unified_order import OrderDirection, TradeRecord
from axile.server._native._simulation import AccountLedger


class LocalPositions:
    """只接受本轮已登记、已去重的普通期货成交。"""

    def __init__(self, assets: UnifiedAccountAssets, day: str, execution_id: str | None) -> None:
        self.execution_id = execution_id
        self.initial = copy_data(assets, deep=True)
        self.valid = True
        self.day = day
        self.orders: dict[str, str] = {}
        self.ledger = AccountLedger(
            assets.total_asset, [snapshot_row(pos, day) for pos in assets.positions], strict=True
        )

    def snapshot(self, orders: AccountOrderBook) -> list[object] | None:
        """仅传递本轮委托，账本核对累计成交并扣减未成交平仓挂单。"""
        snapshot = orders.snapshot()
        active = {o.order_id: o for o in snapshot["data"]}
        if not snapshot["complete"] or not active.keys() <= self.orders.keys():
            return None
        reports = []
        for oid, symbol in self.orders.items():
            order = active.get(oid) or orders.terminal_order(symbol, oid)
            if order is None:
                return None
            closing = None
            remaining = 0
            if oid in active and order.extra.get("offset_flag") != td.THOST_FTDC_OF_Open:
                closing = order.direction == OrderDirection.SELL
                remaining = order.volume - order.filled_volume
            reports.append((oid, symbol, order.filled_volume, closing, remaining))
        positions = self.ledger.positions(reports)
        if positions is None:
            return None
        rows = []
        for symbol, long, volume, today, cost, frozen in positions:
            if today is None:
                return None
            rows.append(
                SimpleNamespace(
                    InstrumentID=symbol,
                    PosiDirection=td.THOST_FTDC_PD_Long if long else td.THOST_FTDC_PD_Short,
                    Position=volume,
                    TodayPosition=today,
                    PositionCost=cost,
                    ShortFrozen=frozen if long else 0,
                    LongFrozen=0 if long else frozen,
                )
            )
        return rows

    def apply(self, trade: TradeRecord, multiplier: float) -> bool:
        """应用一笔成交；无法确定今昨分桶时使本轮账本失效。"""
        direction = trade.extra.get("direction")
        offset = trade.extra.get("offset_flag")
        volume = trade.trade_volume
        if self.orders.get(trade.order_id) != trade.symbol or not multiplier > 0:
            return False
        return apply_fill(
            self.ledger, trade.symbol, direction, offset, volume, trade.trade_price, multiplier, trade.order_id
        )
