"""重启后即使无人打开页面，账户也必须按实际保护量退出且仅退出一次。"""

import asyncio
import json

import pytest

from axile.algorithms.core.context import AlgorithmContext
from axile_protocol import account_pb2 as pb
from tests.support._business_facts_test_support import rows
from tests.workflows.test_account_rpc import account_rpc, when_idle
from tests.workflows.test_execution_lifecycle import snapshot
from tests.workflows.test_virtual_broker import assets, finish
from tests.workflows.test_virtual_broker import portfolio as portfolio


async def protected_buy(ctx, **kwargs):
    plan = {
        "id": "protected-buy",
        "rules": [
            {"kind": "take_profit", "ticks": 3},
            {"kind": "stop_loss", "ticks": 5},
            {"kind": "exit_at", "trading_minutes": 1},
        ],
    }
    return await ctx.submit_protected(plan, **kwargs)


async def activated_group(stub, clock):
    async with asyncio.timeout(6):
        frame = await snapshot(stub, pb.WatchRequest.CONDITIONAL_DETAIL)
        while frame.conditional_summary.monitoring != 3:
            clock.advance_to(clock.time_us() + 100_000)
            await asyncio.sleep(0.01)
            frame = await snapshot(stub, pb.WatchRequest.CONDITIONAL_DETAIL)
    (group,) = frame.conditional_groups
    return group


@pytest.mark.anyio
async def test_protection_survives_account_restart_without_client_sync(portfolio, monkeypatch):
    with monkeypatch.context() as patch:
        patch.setattr(AlgorithmContext, "submit", protected_buy)
        async with account_rpc(portfolio) as (stub, _, clock, _):
            await when_idle(stub.Sync, pb.SyncRequest(facts=[pb.ASSETS]))
            buy = pb.ExecuteRequest(command_id="buy", kind=pb.ExecuteRequest.REBALANCE, trigger_source="manual")
            await finish(stub, clock, await stub.Execute(buy))
            group = await activated_group(stub, clock)
            assert (group.remaining, group.average, group.relation) == (10, 10, "OTOCO")
            assert [order.level for order in group.orders[:2]] == pytest.approx([10.03, 9.95])

    async with account_rpc(portfolio) as (stub, _, clock, _):
        clock.advance_to(clock.time_us() + 62_000_000)
        async with asyncio.timeout(6):
            while rows(portfolio, "conditional_group"):
                clock.advance_to(clock.time_us() + 300_000)
                await asyncio.sleep(0.02)
        (row,) = rows(portfolio, "conditional_audit")
        audit = json.loads(row["document"])
        assert (row["group_id"], row["taken"], audit["state"]) == ("protected-buy", 1, "closed")
        assert (len(audit["exits"]), audit["closed"]) == (1, 10)
        assert not (await assets(stub)).positions
        frame = await snapshot(stub, pb.WatchRequest.CONDITIONAL_SUMMARY)
        assert frame.HasField("conditional_summary")
        assert frame.conditional_summary.active == 0
