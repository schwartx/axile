"""合约跟随的数据适配。模拟只在现有信号子进程中调用原生账本。"""

from datetime import datetime, timedelta
from decimal import Decimal
from itertools import batched
from typing import TYPE_CHECKING, Any

from axile.channels import get_channel
from axile.channels.rebalance_signal import SignalAccountConfig, signal_market_descriptor
from axile.common.serialization import copy_data
from axile.executor.models.unified_account_assets import Position, PositionDirection, UnifiedAccountAssets
from axile.server.portfolio_runner import QUERY_BATCH_SIZE

if TYPE_CHECKING:
    from axile.server.signal_runner import SignalCalculation, _SignalQueries


def target_symbol(key: str, hedge: bool) -> str:
    """双向模式的组合目标使用两个独立键，行情仍按交易标的查询。"""
    if not hedge:
        return key
    symbol, _, side = key.rpartition(":")
    if not symbol or side not in ("LONG", "SHORT"):
        raise ValueError(f"{key} 双向目标需指定 :LONG 或 :SHORT")
    return symbol


def _positions(data: dict) -> list[Position]:
    return [
        Position(
            symbol=leg["symbol"],
            direction=PositionDirection.LONG if leg["sign"] == 1 else PositionDirection.SHORT,
            volume=leg["qty"],
            available_volume=leg["qty"],
            avg_price=leg["basis"],
            market_value=data["legs"][key]["notional"],
            extra={
                **data["legs"][key],
                "mark": leg["mark"],
                "today": leg["today"],
                "isolated": leg["isolated"],
                "pending": leg["pending"],
            },
        )
        for key, leg in data["state"]["legs"].items()
    ]


