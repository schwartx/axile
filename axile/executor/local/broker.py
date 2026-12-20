"""本地虚拟柜台。仅持有行情和合约参数读取器，委托在本进程完成。"""

import asyncio
from functools import partial
from threading import RLock
from uuid import uuid4

import msgspec

from axile.channels.rebalance_signal import SignalAccountConfig, signal_market_descriptor
from axile.common.order_param_model import OrderParamModel
from axile.common.serialization import copy_data, encode_fields, from_payload, to_payload
from axile.executor.broker import Broker
from axile.executor.constants.order_status import OrderStatus
from axile.executor.constants.trading import OrderDirection, OrderType, PositionDirection
from axile.executor.core import TradingAccount
from axile.executor.local.contracts import ContractSimulation
from axile.executor.local.quotes import _read_channel_quotes, read_custom_quotes
from axile.executor.local.sources import signal_market_config
from axile.executor.pricing import Pricing
from axile.server import product_rules
from axile.server._native import _trading
from axile.server._native._trading import AccountAssets, Order, Position, Trade
from axile.server.db.models.base import now_str
from axile.server.native_store import native_operation_sync


def create_trading_account(broker, ledger):
    """用公共执行器连接本地撮合与账本。"""
    trading = TradingAccount(
        broker.account_config.channel_type,
        broker=broker,
        ledger=ledger,
        read_account=read_account,
        linear_pricing=LocalBroker.sizing_inputs,
    )
    trading._accept_trade = bind_reports(broker, ledger)
    broker.on_quote = trading._callback_dispatcher.dispatch_price_data
    return trading


def bind_reports(broker, ledger):
    """独立接收本地成交。"""
    broker.on_trade = accept_trade = partial(record_trade, broker, ledger)
    return accept_trade


def record_trade(broker, ledger, trade, order=None):
    """实时和补查都使用撮合时的乘数。"""
    return ledger.apply_trade(
        trade, msgspec.json.decode(trade.raw)["unit"], cash_stock=broker.stock, require_close_split=False, order=order
    )


def read_account(trading, *, positions):
    """本地撮合和账户校准共用一次加锁的资产读取。"""
    broker = trading.broker
    with broker.lock:
        if positions == "local":
            assets = broker.assets
            trading.refresh_cash(trading.ledger.revision, assets.total_asset, assets.available_cash)
            return assets
        execution = trading.account_execution_id
        assets = broker.get_account_assets(execution=execution)
        return trading.remember_assets(assets, execution, confirmed=list(broker.trades.values()))


