"""共享的订单状态及账户超时默认值。"""

from axile.shared.constants.order_status import OrderStatus

DEFAULT_EXECUTION_TIMEOUT_SECONDS = 180
DEFAULT_CLEAR_TIMEOUT_SECONDS = 120


__all__ = ["DEFAULT_CLEAR_TIMEOUT_SECONDS", "DEFAULT_EXECUTION_TIMEOUT_SECONDS", "OrderStatus"]
