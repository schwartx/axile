"""行情回调。"""

from collections.abc import Callable

from axile.shared._native._trading import CallbackDispatcher as CallbackDispatcher
from axile.shared._native._trading import PriceData

type PriceDataCallback = Callable[[PriceData], None]
type Subscription = tuple[PriceDataCallback, frozenset[str]]


def on_quote(runtime, broker, quote=None, *, notify=True):
    """仅交付当前连接的行情，并保留原有录制和通知顺序。"""
    from axile.brokers.replay_actions import record_quote

    if runtime.broker is not broker:
        return
    dispatcher = runtime._callback_dispatcher
    if notify:
        runtime.changed("QUOTE")
    if quote is not None:
        record_quote(runtime, quote)
        dispatcher.dispatch_price_data(quote)
