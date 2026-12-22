"""虚拟柜台的结算游标、持仓成本和手续费必须跨会话保留。"""

import asyncio
import json

import pytest

from axile.algorithms.utils.clock import clock_now_ms
from axile.brokers.local.broker import LocalBroker
from axile.shared._native._trading import PriceData
from axile.shared.db.models import now_str
from axile.shared.protocol import account_pb2 as pb
from axile.shared.repositories import get_account
from tests.support._business_facts_test_support import rows, sql
from tests.support._execution_test_support import signal_account
from tests.workflows.test_account_rpc import account_rpc


def quotes(code, symbols):
    return {
        s: PriceData(
            symbol=s,
            last_price=10.0,
            trading_day="20261218",
            price_tick=0.01,
            volume_multiple=10,
            bids=[(9.99, 1000.0)],
            asks=[(10.0, 1000.0)],
            volume=100.0,
            timestamp=clock_now_ms(),
            update_time=now_str(),
        )
        for s in symbols
    }


def contracts(broker, symbols):
    return {
        s: dict(
            instrument_id=s,
            volume_multiple=10,
            long_ratio=0.1,
            short_ratio=0.1,
            open_ratio=0.001,
            close_ratio=0.001,
            close_today_ratio=0.001,
        )
        for s in symbols
    }


@pytest.fixture
def portfolio(native_database, monkeypatch):
    code = "def calculate_portfolio(context): return {'rb2705': 1000 / context.account.total_asset}"
    sql(
        native_database,
        "INSERT INTO portfolio (id,name,market,custom_calc_py_code,created_at_us,updated_at_us) VALUES (1,?,?,?,?,?)",
        ("test", "cn_futures", code, 0, 0),
    )
    signal_account(native_database, monkeypatch, portfolio_id=1)
    monkeypatch.setattr("axile.brokers.local.broker.read_custom_quotes", quotes)
    monkeypatch.setattr(LocalBroker, "contract_parameters", contracts)
    return native_database


async def finish(stub, clock, accepted):
    query = pb.ExecutionQuery(execution_id=accepted.execution_id)
    async with asyncio.timeout(6):
        while (result := await stub.GetExecution(query)).status == "RUNNING":
            clock.advance_to(clock.time_us() + 100_000)
            await asyncio.sleep(0.01)
    assert result.status == "SUCCEEDED", result


async def buy_and_update_config(stub, clock):
    order = pb.ExecuteRequest(command_id="buy", kind=pb.ExecuteRequest.REBALANCE, trigger_source="manual")
    buy = await stub.Execute(order)
    patch = b'{"long_leverage":3,"execution_timeout":65,"clear_timeout":90,"backtest_fee_rate":0.001}'
    receipt = await stub.UpdateConfig(pb.ConfigUpdate(patch_json=patch))
    assert receipt.deferred
    await finish(stub, clock, buy)
    updated = await stub.WaitConfig(receipt, timeout=3)
    config = json.loads(updated.result_json)["account"]
    assert (config["execution_timeout"], config["clear_timeout"], config["long_leverage"]) == (65, 90, 3)


async def assets(stub):
    return json.loads((await stub.GetAssets(pb.Empty())).assets_json)


@pytest.mark.anyio
async def test_virtual_broker_preview_fill_restore_and_clear(portfolio):
    async with account_rpc(portfolio) as (stub, _, clock, _):
        connect = pb.ConnectRequest(force=True)
        assert (await stub.Connect(connect, timeout=5)).ready
        plan = await stub.PlanRebalance(pb.PortfolioRequest(portfolio_id=1), timeout=5)
        assert json.loads(plan.rows_json)[0]["delta"] == 10, plan
        assert not rows(portfolio, "execution_order")
        await stub.Disconnect(pb.Empty())

        await buy_and_update_config(stub, clock)
        bought = await assets(stub)
        assert (bought["total_asset"], bought["available_cash"]) == (9999, 9899)
        await stub.Disconnect(pb.Empty())
        # 重连需要再次查单，先走过最后一次查单的 100 ms 间隔。
        clock.advance_to(clock.time_us() + 100_000)
        assert (await stub.Connect(connect, timeout=5)).ready
        assert len(rows(portfolio, "account_trade")) == 1
        assert (await assets(stub))["total_asset"] == 9999

        clear = pb.ExecuteRequest(command_id="clear", kind=pb.ExecuteRequest.CLEAR_POSITIONS, trigger_source="manual")
        await finish(stub, clock, await stub.Execute(clear))
        stopped = await get_account(1)
        assert stopped and not stopped.is_started
        closed = await assets(stub)
        assert not closed["positions"] and closed["total_asset"] == pytest.approx(9997.001)
