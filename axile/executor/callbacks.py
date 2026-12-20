"""行情回调。"""

import threading
from collections.abc import Callable, Iterable

from loguru import logger

from axile.server._native._trading import PriceData

type PriceDataCallback = Callable[[PriceData], None]


type Subscription[T] = tuple[T, frozenset[str]]


class CallbackDispatcher:
    """在锁内读取监听者列表，释放锁后交付行情。"""

    def __init__(self) -> None:
        self._price_callbacks: list[Subscription[PriceDataCallback]] = []
        self._callbacks_lock = threading.Lock()

        self._stats = {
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

    def register_price_callback(self, callback: PriceDataCallback, symbols: Iterable[str] | None = None) -> None:
        """注册行情回调。"""
        self._register(self._price_callbacks, self._subscription(callback, symbols))

    def unregister_price_callback(self, callback: PriceDataCallback, symbols: Iterable[str] | None = None) -> None:
        """注销行情回调。"""
        self._unregister(self._price_callbacks, self._subscription(callback, symbols))

    @staticmethod
    def _notify(callbacks: list[Subscription[PriceDataCallback]], value: PriceData) -> None:
        for callback, symbols in callbacks:
            if symbols and value.symbol not in symbols:
                continue
            try:
                callback(value)
            except Exception:
                logger.exception("回调执行失败")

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
            self._price_callbacks.clear()
        logger.info("已清除所有回调函数")


def on_quote(runtime, ledger, quote=None, *, notify=True):
    """仅交付当前连接的行情，并保留原有录制和通知顺序。"""
    from axile.executor.replay_actions import record_quote
    from axile.ledger import AccountEvent

    if runtime.ledger is not ledger:
        return
    if notify:
        ledger.changed(AccountEvent.QUOTE)
    if quote is not None:
        record_quote(runtime, quote)
        runtime._callback_dispatcher.dispatch_price_data(quote)
