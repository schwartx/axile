"""委托、成交和行情回调。"""

import threading
from collections.abc import Callable, Iterable

from loguru import logger

from axile.server._native._trading import Order, PriceData, Trade

type OrderUpdateCallback = Callable[[Order], None]
type TradeCallback = Callable[[Trade], None]
type PriceDataCallback = Callable[[PriceData], None]


type Subscription[T] = tuple[T, frozenset[str]]


class CallbackDispatcher:
    """在锁内读取监听者列表，释放锁后交付回报。"""

    def __init__(self) -> None:
        self._order_callbacks: list[Subscription[OrderUpdateCallback]] = []
        self._trade_callbacks: list[Subscription[TradeCallback]] = []
        self._price_callbacks: list[Subscription[PriceDataCallback]] = []
        self._callbacks_lock = threading.Lock()

        self._stats = {
            "order_updates_received": 0,
            "trade_records_received": 0,
            "price_updates_received": 0,
        }

    @staticmethod
    def _subscription[T](callback: T, symbols: Iterable[str] | None) -> Subscription[T]:
        return callback, frozenset(symbol for symbol in symbols or () if symbol)

    def _register[T](self, callbacks: list[T], callback: T) -> None:
        with self._callbacks_lock:
            if callback not in callbacks:
                callbacks.append(callback)

    def _unregister[T](self, callbacks: list[T], callback: T) -> None:
        with self._callbacks_lock:
            if callback in callbacks:
                callbacks.remove(callback)

    def register_order_callback(self, callback: OrderUpdateCallback, symbols: Iterable[str] | None = None) -> None:
        """注册委托回调。"""
        self._register(self._order_callbacks, self._subscription(callback, symbols))

    def register_trade_callback(self, callback: TradeCallback, symbols: Iterable[str] | None = None) -> None:
        """注册成交回调。"""
        self._register(self._trade_callbacks, self._subscription(callback, symbols))

    def register_price_callback(self, callback: PriceDataCallback, symbols: Iterable[str] | None = None) -> None:
        """注册行情回调。"""
        self._register(self._price_callbacks, self._subscription(callback, symbols))

    def unregister_order_callback(self, callback: OrderUpdateCallback, symbols: Iterable[str] | None = None) -> None:
        """注销委托回调。"""
        self._unregister(self._order_callbacks, self._subscription(callback, symbols))

    def unregister_trade_callback(self, callback: TradeCallback, symbols: Iterable[str] | None = None) -> None:
        """注销成交回调。"""
        self._unregister(self._trade_callbacks, self._subscription(callback, symbols))

    def unregister_price_callback(self, callback: PriceDataCallback, symbols: Iterable[str] | None = None) -> None:
        """注销行情回调。"""
        self._unregister(self._price_callbacks, self._subscription(callback, symbols))

    @staticmethod
    def _notify[T: (Order, Trade, PriceData)](callbacks: list[Subscription[Callable[[T], None]]], value: T) -> None:
        for callback, symbols in callbacks:
            if symbols and value.symbol not in symbols:
                continue
            try:
                callback(value)
            except Exception:
                logger.exception("回调执行失败")

    def dispatch_order_update(self, order: Order) -> None:
        """分发委托回报。"""
        with self._callbacks_lock:
            self._stats["order_updates_received"] += 1
            callbacks = self._order_callbacks.copy()
        self._notify(callbacks, order)

    def dispatch_trade_record(self, trade: Trade) -> None:
        """分发成交回报。"""
        with self._callbacks_lock:
            self._stats["trade_records_received"] += 1
            callbacks = self._trade_callbacks.copy()
        self._notify(callbacks, trade)

    def dispatch_price_data(self, price_data: PriceData) -> None:
        """分发行情。"""
        with self._callbacks_lock:
            self._stats["price_updates_received"] += 1
            callbacks = self._price_callbacks.copy()
        self._notify(callbacks, price_data)

    def get_callback_count(self) -> dict[str, int]:
        """
        获取当前注册的回调函数数量.

        Returns
        -------
        dict[str, int]
            包含各类对外回调数量的字典。
        """
        with self._callbacks_lock:
            return {
                "order_callbacks": len(self._order_callbacks),
                "trade_callbacks": len(self._trade_callbacks),
                "price_callbacks": len(self._price_callbacks),
            }

    def get_stats(self) -> dict[str, int]:
        """
        获取回调统计信息.

        Returns
        -------
        dict[str, int]
            包含各类回调累计接收次数的字典。
        """
        return self._stats.copy()

    def clear_all_callbacks(self) -> None:
        """清除所有注册的回调函数."""
        with self._callbacks_lock:
            self._order_callbacks.clear()
            self._trade_callbacks.clear()
            self._price_callbacks.clear()
        logger.info("已清除所有回调函数")
