"""账户进程的原生 gRPC 接口。凭证、可执行对象和 SDK 对象均留在本机账户内。"""

from __future__ import annotations

import asyncio
import json
import re
from dataclasses import dataclass, field
from datetime import UTC
from typing import Any

from loguru import logger

from axile.channels import get_channel
from axile.common.serialization import parse_input, to_payload
from axile.executor.algorithms.utils.clock import clock_async_sleep, clock_monotonic, clock_now_iso, clock_now_ms
from axile.executor.instrument_catalog import CatalogError
from axile.server.account_orders import link_executions, merge_snapshot
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import replay
from axile.server.account_runtime.account_pb2_grpc import AccountServiceServicer
from axile.server.account_runtime.activity import read_activity, sync_activity
from axile.server.account_runtime.catalog import wire
from axile.server.account_runtime.execution import accept, terminate
from axile.server.account_runtime.orders import cancel_order, query_orders
from axile.server.account_runtime.runtime import Account, bounded
from axile.server.account_runtime.transport import PROTOCOL_VERSION, Busy, encode, is_web
from axile.server.account_runtime.watch import order_snapshot
from axile.server.db.models.account_order import OrderCancelRequest
from axile.server.execution.receipts import busy
from axile.server.native_store import native_call, native_operation
from axile.server.portfolio_runner import calculate_portfolio


@dataclass
class _OrdersState:
    lock: asyncio.Lock = field(default_factory=asyncio.Lock)
    receipts: dict[str, dict[str, Any]] = field(default_factory=dict)


_tasks: set[asyncio.Task] = set()


def _background(coroutine) -> asyncio.Task:
    """保留 HTTP 断开后仍在运行的任务，并读取其最终异常。"""
    task = asyncio.create_task(coroutine)
    _tasks.add(task)

    def completed(done):
        _tasks.discard(done)
        if not done.cancelled():
            done.exception()

    task.add_done_callback(completed)
    return task


