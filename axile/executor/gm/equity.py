"""GM 股票账户展示估值。行情订阅及 SDK 缓存读取均在策略线程执行。"""

from __future__ import annotations

from ctypes import c_float
from datetime import datetime
from typing import NamedTuple

from gm.api import subscribe, unsubscribe
from gm.model.account import Account

from axile.channels.gm_sessions import SHANGHAI, gm_phase
from axile.common.gm_symbols import GM_SYMBOL_RESOLVER
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.market_data_validation import DEFAULT_QUOTE_MAX_AGE_SECONDS, quote_time_error
from axile.executor.models.unified_price import UnifiedPriceData
from axile.executor.position_attributes import native_number, native_position_attributes, native_value
from axile.executor.trading_calendar import CHINA_CALENDAR_ID, ShinnyTradingCalendar


class _Snapshot(NamedTuple):
    cash: object
    positions: list[dict]
    observed: datetime
    projected: bool


def _position_versions(positions: list[dict]) -> dict:
    return {p["symbol"]: (p.get("updated_at"), p["volume"], p["available_now"]) for p in positions if p["volume"]}


class GMEquity:
    """监控线程只交换采样请求和完整结果，估值不触发资金或持仓查询。"""

    def __init__(self) -> None:
        self.request: bool | None = None
        self.frame: dict[str, object] | None = None
        self.symbols: set[str] = set()
        self.quotes: dict[str, UnifiedPriceData | None] = {}
        self.snapshot: _Snapshot | None = None
        self.calendar = ShinnyTradingCalendar()

    def observe(self, cash: object, positions: list[dict], *, projected: bool = False) -> _Snapshot:
        """资金 updated_at 是上次变动时间，估值基准使用本次实际观测时间。"""
        self.snapshot = _Snapshot(cash, positions, clock_now(tz=SHANGHAI), projected)
        self.frame = None
        return self.snapshot

    def sample(self, subscribed: bool) -> dict[str, object] | None:
        """取走上一帧，避免策略线程停止后反复展示旧值。"""
        frame, self.frame = self.frame, None
        self.request = subscribed if subscribed or self.symbols or self.quotes else None
        return frame if subscribed else None

    def tick(self, quote: UnifiedPriceData) -> None:
        """丢弃非持仓、乱序和无效报价。"""
        if quote.symbol not in self.quotes or (native_number(quote.last_price) or 0) <= 0:
            return
        previous = self.quotes[quote.symbol]
        if previous is None or quote.timestamp >= previous.timestamp:
            self.quotes[quote.symbol] = quote

    def _subscribe(self, positions: list[dict], trading: list[str]) -> None:
        wanted = {p["symbol"] for p in positions} - set(trading)
        # 交易接管同一标的后，页面关闭不能退掉交易订阅。
        self.symbols.difference_update(trading)
        if removed := self.symbols - wanted:
            unsubscribe(symbols=sorted(removed), frequency="tick")
            self.symbols.difference_update(removed)
        if added := wanted - self.symbols:
            subscribe(symbols=sorted(added), frequency="tick")
            self.symbols.update(added)
        symbols = (GM_SYMBOL_RESOLVER.to_axile(p["symbol"]) for p in positions)
        self.quotes = {symbol: self.quotes.get(symbol) for symbol in symbols}

    def update(self, account: Account | None, trading: list[str], connected: bool) -> None:
        """优先使用完整资产查询，交易回报或重连更新 SDK 缓存后切换到新观测。"""
        active, self.request = self.request, None
        if not active or not account:
            if self.quotes or self.symbols:
                self._subscribe([], trading)
            return
        if not connected:
            self.quotes.clear()
        snapshot = self.snapshot
        positions = account.positions()
        # GM 资金和持仓分别推送，单独的持仓回报也会改变可用数量。
        if (
            snapshot is None
            or native_value(account.cash, "updated_at") != native_value(snapshot.cash, "updated_at")
            or _position_versions(positions) != _position_versions(snapshot.positions)
        ):
            snapshot = self.observe(account.cash, positions, projected=True)
        held = [p for p in snapshot.positions if p["volume"]]
        self._subscribe(held, trading)
        self.frame = self._estimate(snapshot, held)

    def _estimate(self, snapshot: _Snapshot, positions: list[dict]) -> dict[str, object]:
        now = clock_now(tz=SHANGHAI)
        closed = (
            gm_phase(now) in {"closed", "opening_wait", "after_hours"}
            or self.calendar.is_open(CHINA_CALENDAR_ID, now.date()) is False
        )
        cutoff = max(snapshot.observed, now.replace(hour=0, minute=0, second=0, microsecond=0)).timestamp() * 1000
        nav = native_number(native_value(snapshot.cash, "nav"))
        available = native_number(native_value(snapshot.cash, "available"))
        if nav is None or available is None:
            return {"status": "refresh"}
        equity = nav
        rows = []
        for pos in positions:
            symbol = GM_SYMBOL_RESOLVER.to_axile(pos["symbol"])
            volume = pos["volume"]
            base_price = native_number(pos.get("price"))
            baseline = native_number(pos.get("market_value"))
            if base_price is None or base_price <= 0 or baseline is None or pos["side"] != 1:
                return {"status": "refresh"}
            quote = self.quotes[symbol]
            if quote and (
                quote.timestamp < cutoff
                or (
                    not closed
                    and quote_time_error(quote.timestamp, now=now.timestamp(), max_age=DEFAULT_QUOTE_MAX_AGE_SECONDS)
                )
            ):
                quote = None
            price = quote.last_price if quote else base_price
            # GM 仿真按单精度股价计算市值，直接用展示价相乘会让权益差一分。
            value = c_float(price).value * volume if price != base_price else baseline
            change = value - baseline
            equity += change
            pnl = native_number(pos.get("fpnl"))
            attrs = native_position_attributes(pos, {"position_price": "vwap", "today_volume": "volume_today"})
            rows.append(
                {
                    "symbol": symbol,
                    "direction": "多头",
                    "volume": volume,
                    "available_volume": pos["available_now"],
                    "market_value": value,
                    "price": price,
                    "quote_time": quote.update_time if quote else None,
                    "closed": closed,
                    "pnl": change,
                    "unrealized_pnl": (round(pnl + change, 2) or 0.0) if pnl is not None else None,
                    "extra": {"position_attributes": attrs},
                }
            )
        return {
            "status": "ok",
            "price_basis": "last",
            "base": nav,
            "equity": equity,
            "available": available,
            "observed_at": snapshot.observed.isoformat(),
            "positions": rows,
            "projected": snapshot.projected,
            "expired": False,
            "reconciling": False,
        }