class LocalBroker(Broker):
    """按独立盘口一次成交可交易部分，余量撤销。成交资产先落库再回报。"""

    def _setup(self):
        self.config: SignalAccountConfig = self.account_config
        self.lock = RLock()
        self.orders = {}
        self.trades = {}
        self.quotes = {}
        self.connected = False
        self.monitoring = False

    def bind_account(self, account, catalog):
        """仅使用运行时绑定的账户编号，开户配置不能指定账本。"""
        self.account_id = account.id
        self.market = account.market
        self.stock = signal_market_descriptor(self.market).market == "ashare"
        self.catalog = catalog
        self.account = account

    def connect(self, *, request=None):
        """恢复上次结算后的资产，打开本地柜台。"""
        snapshot = native_operation_sync("asset_snapshot_latest", {"account_id": self.account_id, "follow_only": True})
        if snapshot is None:
            snapshot = native_operation_sync("asset_snapshot_latest", {"account_id": self.account_id})
        if snapshot is not None:
            self.assets = from_payload(AccountAssets, {"market_value": None, **snapshot["assets"]})
        else:
            initial = self.config.manual_assets
            if not initial:
                raise ValueError("请配置期初资产")
            self.assets = AccountAssets(
                total_asset=initial.total_asset,
                available_cash=initial.available_cash,
                currency=initial.currency,
                positions=initial.positions or [],
                market_value=None,
                source="signal_opening",
            )
        self.market_config = asyncio.run(signal_market_config(self.config.quote_source, self.config.follow_account_id))
        self.connected = True

    @property
    def order_param_model(self):
        """合约由执行引擎区分买卖与开平，股票只提交买卖方向。"""
        return OrderParamModel.DIRECTIONAL if self.stock else OrderParamModel.POSITION_SIDE

    def is_connected(self):
        """返回当前模拟会话的连接状态。"""
        return self.connected

    def _close(self):
        """关闭本地模拟会话。"""
        self.connected = False
        self.monitoring = False

    def account_mark(self):
        """返回本地账户标识。"""
        return f"本地模拟 {self.account_id}"

    def market_data_status(self):
        """本地柜台没有独立行情连接。"""
        return "uninitialized"

    def initialize_websocket(self, symbols=None):
        """启用行情快照回调。"""
        self.monitoring = True

    def is_monitoring(self):
        """返回行情订阅状态。"""
        return self.monitoring

    def get_market_data(self, symbols):
        """仅从行情配置取数，缺失或过期不能成交。"""
        source = self.config.quote_source
        if source.kind == "custom":
            rows = read_custom_quotes(source.code, symbols, self.account.execution_timeout)
        else:
            state = self.assets.contract_state or {}
            starts = {leg["symbol"]: leg.get("time", 0) for leg in state.get("legs", {}).values()}
            rows = _read_channel_quotes(
                source, symbols, self.account.execution_timeout, market_config=self.market_config, starts=starts
            )
        self.quotes.update(rows)
        for quote in rows.values():
            self.on_quote(quote)
        return rows

    def ensure_quotes(self, symbols):
        """同一次估值和结算使用同一帧行情。"""
        if missing := [s for s in symbols if s not in self.quotes]:
            self.get_market_data(missing)

    def contract_parameters(self, symbols):
        """产品规则来自本地设置，分档参数由来源账户只读提供。"""
        if self.config.follow_account_id is not None:
            return self.catalog.contract_parameters(self.config.follow_account_id, symbols)
        return product_rules.reader()(symbols, self.account.execution_timeout)

    def get_tick_size(self, symbol):
        """读取盘口的最小价格变动单位。"""
        self.ensure_quotes([symbol])
        return self.quotes[symbol].price_tick or (0.01 if self.stock else None)

    def sizing_inputs(self, symbol, weight, price, assets, rule):
        """按交易市场提供委托手数和合约乘数。"""
        mode = "quantity" if rule.get("sizing_mode") == "quantity" else "weight"
        if self.stock:
            return Pricing("gm", mode, price, step=float(rule.get("最小交易单位", 100)))
        simulation = self._contracts()
        simulation.prepare([symbol])
        contract = simulation.contract(symbol)
        return Pricing(
            "ctp" if self.config.follow_account_id is None else "spot",
            mode,
            price,
            contract["unit"],
            step=contract["step"],
        )

    def _contracts(self):
        return ContractSimulation(self, self.market, self.config, self.assets.contract_state, {})

    def _quantities(self):
        if self.config.follow_hedge:
            return {
                f"{p.symbol}:{'LONG' if p.direction == PositionDirection.LONG else 'SHORT'}": p.volume
                for p in self.assets.positions
            }
        return {
            p.symbol: p.volume if p.direction == PositionDirection.LONG else -p.volume for p in self.assets.positions
        }

    def _stock(self, targets, symbol=None, price=None):
        previous = self._quantities()
        prices = {s: price if s == symbol else self.quotes[s].last_price for s in previous.keys() | targets.keys()}
        status, equity, cash, fee, value, values = _trading.settle_follow(
            self.assets.total_asset, self.assets.available_cash, self.config.follow_fee_bps, previous, targets, prices
        )
        if status != "settled":
            return self.assets, 0, status
        positions = [
            Position(
                symbol=s,
                direction=PositionDirection.LONG,
                volume=targets[s],
                available_volume=targets[s],
                market_value=v,
                last_price=prices[s],
            )
            for s, v in zip(prices, values, strict=True)
            if targets[s]
        ]
        return (
            copy_data(
                self.assets,
                update=dict(
                    total_asset=equity,
                    available_cash=cash,
                    positions=positions,
                    market_value=value,
                    positions_known=True,
                ),
            ),
            fee,
            "",
        )

    def _save(self, assets):
        now = now_str()
        assets = copy_data(assets, update=dict(source="signal_follow", update_time=now))
        native_operation_sync(
            "asset_snapshot_write",
            dict(account_id=self.account_id, created_at=now, account_assets=to_payload(assets, mode="json")),
        )
        self.assets = assets

    def get_account_assets(self, *, execution=None):
        """预览只估值。正式执行才固化持仓区间的资金费与强平。"""
        with self.lock:
            self.quotes.clear()
            self.ensure_quotes([p.symbol for p in self.assets.positions])
            if self.stock:
                assets, _, _ = self._stock(self._quantities())
            else:
                simulation = self._contracts()
                assets = simulation.mark()
                if execution and self.assets.positions:
                    self._save(assets)
                    if simulation.liquidation:
                        raise ValueError("本轮发生强平，不再调仓")
            return assets

    def _settle(self, symbol, direction, volume, price, kwargs, limit):
        quantities = self._quantities()
        side = str(kwargs.get("position_side", "")).upper()
        key = f"{symbol}:{side}" if self.config.follow_hedge else symbol
        change = volume if direction == OrderDirection.BUY else -volume
        quantities[key] = quantities.get(key, 0) + (-change if self.config.follow_hedge and side == "SHORT" else change)
        if self.stock:
            assets, fee, error = self._stock(quantities, symbol, price)
            return assets, fee, error, 1.0, volume, price, direction == OrderDirection.BUY
        simulation = self._contracts()
        valuation = simulation.mark()
        if simulation.liquidation:
            self._save(valuation)
            return valuation, 0, "强平后禁止开仓", None, 0, 0, False
        assets, report = simulation.fill(symbol, quantities)
        fills = [f for f in report["fills"] if not f["forced"]]
        if not fills:
            return assets, 0, "、".join(report["issues"]) or "未成交", None, 0, 0, False
        if limit is not None and any(
            f["price"] > limit if direction == OrderDirection.BUY else f["price"] < limit for f in fills
        ):
            return self.assets, 0, "可成交盘口已超出限价", None, 0, 0, False
        unit = simulation.contract(symbol)["unit"]
        filled = sum(f["quantity"] for f in fills)
        avg = sum(f["quantity"] * f["price"] for f in fills) / filled
        return assets, report["fee"], "", unit, filled, avg, fills[0]["open"]

    def place_order(
        self, symbol, direction, order_type, volume, price=0, *, authorize, validate_quote, execution_id, **kwargs
    ):
        """按当前盘口撮合已授权的本地委托。"""
        with self.lock:
            self.ensure_quotes([p.symbol for p in self.assets.positions] + [symbol])
            quote = self.quotes[symbol]
            if error := validate_quote(quote):
                raise ValueError(error)
            buy = direction == OrderDirection.BUY
            levels = quote.asks if buy else quote.bids
            best, depth = levels[0] if levels else (0, 0)
            filled = min(volume, depth)
            authorize()
            side = str(kwargs.get("position_side", "")).upper()
            offset = ""
            error = ""
            if order_type == OrderType.LIMIT and (price < best if buy else price > best):
                filled = 0
            if filled:
                assets, fee, error, unit, filled, best, opening = self._settle(
                    symbol, direction, filled, best, kwargs, price if order_type == OrderType.LIMIT else None
                )
                if error:
                    filled = 0
                else:
                    offset = "OPEN" if opening else "CLOSE"
                    self._save(assets)
            now = now_str()
            key = uuid4().hex
            status = OrderStatus.REJECTED if error else OrderStatus.FILLED if filled == volume else OrderStatus.CANCELED
            order = Order(
                key,
                symbol,
                direction,
                order_type,
                volume,
                price,
                status=status,
                filled_volume=filled,
                avg_price=best if filled else 0,
                create_time=now,
                update_time=now,
                last_msg=error,
                offset=offset,
                position_side=side,
                execution_id=execution_id,
            )
            self.orders[key] = order
            if filled:
                trade = Trade(
                    key,
                    symbol,
                    key,
                    now,
                    filled,
                    best,
                    direction.value,
                    offset=offset,
                    position_side=side,
                    commission=fee,
                    commission_asset=self.assets.currency,
                    raw=encode_fields({"unit": unit}),
                )
                self.trades[key] = trade
                self.on_trade(trade, order)
            return order

    def get_pending_orders(self, symbol=None):
        """本地撮合没有挂单。"""
        return []

    def reconcile_terminal_order(self, symbol, order_id, **kwargs):
        """返回本地委托终态。"""
        return self.orders.get(order_id)

    def query_trades(self, symbol, order_id):
        """查询指定委托的成交。"""
        trade = self.trades.get(order_id)
        return [trade] if trade and trade.symbol == symbol else []

    def query_recent_orders(self, symbol=None):
        """查询本地委托。"""
        return [row for row in self.orders.values() if not symbol or row.symbol == symbol]

    def query_recent_trades(self, symbol=None):
        """查询本地成交。"""
        return [row for row in self.trades.values() if not symbol or row.symbol == symbol]

    def cancel_order(self, symbol, order_id):
        """本地委托已经终结。"""
        return False
