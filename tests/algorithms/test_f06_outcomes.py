"""持仓未知时禁止进入策略，连获取行情也不需要。"""

from unittest.mock import Mock

import pytest

from axile.executor.models.execution_result import ExecutionStatus
from axile.executor.models.unified_account_assets import UnifiedAccountAssets
from tests.trading.test_execution_phase_settlement import engine, inputs


@pytest.mark.parametrize("source",["unavailable","assumed","error"])
def test_algorithm_does_not_trade_when_start_snapshot_is_unknown(source):
    assets=UnifiedAccountAssets(available_cash=1,total_asset=1,market_value=0,positions=[],source=source)
    e=engine([assets])
    e.owner.get_market_data=Mock()
    e.owner.place_order=Mock()
    result=e.run(inputs(e,buy=False))
    assert result.status==ExecutionStatus.FAILED
    e.owner.get_market_data.assert_not_called()
    e.owner.place_order.assert_not_called()