class AccountService(AccountServiceServicer):
    """每个本地端点只服务一个已验证的账户。"""

    def __init__(self, runtime: Account):
        self.runtime = runtime
        self.shutdown = asyncio.Event()
        self.orders = _OrdersState()
        self._asset_task = None
        self._commands = {}
        self._syncs = {}
        self._connection_task = None
        self._connection_action = None

    async def Identify(self, request, context):
        """返回版本、账户、连接实例和配置身份。"""
        binding = self.runtime.state.binding
        return pb.Identity(
            protocol=PROTOCOL_VERSION,
            account_id=binding.account_id,
            instance_id=binding.instance_id,
            config_key=binding.config_key,
            manually_disconnected=self.runtime.disconnected,
        )

    async def Connect(self, request, context):
        """连接并确认交易事实。"""
        if not is_web(context.invocation_metadata()):
            return await self.runtime.connect(request.force, request.expected_trading_day, request.connect_account)
        if request.expected_trading_day:
            raise ValueError("手动连接不指定交易日")
        return await self._connection("login" if request.connect_account else "connect")

    async def Disconnect(self, request, context):
        """释放柜台资源，保留账户进程和订阅。"""
        return await self._connection("disconnect")

    async def _connection(self, action):
        task = self._connection_task
        if task is None or task.done():
            self._connection_action = action
            task = self._connection_task = _background(self._change_connection(action))
        elif self._connection_action != action:
            raise Busy("账户正在切换连接")
        return await asyncio.shield(task)

    async def _change_connection(self, action):
        runtime = self.runtime
        if runtime.task or runtime.slot.locked() or await busy(runtime.account_id):
            raise Busy("账户有待执行或正在执行的任务")
        async with runtime.admission:
            if runtime.task or runtime.pending or runtime.slot.locked():
                raise Busy("账户正在执行操作")
            if action == "disconnect":
                result = await runtime.disconnect()
            else:
                result = await runtime.connect(force=True, connect_account=action == "login")
        _strip_connection(result)
        return result

    async def Shutdown(self, request, context):
        """已受理执行保有槽位，不能直接销毁。"""
        if self.runtime.task or self.runtime.slot.locked() or self.runtime.admission.locked():
            raise Busy("账户正在执行操作")
        self.runtime.closing = True
        context.add_done_callback(lambda _: self.shutdown.set())
        return pb.Empty()

    async def Execute(self, request, context):
        """调仓受理与执行任务分离。"""
        return await asyncio.shield(accept(self.runtime, request))

    async def ClearPositions(self, request, context):
        """清仓与调仓共用账户准入。"""
        return await asyncio.shield(accept(self.runtime, request))

    async def GetExecution(self, request, context):
        """仅返回当前账户已受理的执行。"""
        from axile.server.execution.receipts import receipt

        async with self.runtime.admission:
            row = await receipt(request.execution_id, self.runtime.account_id)
        if not row or row.account_id != self.runtime.account_id:
            raise LookupError("未受理该执行")
        return pb.ExecutionStatus(execution_id=row.execution_id, status=row.status.value, kind=row.kind.value)

    async def Terminate(self, request, context):
        """明确终止一笔或账户全部执行。"""
        return await asyncio.shield(terminate(self.runtime, request))

    async def GetAssets(self, request, context):
        """读取已核对会话的资产。"""
        assets = await self.runtime.read(lambda executor: executor.get_account_assets())
        data = to_payload(assets, mode="json")
        return pb.Assets(
            total_asset=data["total_asset"],
            available_cash=data["available_cash"],
            market_value=data.get("market_value"),
            currency=data.get("currency"),
            update_time=data.get("update_time"),
            source=data.get("source"),
            assets_json=encode(data),
        )

    async def _require_idle(self):
        if await busy(self.runtime.account_id) or self.runtime.slot.locked() or self.runtime.task:
            raise Busy("账户正在执行或查询")

    async def refresh_assets(self):
        """账户进程持有查询槽直到可信观测落库。"""
        if self._asset_task is None or self._asset_task.done():
            self._asset_task = _background(self._sync_balances(assets=True))
        return await asyncio.shield(self._asset_task)

    async def _sync_balances(self, *, assets: bool):
        from axile.server.account_cash_flows import save_cash_flows
        from axile.server.asset_snapshots import save_manual_asset_snapshot

        runtime = self.runtime
        await self._require_idle()
        async with runtime.slot:
            account = await runtime.current()
            if assets:
                observation = await bounded(
                    runtime.read_sync, account, lambda broker: broker.get_account_assets(), seconds=30
                )
                await save_manual_asset_snapshot(runtime.account_id, to_payload(observation, mode="json"))
                runtime.state.changed.set()
            if not get_channel(str(account.trade_channel)).descriptor.cash_flow_sync:
                if not assets:
                    raise NotImplementedError("该渠道暂不支持流水同步，请手工录入")
                return "unsupported"
            try:
                rows = await bounded(
                    runtime.read_sync, account, lambda broker: broker.get_account_cash_flows(), seconds=30
                )
                await save_cash_flows(account, rows)
                return "updated"
            except Exception:
                if not assets:
                    raise
                logger.exception("资产已刷新，但账户流水同步失败 account_id={}", account.id)
                return "failed"

    async def GetIncomeStatement(self, request, context):
        """读取指定日期的收益明细。"""
        rows = await self.runtime.read(lambda executor: executor.get_income_statement(request.day))
        return pb.IncomeStatement(rows=[pb.Income(**to_payload(row, mode="json")) for row in rows])

    async def verify_orders(self, order=None):
        """全量核对追踪未确认回执；撤单后只核实指定委托。"""
        tracked = (
            [order]
            if order
            else [
                (item["symbol"], item["order_id"])
                for item in self.orders.receipts.values()
                if item["state"] not in {"terminal", "failed"}
            ]
        )
        reply = await self.runtime.order_operation(
            await self.runtime.current(),
            lambda executor: query_orders(self.runtime, executor, tracked, refresh=order is None),
        )
        merge_snapshot(order_snapshot(self.runtime.state.binding, reply), self.orders.receipts)

    async def GetRepairTrades(self, request, context):
        """用户发起的成交核对。"""
        trades = await self.runtime.order_operation(
            await self.runtime.current(), lambda executor: executor.query_repair_trades()
        )
        return pb.Trades(trades_json=[encode(row) for row in trades])

    async def CalculatePortfolio(self, request, context):
        """计算已保存的组合，进程间只传组合 ID 和试算选项。"""
        from axile.server.portfolio_function import PortfolioFunctionError

        if request.HasField("draft_source"):
            code = request.draft_source
        else:
            data = await native_operation("portfolio_query_json", {"op": "get", "portfolio_id": request.portfolio_id})
            code = json.loads(data)["custom_calc_py_code"]
        overrides = {key: getattr(request, key) for key in ("long_leverage", "short_leverage") if request.HasField(key)}
        output = {} if request.capture_output else None
        async with self.runtime.slot:
            try:
                target = await calculate_portfolio(
                    self.runtime,
                    await self.runtime.current(),
                    code,
                    trial=request.trial,
                    leverage_overrides=overrides,
                    output=output,
                )
            except PortfolioFunctionError as exc:
                from axile.server.error_details import json_error_value

                return pb.Portfolio(
                    output=output, validation_error_json=encode(json_error_value({"message": str(exc), **vars(exc)}))
                )
        return pb.Portfolio(
            mode=target.mode,
            targets=target.targets,
            closed_symbols=target.closed_symbols,
            reference_quotes_json=encode(target.reference_quotes),
            output=output,
        )

    async def MirrorQuota(self, request_iterator, context):
        """同步保管 Rust 额度水位，独立于展示快照。"""
        await self.runtime.quota.serve(context)

    async def ShareCatalog(self, request_iterator, context):
        """主进程提供目录，账户通过同一流共享静态资料。"""
        await self.runtime.catalog.serve(context)

    async def GetInstruments(self, request, context):
        """初始化中也能独立查询柜台，不能等交易槽位。"""
        return await native_call(self.runtime.catalog.fetch, request, context.time_remaining())

    async def _ctp(self, query):
        if str(self.runtime.config.trade_channel) != "ctp":
            raise NotImplementedError("此账户不支持该查询")
        return await self.runtime.read(query)

    async def _contract_rates(self, symbol, query):
        if len(symbol) > 32 or not re.fullmatch(r"[A-Za-z]+[0-9]{3,4}", symbol):
            raise ValueError("无效的期货合约")
        await self._require_idle()
        return pb.Rates(rates_json=encode(await self._ctp(query)))

    async def GetMarginRates(self, request, context):
        """查询保证金率。"""
        return await self._contract_rates(request.symbol, lambda broker: broker.query_margin_rates(request.symbol))

    async def GetSignalRates(self, request, context):
        """查询信号账户使用的费率。"""
        data = await self._ctp(lambda executor: executor.query_signal_rates(request.symbol))
        return pb.Rates(rates_json=encode(data))

    async def GetCommissionRates(self, request, context):
        """查询手续费率。"""
        return await self._contract_rates(request.symbol, lambda broker: broker.query_commission_rates(request.symbol))

    async def GetSettlementInfo(self, request, context):
        """读取并归档结算单。"""
        from axile.server.ctp_statements import archive_statements

        data = await self._ctp(lambda executor: executor.query_settlement_info(request.day))
        await archive_statements(self.runtime.config, data)
        return pb.Settlement(statement_json=encode(data))

    async def GetValuationQuotes(self, request, context):
        """在 RPC 剩余预算内获取可用的估值行情。"""
        deadline = clock_monotonic() + (context.time_remaining() or 5)

        def quotes(executor):
            rows = {}
            for symbol in request.symbols:
                if clock_monotonic() >= deadline:
                    break
                try:
                    rows[symbol] = encode(to_payload(executor.get_valuation_quote(symbol), mode="json"))
                except (CatalogError, ValueError):
                    continue
            return pb.Quotes(quotes_json=rows)

        return await self._ctp(quotes)

    async def GetProductInstruments(self, request, context):
        """按品种查询合约。"""
        timeout = context.time_remaining() or 5
        rows = await self._ctp(
            lambda executor: executor._query_catalog(list(request.symbols), timeout, by_product=True)
        )
        return pb.Instruments(rows=[wire(row) for row in rows])

    async def ConfigureReplay(self, request, context):
        """读取持久化录制意愿，按版本应用。"""
        config = replay.replay_config(await self.runtime.current())
        return await native_call(replay.configure_replay, self.runtime, config)

    async def GetReplayStatus(self, request, context):
        """只观察当前录制器，不连接渠道。"""
        return replay.replay_status(self.runtime)

    async def Watch(self, request, context):
        """同一份账本订阅，诊断字段只在本机进程间传输。"""
        import grpc

        if not _SYMBOL.fullmatch(request.activity_symbol) or request.activity_limit > 500:
            await context.abort(grpc.StatusCode.INVALID_ARGUMENT, "无效的记录范围")
        web = is_web(context.invocation_metadata())
        account = await self.runtime.current() if web else None
        if request.run_id or request.step_id:
            table = self.runtime.state.connection_table(request.run_id, request.step_id)
            if table is None:
                await context.abort(grpc.StatusCode.NOT_FOUND, "连接过程记录不存在或已被替换")
            yield pb.AccountUpdate(
                instance_id=self.runtime.state.binding.instance_id, connection_table_json=encode(table)
            )
            return
        async for frame in self.runtime.state.watch(self.runtime, request.equity):
            if web:
                _strip_diagnostics(frame)
            await self._attach_ledger(frame, request, account)
            if (web and frame.connection.ready) or (not web and self.orders.receipts):
                snapshot = self._current_orders()
                if snapshot is not None:
                    if web:
                        await link_executions(account, snapshot["data"])
                    frame.current_orders_json = encode(_public(snapshot) if web else snapshot)
            yield frame

    async def _attach_ledger(self, frame, request, account):
        broker = self.runtime.broker
        if broker is not None and frame.connection.ready:
            if request.assets:
                try:
                    assets = broker.ledger.read_assets(None, execution=None)
                except RuntimeError:
                    pass  # 未核清不能用旧快照补齐。
                else:
                    frame.assets_json = encode(_public(to_payload(assets, mode="json")))
            if request.HasField("activity_symbol"):
                activity = read_activity(
                    self.runtime, broker, request.activity_symbol or None, request.activity_limit or 100
                )
                if account is not None:
                    await link_executions(account, activity["orders"] + activity["ended_orders"])
                frame.activity_json = encode(_public(activity))

    def _current_orders(self):
        part = self.runtime.state.orders
        if (
            not part.HasField("snapshot")
            or part.unavailable
            or part.generation != self.runtime.generation
            or clock_now_ms() - part.sampled_at_ms > 5000
        ):
            return
        snapshot = order_snapshot(self.runtime.state.binding, part.snapshot)
        return merge_snapshot(snapshot, self.orders.receipts)

    async def Sync(self, request, context):
        """相同范围的并发同步共用任务；客户端断开不取消上游操作。"""
        facts = frozenset(request.facts)
        symbol = request.symbol
        if (
            not facts
            or not facts <= {pb.ASSETS, pb.OPEN_ORDERS, pb.ORDERS, pb.TRADES, pb.CASH_FLOWS}
            or (symbol and (not facts <= {pb.ORDERS, pb.TRADES} or not _SYMBOL.fullmatch(symbol)))
        ):
            raise ValueError("无效的同步范围")
        key = facts, symbol
        task = self._syncs.get(key)
        if task is None or task.done():
            task = self._syncs[key] = _background(self._sync(facts, symbol or None))
            task.add_done_callback(lambda done: self._syncs.pop(key) if self._syncs.get(key) is done else None)
        return await asyncio.shield(task)

    async def _sync(self, facts, symbol):
        result = pb.SyncResult()
        if pb.ASSETS in facts:
            result.cash_flow_sync = await self.refresh_assets()
        elif pb.CASH_FLOWS in facts:
            result.cash_flow_sync = await self._sync_balances(assets=False)
        if facts & {pb.OPEN_ORDERS, pb.ORDERS, pb.TRADES}:
            async with self.orders.lock:
                if pb.OPEN_ORDERS in facts:
                    await self.verify_orders()
                if facts & {pb.ORDERS, pb.TRADES}:
                    errors = await self.runtime.order_operation(
                        await self.runtime.current(), lambda executor: sync_activity(executor, symbol, facts)
                    )
                    result.errors.extend(errors)
        return result

    async def CancelOrder(self, request, context):
        """客户端断开不重复报撤，也不中止后续核实。"""
        receipt = await asyncio.shield(_background(self._cancel(request)))
        return pb.CommandResult(result_json=encode(_public(receipt)))

    async def _cancel(self, request):
        account = await self.runtime.current()
        payload = parse_input(
            OrderCancelRequest,
            {
                "request_id": request.command_id,
                "symbol": request.order.symbol,
                "order_id": request.order.order_id,
            },
        )
        if account.trade_channel == "ctp":
            from axile.executor.ctp_input_validation import validate_cancel_id

            validate_cancel_id(payload.order_id)
        async with self.orders.lock:
            if request.instance_id != self.runtime.order_instance:
                raise ValueError("委托会话已变化")
            key = request.command_id
            previous = self._commands.get(key)
            if previous:
                original, receipt = previous
                if original != request:
                    raise ValueError("同一请求标识不能用于不同订单或代际")
                return receipt
            receipts = self.orders.receipts
            for receipt in receipts.values():
                if (receipt["symbol"], receipt["order_id"]) == (payload.symbol, payload.order_id) and receipt[
                    "state"
                ] not in {"terminal", "failed"}:
                    self._commands[key] = request, receipt
                    return receipt
            receipt = {
                **to_payload(payload),
                "requested_at": clock_now_iso(tz=UTC),
                "state": "submitting",
                "message": "正在提交撤单请求",
                "order": None,
            }
            # 在 SDK 调用前占用命令标识；请求断开、发送超时都不能导致重发。
            self._commands[key] = request, receipt
            receipts[key] = receipt
            try:
                reply = await self.runtime.order_operation(
                    account, lambda executor: cancel_order(executor, request), cancel_instance=request.instance_id
                )
                if receipt["state"] not in {"terminal", "failed"}:
                    receipt.update(state=reply.state, message=reply.message)
                    if reply.HasField("order_json"):
                        receipt["order"] = json.loads(reply.order_json)
            except Exception:
                logger.exception("撤单结果待确认，未自动重发")
                if receipt["state"] not in {"terminal", "failed"}:
                    receipt.update(state="unknown", message="撤单结果待确认，未自动重发")
            if receipt["state"] in {"submitted", "unknown"}:
                _background(self._verify_cancel(receipt, request.instance_id))
            ended = [k for k, v in receipts.items() if v["state"] in {"terminal", "failed"}]
            for old in ended[:-50]:
                receipts.pop(old)
            self.runtime.state.changed.set()
            return receipt

    async def _verify_cancel(self, receipt, instance):
        await clock_async_sleep(3)
        async with self.orders.lock:
            if receipt["state"] in {"terminal", "failed"} or instance != self.runtime.order_instance:
                return
            try:
                await self.verify_orders((receipt["symbol"], receipt["order_id"]))
            except Exception:
                logger.exception("撤单终态核实未完成")
            if receipt["state"] not in {"terminal", "failed"}:
                receipt.update(state="unknown", message="撤单终态尚未确认，请核对委托；未自动重发")
            self.runtime.state.changed.set()


