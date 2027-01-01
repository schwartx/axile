"""虚拟柜台的结算游标、持仓成本和手续费必须跨会话保留。"""

import asyncio
import json
from datetime import UTC
from functools import partial

import pytest

from axile.algorithms.utils.clock import clock_now_iso, clock_now_ms
from axile.shared._native._trading import PriceData
from axile_protocol import account_pb2 as pb
from axile_protocol.quota_pb2 import Field, Object
from tests.conftest import native_store_call
from tests.support._business_facts_test_support import rows, sql
from tests.support._execution_test_support import create_portfolio, signal_account, stock_account
from tests.workflows.test_account_rpc import account_rpc, when_idle


def quotes(code, symbols, starts=None, *, ask=10.0):
    return {
        s: PriceData(
            symbol=s,
            last_price=10.0,
            trading_day="20261218",
            price_tick=0.01,
            volume_multiple=10,
            bids=[(9.99, 1000.0)],
            asks=[(ask, 1000.0)],
            volume=100.0,
            timestamp=clock_now_ms(),
            update_time=clock_now_iso(tz=UTC),
        )
        for s in symbols
    }


@pytest.fixture(autouse=True)
def market_push(monkeypatch):
    from axile.brokers.local import quotes as source

    def subscribe(config, symbols, emit):
        for row in source.read_custom_quotes(config["code"], symbols).values():
            emit(row)
        return lambda: None

    monkeypatch.setattr(source, "subscribe_quotes", subscribe)


@pytest.fixture
def portfolio(native_database, monkeypatch, request, market_push):
    code = "def calculate_portfolio(context): return {'rb2705': 1000 / context.account.total_asset}"
    options = getattr(request, "param", {})
    strategy = options.get("decision", {}).get("mode") == "strategy"
    if not strategy:
        create_portfolio(native_database, "cn_futures", code)
    signal_account(native_database, portfolio_id=None if strategy else 1, **options)
    monkeypatch.setattr("axile.brokers.local.quotes.read_custom_quotes", quotes)
    rules = native_database.parent / f"{native_database.name}.product-rules"
    rules.mkdir(exist_ok=True)
    values = dict(
        volume_multiple=10,
        tick=0.01,
        long_ratio=0.1,
        short_ratio=0.1,
        open_ratio=0.001,
        close_ratio=0.001,
        close_today_ratio=0.001,
    )
    (rules / "SHFE.rb.json").write_text(json.dumps({"values": values}))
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
    patch = Object(
        fields={
            "long_leverage": Field(integer=3),
            "execution_timeout": Field(integer=65),
            "clear_timeout": Field(integer=90),
            "backtest_fee_rate": Field(decimal=0.001),
        }
    )
    receipt = await stub.UpdateConfig(pb.ConfigUpdate(patch=patch))
    assert receipt.deferred
    await finish(stub, clock, buy)
    updated = await stub.WaitConfig(receipt, timeout=3)
    config = updated.account.fields
    assert config["execution_timeout"].integer == 65
    assert config["clear_timeout"].integer == 90
    assert config["long_leverage"].integer == 3


async def assets(stub):
    return (await stub.GetAssets(pb.Empty())).assets


