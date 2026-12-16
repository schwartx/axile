"""持仓未知时禁止算法下单。"""

from contextlib import nullcontext
from unittest.mock import MagicMock

import pytest

from axile.executor.account_orders import LedgerAdapter
from axile.executor.algorithms.core.base import AlgorithmInput
from axile.executor.algorithms.defaults.pov import impl as pov
from axile.executor.algorithms.defaults.single_maker import impl as maker
from axile.executor.algorithms.defaults.twap import impl as twap
from axile.executor.models.execution_result import ExecutionStatus
from axile.executor.models.unified_account_assets import UnifiedAccountAssets


@pytest.mark.parametrize(
    "entry,params,source",
    [
        (maker.single_maker_callback, maker.SingleMakerParams(), "unavailable"),
        (twap.twap, twap.TwapParams(), "assumed"),
        (pov.pov, pov.PovParams(), "error"),
    ],
)
def test_algorithm_does_not_trade_when_start_snapshot_is_unknown(entry, params, source):
    executor = MagicMock()
    executor.symbol = "rb2610"
    executor.get_account_assets.return_value = UnifiedAccountAssets(
        available_cash=1, total_asset=1, market_value=0, positions=[], source=source
    )
    book = LedgerAdapter()
    book.remember_assets(executor.get_account_assets.return_value, "round", rows=[])
    executor.ledger = book.ledger
    executor.execution_book.return_value = nullcontext((book.ledger, "round"))
    result = entry(executor, AlgorithmInput(symbol="rb2610", target_volume=2, trade_rule={}, params=params))
    assert result.status == ExecutionStatus.FAILED
    executor.get_market_data.assert_not_called()
    assert result.orders == []
    executor.place_order.assert_not_called()
