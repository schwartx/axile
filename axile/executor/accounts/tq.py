"""天勤账户的同批观测和交易回报。"""

from typing import Literal

from axile.executor.abstract_executor.base import Broker
from axile.executor.account_estimate import estimate_last
from axile.executor.catalog_execution import CatalogExecutionMixin
from axile.server._native._trading import AccountAssets, Trade


class TQAccount(CatalogExecutionMixin, Broker):
    """SDK 线程内确认委托和观测版本，等待行情期间不阻塞后续回报。"""

    def estimate_equity(self, *, subscribed: bool = True):
        """只读已接收的行情。"""
        return estimate_last(self.account_orders, self._quotes) if subscribed else None

    def get_account_assets(self, *, positions: Literal["local", "broker"] = "broker") -> AccountAssets:
        """执行期复用本轮持仓，单独更新资金时核对查询版本。"""
        if positions == "local":
            revision = self.ledger.revision
            cash = self._query_cash()
            return self.account_orders.refresh_cash(revision, cash.total_asset, cash.available_cash)
        if self.ledger.execution is not None:
            return self.read_execution_assets(self.account_execution_id or self.ledger.execution)
        return self._get_account_assets(valuation_cache_only=False)

    def _load_initial_assets(self, quantity: bool) -> AccountAssets:
        if quantity:
            return self._get_account_assets(valuation_cache_only=True)
        return self.get_account_assets()

    def _get_account_assets(self, *, valuation_cache_only):
        execution = self.account_execution_id

        def orders(read):
            if not self.ledger.complete:
                self.accept_order_set(read)

        assets, fills, revision = self._query_account(
            on_orders=orders,
            observed=lambda: self.ledger.revision,
            valuation_cache_only=valuation_cache_only,
        )
        return self.account_orders.remember_assets(assets, execution, revision=revision, confirmed=fills)

    def accept_order_set(self, read):
        """读到不完整的委托集合时同步撤销旧状态。"""
        watermark = self.ledger.order_version
        try:
            orders = read()
            accepted = self.account_orders.replace(orders, watermark, drop_missing=True)
            return orders, accepted
        except (ValueError, TypeError, KeyError, RuntimeError):
            self.order_report_failed("天勤委托截面不完整，等待重新同步")
            raise

    def close_offset(self, symbol, sell, volume):
        """独立平仓要求先取得持仓。"""
        if not self.ledger.has_basis:
            self.get_account_assets()
        return self._single_close_offset(symbol, sell, volume)

    def record_trade(self, trade: Trade) -> bool:
        """用合约乘数将当日成交写入账户账本。"""
        instrument = self._catalog_records.get(trade.native_symbol)
        return self.account_orders.trade(
            trade,
            instrument.multiplier if instrument else None,
            cash_stock=False,
            require_close_split=True,
        )
