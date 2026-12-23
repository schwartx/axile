"""合约跟随的数据适配。估值和逐笔委托共享原生结算规则。"""

from datetime import datetime, timedelta
from typing import Any

from axile.brokers import BrokerPlugin, get_broker_plugin
from axile.brokers.local.signal import SignalAccountConfig, signal_market_descriptor
from axile.shared._native._trading import AccountAssets, Position, PriceData
from axile.shared.constants.trading import PositionDirection
from axile.shared.market import CN_FUTURES
from axile.shared.serialization import copy_data, encode_fields


def signal_contract_rules(symbol: str, quote: PriceData, params: dict) -> dict:
    """使用独立行情、最终保证金与开平费率构建期货模拟参数。"""
    rules = dict(params)
    if rules.keys() & {"book", "events", "mark", "time", "tiers", "price_bound", "history_required"}:
        raise ValueError(f"{symbol} 请分开提供国内期货合约参数和行情事件")
    if rules.pop("is_relative", False):
        raise ValueError(f"{symbol} 本地品种参数使用了相对保证金，需先合并交易所基准")
    day = quote.trading_day
    if not day:
        raise ValueError(f"{symbol} 缺少交易日 trading_day")
    if rules.pop("instrument_id") != symbol:
        raise ValueError(f"{symbol} 合约与费率参数不匹配")
    if not all(k in rules for k in ("long_ratio", "short_ratio", "open_ratio", "close_ratio", "close_today_ratio")):
        raise ValueError(f"{symbol} 本地品种参数缺少多空保证金或开平仓费率")
    if rules.get("isolated"):
        raise ValueError("国内期货仅支持账户保证金模式")
    unit = rules.pop("volume_multiple", None)
    if isinstance(unit, bool) or not isinstance(unit, int | float) or not 0 < unit < float("inf"):
        raise ValueError(
            f"{symbol} 缺少有效合约乘数，无法换算目标手数。使用 CTP 独立行情时，请在「期货合约资料」中下载对应品种。"
        )
    rules.update(unit=unit, day=str(day), step=1.0)
    return rules


def _positions(data: dict) -> list[Position]:
    return [
        Position(
            symbol=leg["symbol"],
            direction=PositionDirection.LONG if leg["sign"] == 1 else PositionDirection.SHORT,
            volume=leg["qty"],
            available_volume=leg["qty"],
            avg_price=leg["basis"],
            market_value=data["legs"][key]["notional"],
            today_volume=leg["today"],
            isolated=leg["isolated"],
            raw=encode_fields({**data["legs"][key], "mark": leg["mark"], "pending": leg["pending"]}),
        )
        for key, leg in data["state"]["legs"].items()
    ]


