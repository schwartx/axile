"""账户与交易 SDK 的边界。"""

from __future__ import annotations

from abc import ABC, abstractmethod
from contextlib import ExitStack
from functools import partial
from typing import TYPE_CHECKING

from loguru import logger as default_logger

from axile.algorithms.utils.clock import get_default_clock
from axile.brokers import catalog_execution
from axile.brokers.callbacks import CallbackDispatcher, on_quote
from axile.brokers.connection_progress import connection_progress_scope
from axile.brokers.connection_state import ConnectionMonitor
from axile.brokers.orders import deliver_trades, sync_orders
from axile.brokers.replay_actions import record_quote
from axile.shared._native._trading import AccountQuotes, dispatch
from axile.shared.order_param_model import OrderParamModel
from axile.shared.serialization import to_payload
from axile.shared.termination import ExecutionTerminated

if TYPE_CHECKING:
    from axile.shared._native._trading import AccountAssets, Order, PriceData, Trade
    from axile.shared.constants.trading import OrderDirection, OrderType


def planning_references(market_data, symbols, cache):
    """在交易接口读取快照时用缓存补齐非必需参考价，不等待新行情。"""
    if not symbols:
        return {}
    return market_data | {s: q for s in symbols if s not in market_data and (q := cache.get(s)) is not None}


def _ignore(*args, **kwargs):
    pass


