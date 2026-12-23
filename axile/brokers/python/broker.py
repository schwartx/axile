"""账户与交易 SDK 的边界。"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

from loguru import logger as default_logger

from axile.brokers.python.connection_state import ConnectionMonitor
from axile.brokers.python.market_data import MarketDataStatus
from axile.shared._native._trading import AccountQuotes
from axile.shared.order_param_model import OrderParamModel


def _ignore(*args, **kwargs):
    pass


class Broker:
    """单个账户的交易接口。构造时不打开网络连接。"""

    # PyO3 适配器在调用 bind_account 和 connect 前注入。
    events: Any
    login_account: Callable | None
    order_param_model: OrderParamModel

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

    def _setup(self) -> None:
        """初始化 SDK 的本地状态。"""

    def before_close(self) -> None:
        """停止接收回报并释放订阅。"""

    def _close(self) -> None:
        """由 SDK 实现释放连接。"""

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

    def login(self):
        """仅在用户要求登录行情终端时调用。"""
        if self.login_account is not None:
            self.login_account(self.account_config)

    def initialize_websocket(self, symbols):
        """仅在订阅和读取快照分开的 SDK 中显式增订。"""

    def market_data_status(self) -> MarketDataStatus:
        """没有独立行情连接的柜台不报告就绪。"""
        return "uninitialized"

    def market_status(self):
        """读取行情链路状态。"""
        try:
            return self.market_data_status()
        except Exception:
            return "unavailable"

    def split_positions(self):
        """判断持仓是否区分多空方向。"""
        return self.order_param_model in (OrderParamModel.OFFSET, OrderParamModel.POSITION_SIDE)
