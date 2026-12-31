"""重启后即使无人打开页面，同合约两组必须各退出一次，并保留未保护底仓。"""

import asyncio
import json

import pytest

from axile.algorithms.core.context import AlgorithmContext
from axile_protocol import account_pb2 as pb
from tests.conftest import native_store_call
from tests.support._business_facts_test_support import rows
from tests.workflows.test_account_rpc import account_rpc, when_idle
from tests.workflows.test_execution_lifecycle import snapshot
from tests.workflows.test_virtual_broker import assets, finish
from tests.workflows.test_virtual_broker import portfolio as portfolio

submit_entry = AlgorithmContext.submit


async def protected_buy(ctx, **kwargs):
    kwargs["quantity"] = 2
    await submit_entry(ctx, **kwargs)
    plan = {
        "id": "protected-buy",
        "rules": [
            {"kind": "take_profit", "ticks": 3},
            {"kind": "stop_loss", "ticks": 5},
            {"kind": "exit_at", "trading_minutes": 1},
        ],
    }
    kwargs["quantity"] = 3
    await ctx.submit_protected(plan, **kwargs)
    kwargs["quantity"] = 5
    return await ctx.submit_protected(dict(plan, id="second"), **kwargs)


async def activated_groups(stub, clock):
    async with asyncio.timeout(6):
        frame = await snapshot(stub, pb.WatchRequest.CONDITIONAL_DETAIL)
        while frame.conditional_summary.monitoring != 6:
            clock.advance_to(clock.time_us() + 100_000)
            await asyncio.sleep(0.01)
            frame = await snapshot(stub, pb.WatchRequest.CONDITIONAL_DETAIL)
    return sorted(frame.conditional_groups, key=lambda g: g.id)


@pytest.mark.anyio
@pytest.mark.parametrize(
    "portfolio", [{"algorithm": {"method": "SINGLE-MAKER", "implementation": "python", "params": {}}}], indirect=True
)
async def test_protection_survives_account_restart_without_client_sync(portfolio, monkeypatch):
    # Exercise the Python adapter explicitly. SINGLE-MAKER defaults to Rust.
    monkeypatch.setattr(AlgorithmContext, "submit", protected_buy)
    async with account_rpc(portfolio) as (stub, _, clock, _):
        await when_idle(stub.Sync, pb.SyncRequest(facts=[pb.ASSETS]))
        buy = pb.ExecuteRequest(command_id="buy", kind=pb.ExecuteRequest.REBALANCE, trigger_source="manual")
        await finish(stub, clock, await when_idle(stub.Execute, buy))
        group, second = await activated_groups(stub, clock)
        assert (group.remaining, group.average, group.relation) == (3, 10, "OTOCO")
        assert second.remaining == 5
        assert [order.level for order in group.orders[:2]] == pytest.approx([10.03, 9.95])

    # 只有源账户能恢复执行。传送的快照一旦带走活动组，接收端启动也会报单。
    history = portfolio.with_name("history.db")
    request = dict(action="export", snapshot=str(history), end_us=1_898_000_000_000_000)
    native_store_call(portfolio, "transfer_data", request)
    assert not rows(history, "conditional_group")
    async with account_rpc(portfolio) as (stub, _, clock, _):
        clock.advance_to(clock.time_us() + 62_000_000)
        async with asyncio.timeout(6):
            while rows(portfolio, "conditional_group"):
                clock.advance_to(clock.time_us() + 300_000)
                await asyncio.sleep(0.02)
        audits = sorted(rows(portfolio, "conditional_audit"), key=lambda row: row["group_id"])
        assert [r["group_id"] for r in audits] == ["protected-buy", "second"]
        assert [r["taken"] for r in audits] == [1, 1]
        docs = [json.loads(r["document"]) for r in audits]
        assert [(len(g["exits"]), g["closed"]) for g in docs] == [(1, 3), (1, 5)]
        (base,) = (await assets(stub)).positions
        assert base.volume == 2
        frame = await snapshot(stub, pb.WatchRequest.CONDITIONAL_SUMMARY)
        assert frame.HasField("conditional_summary") and frame.conditional_summary.active == 0