class Broker(ABC):
    """单个账户的交易接口。构造时不打开网络连接。"""

    def __init__(
        self,
        config,
        *,
        on_order=_ignore,
        on_trade=_ignore,
        on_quote=_ignore,
        on_connection=_ignore,
        on_account_change=_ignore,
        connection=None,
        logger=default_logger,
    ):
        """创建未连接的柜台会话，观察者可按需提供。"""
        self.on_order = on_order
        self.on_trade = on_trade
        self.quotes = AccountQuotes()
        self.on_quote = on_quote
        self.on_connection = on_connection
        self.on_account_change = on_account_change
        self.account_config = config
        self.logger = logger
        self._closed = False
        self.connection = connection if connection is not None else ConnectionMonitor()
        self._setup()

    def market_data_now(self) -> float:
        """读取交易时钟。"""
        return get_default_clock().time()

    @abstractmethod
    def _setup(self) -> None: ...

    def before_close(self) -> None:
        """停止接收回报并释放订阅。"""

    @abstractmethod
    def _close(self) -> None: ...

    def close(self) -> None:
        """关闭失败或正常退出都释放 SDK 资源。"""
        if self._closed:
            return
        self._closed = True
        self.connection.close()
        try:
            self.before_close()
        finally:
            self._close()

    def connection_revision(self) -> int:
        """不支持原生重连的交易接口在同一实例内代次固定。"""
        return 0

    def connection_recovery_in_progress(self) -> bool:
        """SDK 是否正在自行恢复。"""
        return False

    @abstractmethod
    def connect(self, *, request=None) -> None:
        """建立账户会话。分步登录时通过 request 发出每个请求。"""

    @abstractmethod
    def is_connected(self) -> bool:
        """检查账户连接状态。"""

    @abstractmethod
    def get_account_assets(self) -> AccountAssets:
        """读取柜台资金与持仓。"""

    def get_market_data(self, symbols: list[str]) -> dict[str, PriceData]:
        """获取市场行情。"""
        raise NotImplementedError

    @abstractmethod
    def account_mark(self) -> str:
        """返回交易接口账户标识。"""

    @abstractmethod
    def initialize_websocket(self, symbols: list[str] | None = None) -> None:
        """订阅行情。"""
        ...

    @abstractmethod
    def is_monitoring(self) -> bool:
        """返回监控状态。"""
        ...

    def place_order(
        self,
        symbol: str,
        direction: OrderDirection,
        order_type: OrderType,
        volume: float,
        price: float = 0,
        **kwargs: object,
    ) -> Order:
        """提交委托并返回柜台订单。"""
        raise NotImplementedError

    def get_pending_orders(self, symbol: str | None = None) -> list[Order]:
        """查询未完成委托，可按品种筛选。"""
        raise NotImplementedError

    def query_trades(self, symbol: str, order_id: str) -> list[Trade]:
        """按委托编号查询成交。"""
        raise NotImplementedError

    def cancel_order(self, symbol: str, order_id: str) -> bool:
        """按委托编号提交撤单。"""
        raise NotImplementedError

    @abstractmethod
    def market_data_status(self):
        """读取 SDK 行情状态。"""
        ...

    def reconcile_terminal_order(self, symbol: str, order_id: str, **kwargs) -> Order | None:
        """返回柜台单笔事实。交易接口无查询接口时账本沿用已确认的回报。"""
        raise NotImplementedError

    def get_tick_size(self, symbol: str) -> float | None:
        """获取交易品种的最小价格变动单位."""
        raise NotImplementedError

    def query_recent_orders(self, symbol: str | None = None) -> list[Order]:
        """外部交易接口未实现历史查询时明确报告能力缺失。"""
        raise NotImplementedError

    def query_recent_trades(self, symbol: str | None = None) -> list[Trade]:
        """外部交易接口未实现历史查询时明确报告能力缺失。"""
        raise NotImplementedError

    def _market_data_order_symbols(self, symbol: str):
        """返回公开下单行情的查询代码和统一代码。"""
        return symbol, symbol

    def _market_data_matches_order_symbol(self, symbol: str, quote: PriceData):
        """检查报价是否属于公开下单品种。"""
        return quote.symbol == self._market_data_order_symbols(symbol)[1]

    def get_min_notional(self, symbol: str):
        """获取交易品种下单的最小名义价值."""
        _ = symbol
        return None

    def futures_exchange(self, symbol: str) -> str:
        """返回期货合约的交易所。"""
        raise NotImplementedError("此交易接口没有期货合约")

    def bind_account_runtime(self, account):
        """将回报绑定到本次连接，忽略旧连接的迟到事件。"""
        self.account = account
        account._callback_dispatcher = CallbackDispatcher()
        self.on_quote = partial(on_quote, account, account.ledger)
        account.equity = account.plugin.bind_broker(account)

        # 已解绑的柜台仍可能交付在途回调。
        def current(callback):
            def deliver(*args, **kwargs):
                if account.broker is self:
                    return callback(*args, **kwargs)

            return deliver

        self.on_order = current(self.on_order)
        self.on_trade = current(self.on_trade)
        self.on_account_change = current(self.on_account_change)
        self.on_connection = current(self.on_connection)
        self.on_quote = current(self.on_quote)
        account.ledger.on_disconnect = current(account.interrupt)
        account.ledger.on_event = current(lambda event: account.changed(event.name))
        self.connection.on_market_change = current(partial(account.changed, "MARKET"))
        self.connection.bind(current(lambda observation: account.observe(to_payload(observation, mode="json"))))

    def connect_account(self):
        """使用当前账户额度连接柜台。"""
        with connection_progress_scope(self.account._progress):
            self.connect(request=self.account.risk.primary.dispatch)

    def release_account(self):
        """关闭合约目录与柜台，解除本次回调。"""
        account = self.account
        try:
            with ExitStack() as cleanup:
                cleanup.callback(self.close)
                account.catalog.close()
        finally:
            account.equity = account._callback_dispatcher = None
            account.ledger.on_change = account.ledger.on_event = account.ledger.on_disconnect = None

    def market_status(self):
        """读取行情链路状态。"""
        try:
            return self.market_data_status()
        except Exception:
            return "unavailable"

    def estimate(self, subscribed):
        """按订阅行情估算账户权益。"""
        if estimate := self.account.plugin.estimate_equity:
            return estimate(self.account, subscribed=subscribed)
        return None

    @property
    def parameter_model(self):
        """返回当前柜台的报单参数类型。"""
        return self.account.plugin.order_param_model

    def split_positions(self):
        """判断持仓是否区分多空方向。"""
        return self.parameter_model in (OrderParamModel.OFFSET, OrderParamModel.POSITION_SIDE)

    def read_quotes(self, symbols):
        """读取组合所需的行情快照。"""
        quotes = dispatch(self.account, "query_depth_market_data", lambda: self.get_market_data(symbols))
        for quote in quotes.values():
            record_quote(self.account, quote)
        return quotes

    def prepare_trade_symbol(self, symbol):
        """按需补齐下单前的合约信息。"""

    def planning_quotes(self, symbols, references):
        """分别读取必要行情和参考行情。"""
        return (self.read_quotes(symbols) if symbols else {}), {}

    def tick_size(self, symbol, quote):
        """读取当前合约的最小价格步长。"""
        catalog_execution.prepare_quotes(self.account, [symbol])
        return self.get_tick_size(symbol)

    def subscribe_quotes(self, symbols):
        """订阅行情并取得首帧。"""
        catalog_execution.prepare_quotes(self.account, symbols)
        self.initialize_websocket(symbols)
        return self.read_quotes(symbols)

    def resolve_symbols(self, fields, execution):
        """按账户目录解析交易标的。"""
        return catalog_execution.resolve_symbols(self.account.broker_type, fields, self.account, execution)

    def preview_quotes(self, symbols):
        """用本轮已加载的合约资料读取预览行情。"""
        token = catalog_execution.catalog_frozen.set(self.account.session_kind == "cn_futures")
        try:
            return self.read_quotes(symbols) if symbols else {}
        finally:
            catalog_execution.catalog_frozen.reset(token)

    def read_assets(self, *, positions="broker", execution=None):
        """读取账户资产及持仓。"""
        return self.account.plugin.read_assets(self.account, positions=positions, execution=execution)

    def cash_flows(self):
        """查询账户出入金流水。"""
        if read := self.account.plugin.read_income:
            return to_payload(read(self.account), mode="json")
        raise NotImplementedError("该交易接口暂不支持出入金流水查询")

    def income(self, day):
        """查询指定日期的损益流水。"""
        if read := self.account.plugin.read_income:
            return read(self.account, day)
        raise NotImplementedError("该交易接口暂不支持损益流水查询")

    def initial_assets(self, expected, require_positions=False, quantity=False):
        """优先复用本轮执行已核准的持仓基准。"""
        ledger = self.account.ledger
        execution = ledger.initial_execution(expected, require_positions)
        if execution is not None:
            return ledger.read_assets(None, execution=execution)
        return self.read_assets(execution=expected)

    def pending_orders(self, symbol=None):
        """核对委托后返回对应品种的账本视图。"""
        if symbol is not None:
            symbol = self.account.plugin.canonicalize_symbol(symbol)
        self.refresh_orders(symbol)
        return self.account.ledger.pending(symbol)

    def refresh_orders(self, symbol: str | None = None, reservation: int | None = None) -> None:
        """一次柜台查询更新同一账户委托索引，执行引擎无需导出订单列表。"""
        sync_orders(
            self.account.ledger,
            partial(dispatch, self.account, ticket=reservation),
            partial(self._read_pending, symbol),
            force=True,
            symbol=symbol,
        )

    def order_trades(self, symbol, order_id, reservation=None):
        """按规范标的和委托号读取逐笔。"""
        return self._query_trades(self.account.plugin.canonicalize_symbol(symbol), order_id, reservation)

    def _query_trades(self, symbol, order_id, reservation):
        return dispatch(
            self.account,
            "query_trades",
            lambda: self._read_trades(symbol, order_id),
            symbol=symbol,
            ticket=reservation,
            metadata={"order_id": str(order_id)},
        )

    def reconcile_order(self, symbol: str, order_id: str, reservation: int | None = None) -> Order | None:
        """执行核对、管理查询及清理共用一次单笔查询授权。"""

        def reconcile():
            watermark = self.account.ledger.order_version
            report = self._read_order(symbol, order_id)
            return self._accept_order_query((symbol, order_id), report, watermark, project=reservation is None)

        return dispatch(
            self.account,
            "query_order",
            reconcile,
            symbol=symbol,
            ticket=reservation,
            metadata={"order_id": str(order_id)},
        )

    def _accept_order_query(
        self, key: tuple[str, str], report: Order | None, watermark: int, *, project: bool
    ) -> Order | None:
        reconciled = getattr(self, "order_reconciled", None)
        terminal, repair = self.account.ledger.accept_confirmation(
            key, report, watermark, project=project or reconciled is not None
        )
        if terminal is not None and reconciled is not None:
            reconciled(terminal)
        if repair:
            try:
                self.repair_order_trades(*key)
            except (MemoryError, ExecutionTerminated):
                raise
            except Exception as exc:
                self.account.logger.warning(f"订单 {key} 已确认终态，但成交明细补查失败: {exc}")
        return terminal

    def repair_order_trades(self, symbol: str, order_id: str, reservation: int | None = None) -> None:
        """执行账本下发的成交补查，按实时成交入口逐笔交付。"""
        rows = self._query_trades(symbol, order_id, reservation)
        deliver_trades(self, rows, symbol, order_id)

    def recent_orders(self, symbol: str | None = None) -> list[Order]:
        """读取交易接口可查询的近期委托，具体时间范围由交易接口声明。"""
        return dispatch(self.account, "query_order", lambda: self._read_recent_orders(symbol), symbol=symbol)

    def recent_trades(self, symbol: str | None = None) -> list[Trade]:
        """读取账户近期逐笔成交，不按某一次 execution 过滤。"""
        return dispatch(self.account, "query_trades", lambda: self._read_recent_trades(symbol), symbol=symbol)

    def _read_pending(self, symbol):
        return self.get_pending_orders(symbol)

    def _read_order(self, symbol, order_id):
        return self.reconcile_terminal_order(symbol, order_id)

    def _read_trades(self, symbol, order_id):
        return self.query_trades(symbol, order_id)

    def _read_recent_orders(self, symbol):
        return self.query_recent_orders(symbol)

    def _read_recent_trades(self, symbol):
        return self.query_recent_trades(symbol)

    def send_order(self, authorize, symbol, direction, order_type, volume, price, **kwargs):
        """在实际发送委托时确认授权。"""
        kwargs["quantity_aligned"] = self.account.ledger.execution is not None
        authorize()
        return self.place_order(
            symbol=symbol, direction=direction, order_type=order_type, volume=volume, price=price, **kwargs
        )

    def send_cancel(self, symbol, order_id, authorize, event_id):
        """提交撤单并返回柜台受理结果。"""
        authorize()
        if self.account.plugin.cancel_returns_order:
            return self._cancel_and_confirm(symbol, order_id)
        return self.cancel_order(symbol, order_id)

    def _cancel_and_confirm(self, symbol: str, order_id: str) -> bool:
        """按撤单前的委托版本核对柜台应答。"""
        watermark = self.account.ledger.order_version
        try:
            reply = self.cancel_order(symbol, order_id)
        except (MemoryError, ExecutionTerminated):
            raise
        except Exception as exc:
            # 限流期间先反馈额度，不再立即发送核对请求。
            if getattr(exc, "rate_limit_observation", None) is not None or self.account.ledger.execution is not None:
                raise
            if self.reconcile_order(symbol, order_id) is None:
                raise
        else:
            self._accept_order_query((symbol, order_id), reply, watermark, project=False)
        return True

    def signal_parameters(self, symbols):
        """读取信号账户的品种参数。"""
        if not self.account.plugin.signal_parameters:
            raise NotImplementedError("交易接口不支持合约参数")
        return self.account.plugin.signal_parameters(self.account, symbols)
