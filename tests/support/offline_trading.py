"""离线交易执行器，只提供测试实际使用的账户、行情和挂单查询。"""

from __future__ import annotations

from axile.common.trade_channel import TradeChannel
from axile.executor.abstract_executor.base import Executor
from axile.executor.algorithms.utils.clock import clock_now_ms
from axile.executor.constants.order_status import OrderStatus
from axile.executor.constants.trading import PositionDirection
from axile.executor.execution_pump import ExecutionPump
from axile.executor.models.account_config import BaseAccountConfig
from axile.executor.quota import Quota
from axile.executor.termination import ExecutionTerminationController
from axile.server._native._trading import AccountAssets, Order, Position, PriceData, StandardInput
from tests.support.algorithm_fakes import ClockStub

SELL = "rb2610"
BUY = "ag2612"


class OfflineExecutor(Executor):
    def __init__(self, account_assets_snapshots=None):
        super().__init__(TradeChannel("ctp"))
        self._snapshots = iter(account_assets_snapshots or [])
        self._assets = account_snapshot()
        self.price_callbacks = []
        self.account_config = BaseAccountConfig(channel_type=self.channel_type)

    def _verify_connection(self):
        return True

    def _check_trading_time(self):
        return True

    def _cleanup(self):
        pass

    def get_account_assets(self, *, positions="broker") -> AccountAssets:
        self._assets = next(self._snapshots, self._assets)
        if positions == "local":
            return self.account_orders.refresh_cash(
                self.ledger.revision, self._assets.total_asset, self._assets.available_cash
            )
        return self.account_orders.remember_assets(self._assets, self.account_execution_id or "offline")

    def get_market_data(self, symbols: list[str]) -> dict[str, PriceData]:
        return {symbol: market_quote(symbol) for symbol in symbols}

    def initialize_websocket(self, symbols):
        self.symbols = symbols

    def register_price_callback(self, callback):
        self.price_callbacks.append(callback)

    def unregister_price_callback(self, callback):
        self.price_callbacks.remove(callback)

    def _get_pending_orders_impl(self, symbol=None):
        return []


def market_quote(symbol: str) -> PriceData:
    return PriceData(
        symbol=symbol,
        last_price=100.0,
        asks=[(101.0, 1.0)],
        bids=[(99.0, 1.0)],
        volume=10.0,
        turnover=1000.0,
        timestamp=clock_now_ms(),
        update_time="2026-03-21T00:00:00",
    )


def account_snapshot(
    *,
    total_asset: float = 1000.0,
    positions: list[tuple[str, float, PositionDirection]] | None = None,
    today: float = 0,
) -> AccountAssets:
    """构造带持仓的账户资产快照。"""
    holdings = [
        Position(
            symbol=symbol,
            volume=volume,
            available_volume=volume,
            market_value=volume * 100,
            direction=direction,
            avg_price=100,
            last_price=100,
            today_volume=today,
            volume_multiple=1,
        )
        for symbol, volume, direction in positions or []
    ]
    value = sum(p.market_value for p in holdings)
    return AccountAssets(
        available_cash=max(total_asset - value, 0), total_asset=total_asset, market_value=value, positions=holdings
    )


def assets(sell=500):
    return account_snapshot(total_asset=280000, positions=[(SELL, sell, PositionDirection.LONG)])


def sell_order(filled=0, status=OrderStatus.PENDING, volume=400, order_id=SELL):
    return Order.create(order_id, SELL, "SELL", "LIMIT", volume, 100, status=status, filled_volume=filled)


def channel(snapshots, execution_id=None):
    owner = OfflineExecutor(account_assets_snapshots=snapshots)
    owner.channel_type = TradeChannel("gm")
    owner._normalize_symbol = lambda symbol: symbol
    owner._reconcile_terminal_order_impl = lambda *_: None
    owner._query_trades_impl = lambda *_: []
    owner.execution_context = dict(
        execution_id=execution_id or "offline", account_id=1 if execution_id else None, algorithm="TEST"
    )
    owner.clock = ClockStub() if execution_id is None else None
    return owner


def run_plan(owner, request, clock=None):
    clock = clock or owner.clock
    owner.controller = owner.controller or ExecutionTerminationController()
    owner.controller.start(request.execution_timeout)
    snapshot = owner.initial_account_assets(request)
    pump = ExecutionPump(owner, request, snapshot=snapshot, clock=clock, virtual=clock is not None)
    owner.set_control_session(Quota.standalone(owner, pump.execution_id, pump.clock))
    try:
        pump.run(
            deadline=owner.controller.deadline,
            parallel=owner._max_parallel_symbol_workers(),
            persist=owner.execution_context.get("account_id") is not None,
        )
        return pump.book.execution_symbols(pump.execution_id, pump.strategies, pump.snapshot, request)
    finally:
        owner._release_execution()
        owner.ledger.end_execution()


def inputs(e, buy=True):
    targets = {SELL: 500 / 2800}
    if buy:
        targets[BUY] = 0.5
    return StandardInput(channel_type="ctp", account_config=e.account_config, curr_target=targets)