class ContractSimulation:
    """一次信号的估值和调仓共享报价、费率和事件序列。"""

    def __init__(
        self,
        queries,
        market: str,
        config: SignalAccountConfig,
        state: dict | None,
        anchors: dict[str, float],
    ) -> None:
        descriptor = signal_market_descriptor(market)
        assets = queries.assets
        if descriptor.currency and assets.currency.strip().upper() != descriptor.currency.upper():
            raise ValueError(f"{market} 跟随账户需要以 {descriptor.currency} 计价")
        self.plugin = get_broker_plugin(descriptor.broker_type)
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
        missing = [symbol for symbol in symbols if symbol not in self.parameters]
        if missing:
            self.parameters.update(self.queries.contract_parameters(missing))
        self.queries.ensure_quotes(symbols)

    def _opening(self, assets: AccountAssets, anchors: dict[str, float]) -> dict:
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
                "today": p.today_volume or 0,
                "isolated": p.isolated,
            }
        return {"wallet": assets.total_asset, "legs": legs}

    def _native_contract(self, symbol, quote, params):
        from axile.shared._native import _core

        data = {"symbol": symbol, "mark": quote.mark_price, "rate": quote.quote_to_base_rate, "params": params}
        return _core.public_query(self.plugin.descriptor.broker_type, {}, "signal_contract", data)

    def contract(self, symbol: str) -> dict[str, Any]:
        """将独立行情与该合约的只读参数快照组合。"""
        if symbol in self._marked:
            return self._marked[symbol]
        if symbol in self.contracts:
            return self.contracts[symbol]
        quote = self.queries.quotes.get(symbol)
        if quote is None:
            raise ValueError(f"{symbol} 缺少信号行情")
        if isinstance(self.plugin, BrokerPlugin):
            adapter = self.plugin.signal_contract
        elif self.plugin.descriptor.broker_type == "ctp":
            adapter = signal_contract_rules
        else:
            adapter = self._native_contract if self.plugin.signal_parameters else None
        if adapter is None:
            raise ValueError(f"{symbol} 交易接口不支持合约模拟")
        params = self.parameters.get(symbol)
        if not params:
            raise ValueError(f"{symbol} 未从所选账户读到保证金和费率")
        params = self._options(params)
        if self.config.quote_source.kind == "ctp" and quote.volume_multiple is not None:
            params.update(volume_multiple=quote.volume_multiple, tick=quote.price_tick)
        try:
            rules = adapter(symbol, quote, params)
        except KeyError as exc:
            raise ValueError(f"{symbol} 缺少合约模拟字段 {exc.args[0]}") from None
        c: dict[str, Any] = {
            "time": quote.timestamp,
            "mark": quote.last_price,
            "book": {
                "bids": quote.bids,
                "asks": quote.asks,
                "lower": quote.lower_limit_price,
                "upper": quote.upper_limit_price,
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
        if self.plugin.descriptor.market == CN_FUTURES:
            values["today_first"] = config.follow_today_first
            values["single_side_margin"] = config.follow_single_margin
        else:
            if config.follow_margin_mode != "account":
                values["isolated"] = config.follow_margin_mode == "isolated"
            if config.follow_leverage is not None:
                values["leverage"] = config.follow_leverage
        return values

    def _events(self, leg: dict) -> None:
        symbol = leg["symbol"]
        c = self.contract(symbol)
        start = leg.get("time", 0)
        if not start or start >= c["time"]:
            return
        quote = self.queries.quotes[symbol]
        events = None
        if quote.follow_events is not None:
            events = [
                {"time": time, "mark": mark, **({"funding": fee} if fee is not None else {})}
                for time, mark, fee in quote.follow_events
            ]
        if symbol in self.history_required and events is None:
            raise ValueError(f"{symbol} 缺少持仓区间的资金费和标记价事件")
        if events is not None:
            c["events"] = events
        elif leg.get("day") and leg["day"] != c.get("day") and quote.pre_settlement_price:
            from axile.shared.trading_calendar import trading_day

            next_day = trading_day(datetime.strptime(leg["day"], "%Y%m%d") + timedelta(days=1))
            if next_day.strftime("%Y%m%d") != c["day"]:
                raise ValueError(f"{symbol} 缺少中间交易日的结算记录，请补充 follow_events")
            c["events"] = [{"time": c["time"], "mark": quote.pre_settlement_price, "settlement": True}]

    def _assets(self, data: dict) -> AccountAssets:
        return copy_data(
            self.queries.assets,
            update={
                "total_asset": data["equity"],
                "available_cash": data["cash"],
                "positions": _positions(data),
                "market_value": None,
                "source": "signal_follow",
                "positions_known": True,
                "contract_state": data["state"],
                "raw": encode_fields(
                    {
                        "margin": data["margin"],
                        "maintenance": data["maintenance"],
                        "unrealized": data["unrealized"],
                        "simulation_status": data["status"],
                        "simulation_report": data["report"],
                    }
                ),
            },
        )

    def mark(self) -> AccountAssets:
        """逐次重放持仓事件，组合收到的是估值后的账户。"""
        by_symbol = {leg["symbol"]: leg for leg in self.state["legs"].values()}
        self.prepare(list(by_symbol))
        for leg in by_symbol.values():
            self._events(leg)
        from axile.shared._native import _trading

        valuation, session = _trading.mark_contracts(self.state, self.contracts, self.config.follow_hedge)
        self._coverage = {symbol: len(c.get("events", ())) for symbol, c in self.contracts.items()}
        valuation["report"]["coverage"] = self._coverage
        if valuation["report"]["liquidated"]:
            self.liquidation = valuation
        else:
            self._session = session
        # 估值后 Python 只需换算数量和记录结算价。盘口、费率及已消费事件留给原生账本。
        self._marked = {
            symbol: {"mark": c["mark"], "unit": c["unit"], "step": c["step"]} for symbol, c in self.contracts.items()
        }
        self.contracts.clear()
        self.state = valuation["state"]
        return self._assets(valuation)

    def fill(self, symbol, targets):
        """仅改变当前委托品种。其余持仓原样保留。"""
        self.prepare([symbol])
        self.contract(symbol)
        data = self._session.settle(targets, self.contracts)
        return self._assets(data), data["report"]