_SYMBOL = re.compile(r"[A-Za-z0-9_.:/-]{0,100}")


# 渠道原始报文不出网，只保留表格使用的展示值。
_DISPLAY = set(
    """min_volume stop_price filled_amount value percent target_volume target_value target_percent
cum_quote activate_price price_rate error_msg ord_rej_reason_detail cancel_reason status_msg exchange_trade_id
amount cost realized_pnl is_maker time_in_force reduce_only position_side price_type volume_condition time_condition
position_price position_profit margin open_cost position_cost frozen close_profit commission open_price float_profit
last_price today_volume yesterday_volume diluted_price diluted_profit open_profit unrealized_pnl liquidation_price
mark_price break_even_price initial_margin maintenance_margin isolated_margin isolated_wallet adl margin_asset
short_frozen long_frozen available_now long_yd short_yd quote_asset""".split()
)


def _fields(data):
    if not isinstance(data, dict):
        return {}
    return {k: v for k, v in data.items() if k in _DISPLAY and isinstance(v, (str, bool, int, float))}


def _public(value):
    if isinstance(value, list):
        return [_public(item) for item in value]
    if not isinstance(value, dict):
        return value
    result = {k: _public(v) for k, v in value.items() if k != "raw"}
    if value.get("raw") and isinstance(value["raw"], str):
        try:
            raw = json.loads(value["raw"])
        except ValueError:
            return result
        fields = _fields(raw)
        if isinstance(raw, dict) and "position_attributes" in raw:
            fields["position_attributes"] = _fields(raw["position_attributes"])
        if fields:
            result["raw"] = json.dumps(fields, ensure_ascii=False)
    return result


def _strip_connection(connection):
    trading = connection.trading
    trading.ClearField("session")
    if trading.HasField("progress_json"):
        progress = json.loads(trading.progress_json)
        for step in [progress, *progress.get("steps", [])]:
            if error := step.get("error"):
                step["error"] = {"reason_code": error.get("reason_code"), "message": "连接步骤失败"}
        trading.progress_json = encode(progress)


def _strip_diagnostics(frame):
    frame.ClearField("orders")
    _strip_connection(frame.connection)
    frame.DiscardUnknownFields()
    if frame.HasField("quota"):
        quota = json.loads(frame.quota.control_json or b"{}")
        frame.quota.control_json = encode(
            {
                k: quota[k]
                for k in ("status", "committed", "waiting_total", "incomplete", "risk_operations_blocked", "rules")
                if k in quota
            }
        )