class ContractSimulation:
    """一次信号的估值和调仓共享报价、费率和事件序列。"""

    def __init__(
        self,
        queries: "_SignalQueries",
        market: str,
        config: SignalAccountConfig,
        state: dict | None,
        anchors: dict[str, float],
    ) -> None:
        descriptor = signal_market_descriptor(market)
        assets = queries.assets
        if descriptor.currency and assets.currency.strip().upper() != descriptor.currency.upper():
            raise ValueError(f"{market} 跟随账户需要以 {descriptor.currency} 计价")
        self.plugin = get_channel(descriptor.channel)
        self.queries = queries
        self.config = config
        self.contracts: dict[str, dict[str, Any]] = {}
        self._marked: dict[str, dict[str, Any]] = {}
        self.history_required: set[str] = set()
        self.parameters: dict[str, dict] = {}
        self.state = state if state is not None else self._opening(assets, anchors)
        self.liquidation: dict | None = None

    def prepare(self, symbols: list[str]) -> None:
        """先取本轮持仓和目标的参数，再取行情，组合筛选过的其他标的不查询费率。"""
        if not symbols:
            return
        if self.config.follow_account_id is not None:
            missing = [symbol for symbol in symbols if symbol not in self.parameters]
            for batch in batched(missing, QUERY_BATCH_SIZE):
                self.parameters.update(self.queries.market.contract_parameters(list(batch)))
        self.queries.get_market_data(symbols)

    def _opening(self, assets: UnifiedAccountAssets, anchors: dict[str, float]) -> dict:
        self.prepare(list(dict.fromkeys(p.symbol for p in assets.positions if p.volume)))
        legs = {}
        for p in assets.positions:
            if not p.volume:
                continue
            short = p.direction == PositionDirection.SHORT
            key = p.symbol + (":SHORT" if short else ":LONG")
            c = self.contract(p.symbol)
            basis = anchors.get(p.symbol, c["mark"])
            legs[key] = {
                "symbol": p.symbol,
                "sign": -1 if short else 1,
                "qty": p.volume,
                "basis": basis,
                "mark": basis,
                "today": p.extra.get("today", 0),
                "isolated": p.extra.get("isolated"),
            }
        return {"wallet": assets.total_asset, "legs": legs}

    def contract(self, symbol: str) -> dict[str, Any]:
        """将独立行情与该合约的只读参数快照组合。"""
        if symbol in self._marked:
            return self._marked[symbol]
        if symbol in self.contracts:
            return self.contracts[symbol]
        quote = self.queries.quotes.get(symbol)
        if quote is None:
            raise ValueError(f"{symbol} 缺少信号行情")
        adapter = self.plugin.signal_contract
        if adapter is None:
            raise ValueError(f"{symbol} 渠道不支持合约模拟")
        extra = quote.extra
        if self.config.follow_account_id is not None:
            params = self.parameters.get(symbol)
        else:
            params = self.config.follow_contracts.get(symbol, extra.get("follow_rules"))
        if not params:
            raise ValueError(f"{symbol} 缺少保证金和费率，请在跟随设置中选择参数账户")
        params = self._options(params)
        try:
            rules = adapter(symbol, extra, params)
        except KeyError as exc:
            raise ValueError(f"{symbol} 缺少合约模拟字段 {exc.args[0]}") from None
        c = {
            "time": quote.timestamp,
            "mark": quote.last_price,
            "book": {
                "bids": quote.bids,
                "asks": quote.asks,
                "lower": extra.get("lower_limit_price", 0),
                "upper": extra.get("upper_limit_price", 0),
            },
            **rules,
        }
        if c.pop("history_required", False):
            self.history_required.add(symbol)
        if bound := c.pop("price_bound", None):
            c["book"].update(lower=c["mark"] * (1 - bound), upper=c["mark"] * (1 + bound))
        self.contracts[symbol] = c
        return c

    def _options(self, params: dict) -> dict:
        """仅覆盖模拟使用的选项，不修改来源账户及原始参数。"""
        config = self.config
        values = dict(params)
        if self.plugin.descriptor.market == "ctp":
            if config.follow_today_first is not None:
                values["today_first"] = config.follow_today_first
            if config.follow_single_margin is not None:
                values["single_side_margin"] = config.follow_single_margin
        else:
            if config.follow_margin_mode != "account":
                values["isolated"] = config.follow_margin_mode == "isolated"
            if config.follow_leverage is not None:
                values["leverage"] = config.follow_leverage
        return values

    def size(self, symbol: str, raw: float) -> float:
        """按合约步长向零取整。"""
        step = Decimal(str(self.contract(symbol)["step"]))
        if not step.is_finite() or step <= 0:
            raise ValueError(f"{symbol} 数量步长无效")
        return float(int(Decimal(str(raw)) / step) * step)

    def _events(self, leg: dict) -> None:
        symbol = leg["symbol"]
        c = self.contract(symbol)
        start = leg.get("time", 0)
        if not start or start >= c["time"]:
            return
        extra = self.queries.quotes[symbol].extra
        events = extra.get("follow_events")
        if self.queries.history is not None:
            events = self.queries.history(symbol, start, c["time"])
        if symbol in self.history_required and events is None:
            raise ValueError(f"{symbol} 缺少持仓区间的资金费和标记价事件")
        if events is not None:
            c["events"] = events
        elif leg.get("day") and leg["day"] != c.get("day") and extra.get("pre_settlement_price"):
            from shinny_calendar import CalendarUtility

            next_day = CalendarUtility().trading_day(datetime.strptime(leg["day"], "%Y%m%d") + timedelta(days=1))
            if next_day.strftime("%Y%m%d") != c["day"]:
                raise ValueError(f"{symbol} 缺少中间交易日的结算记录，请补充 follow_events")
            c["events"] = [{"time": c["time"], "mark": extra["pre_settlement_price"], "settlement": True}]

    def _assets(self, data: dict) -> UnifiedAccountAssets:
        return copy_data(
            self.queries.assets,
            update={
                "total_asset": data["equity"],
                "available_cash": data["cash"],
                "positions": _positions(data),
                "market_value": None,
                "source": "signal_follow",
                "extra": {
                    "positions_known": True,
                    "contract_state": data["state"],
                    "margin": data["margin"],
                    "maintenance": data["maintenance"],
                    "unrealized": data["unrealized"],
                    "simulation_status": data["status"],
                    "simulation_report": data["report"],
                },
            },
        )

    def mark(self, *, settle_follow: bool) -> None:
        """逐次重放持仓事件，组合收到的是估值后的账户。"""
        by_symbol = {leg["symbol"]: leg for leg in self.state["legs"].values()}
        self.prepare(list(by_symbol))
        for leg in by_symbol.values():
            self._events(leg)
        from axile.server._native import _simulation

        valuation, session = _simulation.mark_contracts(self.state, self.contracts, self.config.follow_hedge)
        self._coverage = {symbol: len(c.get("events", ())) for symbol, c in self.contracts.items()}
        valuation["report"]["coverage"] = self._coverage
        if valuation["report"]["liquidated"]:
            self.liquidation = valuation
        elif settle_follow:
            self._session = session
        # 估值后 Python 只需换算数量和记录结算价。盘口、费率及已消费事件留给原生账本。
        self._marked = {
            symbol: {"mark": c["mark"], "unit": c["unit"], "step": c["step"]} for symbol, c in self.contracts.items()
        }
        self.contracts.clear()
        self.state = valuation["state"]
        self.queries.assets = self._assets(valuation)

    def settle(self, result: "SignalCalculation") -> None:
        """调仓与估值共用同一轮盘口，强平当轮不自动重开。"""
        targets = result.target_quantities()
        symbols = list(dict.fromkeys(target_symbol(k, self.config.follow_hedge) for k, v in targets.items() if v))
        self.prepare(symbols)
        for symbol in symbols:
            self.contract(symbol)
        data = self.liquidation
        if data is None:
            data = self._session.settle(targets, self.contracts)
            data["report"]["coverage"] = {
                **self._coverage,
                **{symbol: len(c.get("events", ())) for symbol, c in self.contracts.items()},
            }
        result.follow_assets = self._assets(data)
        result.settlement_prices = {
            symbol: c["mark"] for contracts in (self._marked, self.contracts) for symbol, c in contracts.items()
        }
        self.contracts.clear()
        self._marked.clear()
        report = data["report"]
        result.follow_ledger = {
            **{k: v for k, v in data.items() if k != "state"},
            "currency": result.assets.currency,
            "fee": report["fee"] + report["liquidation_fee"],
            "wallet": data["state"]["wallet"],
        }
