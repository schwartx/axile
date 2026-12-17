"""持仓未知时禁止进入策略，连获取行情也不需要。"""

from unittest.mock import Mock

import pytest

from axile.executor.models.execution_result import ExecutionStatus
from axile.server._native._trading import AccountAssets
from tests.trading.test_execution_phase_settlement import channel, inputs, run_plan


@pytest.mark.parametrize("source", ["unavailable", "assumed", "error"])
def test_algorithm_does_not_trade_when_start_snapshot_is_unknown(source):
    assets = AccountAssets(available_cash=1, total_asset=1, market_value=0, positions=[], source=source)
    e = channel([assets])
    e.get_market_data = Mock()
    result = run_plan(e, inputs(e, buy=False))
    assert result.status == ExecutionStatus.FAILED
    e.get_market_data.assert_not_called()
    assert not result.symbol_results["rb2610"].orders