@pytest.mark.anyio
async def test_virtual_broker_preview_fill_restore_and_clear(portfolio):
    async with account_rpc(portfolio) as (stub, _, clock, _):
        await when_idle(stub.Sync, pb.SyncRequest(facts=[pb.ASSETS]))
        plan = await when_idle(stub.PlanRebalance, pb.PortfolioRequest(portfolio_id=1))
        assert plan.rows[0].delta == 10, plan
        assert not rows(portfolio, "execution_order")

        await buy_and_update_config(stub, clock)
        bought = await assets(stub)
        assert (bought.total_asset, bought.available_cash) == (9999, 9899)

    async with account_rpc(portfolio) as (stub, _, clock, _):
        clock.advance_to(clock.time_us() + 60_000_000)
        await when_idle(stub.Sync, pb.SyncRequest(facts=[pb.ASSETS]))
        assert len(rows(portfolio, "account_trade")) == 1
        assert (await assets(stub)).total_asset == 9999

        clear = pb.ExecuteRequest(command_id="clear", kind=pb.ExecuteRequest.CLEAR_POSITIONS, trigger_source="manual")
        await finish(stub, clock, await stub.Execute(clear))
        stopped = await asyncio.to_thread(native_store_call, portfolio, "account_get", {"account_id": 1})
        assert not stopped["is_started"]
        closed = await assets(stub)
        assert not closed.positions and closed.total_asset == pytest.approx(9997.001)

        journal = await asyncio.to_thread(
            native_store_call, portfolio, "signal_records", {"account_id": 1, "include_simulation": True, "limit": 10}
        )
        clear_record, buy_record = journal["items"]
        assert clear_record["simulation"]["kind"] == "clear_positions"
        assert buy_record["simulation"]["strategy_target"] == {"rb2705": 0.1}


@pytest.fixture
def stock(native_database, monkeypatch):
    stock_account(native_database)
    monkeypatch.setattr("axile.brokers.local.quotes.read_custom_quotes", partial(quotes, ask=10.01))
    return native_database


async def stock_target(path, target, hour):
    code = f"def calculate_portfolio(context): return {{'mode':'quantity','targets':{{'600000.SH':{target}}}}}"
    sql(path, "UPDATE portfolio SET custom_calc_py_code=? WHERE id=1", (code,))
    async with account_rpc(path) as (stub, _, clock, _):
        clock.advance_to(clock.time_us() + hour * 3_600_000_000)
        order = pb.ExecuteRequest(command_id=f"stock-{hour}", kind=pb.ExecuteRequest.REBALANCE, trigger_source="manual")
        await finish(stub, clock, await when_idle(stub.Execute, order))
        (position,) = (await assets(stub)).positions
        return position.available_volume


@pytest.mark.anyio
async def test_stock_cash_uses_fill_but_equity_uses_last_price(stock):
    """有买卖价差时，成交后的持仓不能整仓改用成交价估值。"""
    await stock_target(stock, 300, 1)
    request = dict(account_id=1, limit=1, include_simulation=True)
    (record,) = native_store_call(stock, "signal_records", request)["items"]
    assert record["targets"] == {"600000.SH": 300}
    assert record["simulation"]["cash"] == 6998.50
    assert record["simulation"]["equity"] == 9998.50
    assert record["simulation"]["fee"] == 0.50


@pytest.mark.anyio
@pytest.mark.parametrize(("trade_n", "friday", "monday"), [(0, 200, 100), (1, 100, 100), (2, 100, 0)])
async def test_stock_sale_preserves_new_shares_and_prior_freeze_across_restart(stock, trade_n, friday, monday):
    """周五买入 100 再卖出 100。新仓按证券制度解冻，手工冻结的旧仓始终不可卖。"""
    sql(stock, "UPDATE security_catalog SET trade_n=?", (trade_n,))
    assert await stock_target(stock, 300, 1) == friday
    await stock_target(stock, 200, 2)
    async with account_rpc(stock) as (stub, _, clock, _):
        clock.advance_to(clock.time_us() + 73 * 3_600_000_000)
        await when_idle(stub.Sync, pb.SyncRequest(facts=[pb.ASSETS]))
        (position,) = (await assets(stub)).positions
        assert (position.volume, position.available_volume) == (200, monday)


@pytest.mark.anyio
async def test_odd_lot_target_keeps_existing_shares(native_database, monkeypatch):
    stock_account(native_database, volume=50, available=50)
    monkeypatch.setattr("axile.brokers.local.quotes.read_custom_quotes", partial(quotes, ask=10.01))
    assert await stock_target(native_database, 50, 1) == 50
