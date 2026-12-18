"""账户进程的原生 gRPC 接口。凭证、可执行对象和 SDK 对象均留在本机账户内。"""

from __future__ import annotations

import asyncio
import json
import re
from datetime import UTC
from uuid import uuid4

from loguru import logger

from axile.channels import get_channel
from axile.common.serialization import parse_input, to_payload
from axile.executor.algorithms.utils.clock import clock_async_sleep, clock_monotonic, clock_now_iso, clock_now_ms
from axile.executor.instrument_catalog import CatalogError
from axile.server.account_orders import _background, _link_executions, _merge_snapshot, _OrdersState
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import replay
from axile.server.account_runtime.account_pb2_grpc import AccountServiceServicer, PublicAccountServicer
from axile.server.account_runtime.activity import query_activity
from axile.server.account_runtime.catalog import wire
from axile.server.account_runtime.execution import accept, terminate
from axile.server.account_runtime.orders import cancel_order, query_orders
from axile.server.account_runtime.runtime import AccountRuntime, bounded
from axile.server.account_runtime.transport import PROTOCOL_VERSION, Busy, encode
from axile.server.account_runtime.watch import order_snapshot
from axile.server.db.models.account_order import OrderCancelRequest
from axile.server.execution.receipts import busy
from axile.server.native_store import native_call, native_operation
from axile.server.portfolio_runner import calculate_portfolio


class AccountService(AccountServiceServicer):
    """每个本地端点只服务一个已验证的账户。"""

    def __init__(self, runtime: AccountRuntime):
        self.runtime = runtime
        self.shutdown = asyncio.Event()
        self.orders = _OrdersState()
        self._asset_task = None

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
        return await self.runtime.connect(request.force, request.expected_trading_day, request.connect_account)

    async def Disconnect(self, request, context):
        """记录主动断开意愿。"""
        return await self.runtime.disconnect()

    async def Shutdown(self, request, context):
        """已受理执行保有槽位，不能直接销毁。"""
        if self.runtime.execution or self.runtime.slot.locked() or self.runtime.admission.locked():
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

    async def RefreshAssets(self, request, context):
        """账户进程持有查询槽直到可信观测落库。"""
        if self._asset_task is None or self._asset_task.done():
            self._asset_task = _background(self._refresh_assets())
        return await asyncio.shield(self._asset_task)

    async def _refresh_assets(self):
        from axile.server.account_cash_flows import save_cash_flows
        from axile.server.asset_snapshots import save_manual_asset_snapshot

        runtime = self.runtime
        if await busy(runtime.account_id) or runtime.slot.locked() or runtime.execution:
            raise Busy("账户正在执行或刷新资产")
        async with runtime.slot:
            account = await runtime.current()
            assets = await bounded(
                runtime.read_sync, account, lambda executor: executor.get_account_assets(), seconds=30
            )
            data = to_payload(assets, mode="json")
            snapshot = await save_manual_asset_snapshot(runtime.account_id, data)
            runtime.state.changed.set()
            sync = "unsupported"
            if get_channel(str(account.trade_channel)).descriptor.cash_flow_sync:
                try:
                    rows = await bounded(
                        runtime.read_sync, account, lambda executor: executor.get_account_cash_flows(), seconds=30
                    )
                    reply = pb.CashFlows(rows=[pb.CashFlow(**to_payload(row, mode="json")) for row in rows])
                    await save_cash_flows(account, reply)
                    sync = "updated"
                except Exception:
                    logger.exception("资产已刷新，但账户流水同步失败 account_id={}", account.id)
                    sync = "failed"
            return pb.CommandResult(result_json=encode({**snapshot, "assets": data, "cash_flow_sync": sync}))

    async def GetCashFlows(self, request, context):
        """读取渠道流水。"""
        rows = await self.runtime.read(lambda executor: executor.get_account_cash_flows())
        return pb.CashFlows(rows=[pb.CashFlow(**to_payload(row, mode="json")) for row in rows])

    async def GetIncomeStatement(self, request, context):
        """读取指定日期的收益明细。"""
        rows = await self.runtime.read(lambda executor: executor.get_income_statement(request.day))
        return pb.IncomeStatement(rows=[pb.Income(**to_payload(row, mode="json")) for row in rows])

    async def GetOrders(self, request, context):
        """读取 Ledger，显式刷新或核实指定订单。"""
        if request.read not in (pb.OrdersRequest.REFRESH, pb.OrdersRequest.VERIFY, pb.OrdersRequest.SNAPSHOT):
            raise ValueError("无效的委托查询方式")
        if request.read == pb.OrdersRequest.REFRESH:
            for receipt in self.orders.receipts.values():
                if receipt["state"] not in {"terminal", "failed"}:
                    request.tracked.add(symbol=receipt["symbol"], order_id=receipt["order_id"])
        reply = await self.runtime.order_operation(
            await self.runtime.current(), lambda executor: query_orders(self.runtime, executor, request)
        )
        _merge_snapshot(self.orders, order_snapshot(self.runtime.state.binding, reply))
        return reply

    async def GetActivity(self, request, context):
        """近期订单、成交和失败记录，只在显式要求时查询柜台。"""
        return await self.runtime.order_operation(
            await self.runtime.current(), lambda executor: query_activity(self.runtime, executor, request)
        )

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
        if str(self.runtime.account.trade_channel) != "ctp":
            raise NotImplementedError("此账户不支持该查询")
        return await self.runtime.read(query)

    async def GetMarginRates(self, request, context):
        """查询保证金率。"""
        data = await self._ctp(lambda executor: executor.query_margin_rates(request.symbol))
        return pb.Rates(rates_json=encode(data))

    async def GetSignalRates(self, request, context):
        """查询信号账户使用的费率。"""
        data = await self._ctp(lambda executor: executor.query_signal_rates(request.symbol))
        return pb.Rates(rates_json=encode(data))

    async def GetCommissionRates(self, request, context):
        """查询手续费率。"""
        data = await self._ctp(lambda executor: executor.query_commission_rates(request.symbol))
        return pb.Rates(rates_json=encode(data))

    async def GetSettlementInfo(self, request, context):
        """读取并归档结算单。"""
        from axile.server.ctp_statements import archive_statements

        data = await self._ctp(lambda executor: executor.query_settlement_info(request.day))
        await archive_statements(self.runtime.account, data)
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
        """共享分区快照，流量控制由 gRPC 负责。"""
        activity = None
        if request.HasField("activity_symbol"):
            activity = pb.ActivityRequest(symbol=request.activity_symbol, limit=request.activity_limit or 100)
        async for frame in self.runtime.state.watch(self.runtime, request.equity):
            if request.assets or activity is not None:
                executor = self.runtime.executor
                if executor is not None and frame.connection.ready:
                    if request.assets:
                        try:
                            assets = executor.ledger.read_assets(None, execution=None)
                        except RuntimeError:
                            pass  # 未核清不能用旧快照补齐。
                        else:
                            frame.assets_json = encode(to_payload(assets, mode="json"))
                    if activity is not None:
                        frame.activity_json = query_activity(self.runtime, executor, activity).activity_json
            if self.orders.receipts or request.assets:
                self._attach_orders(frame)
            yield frame

    def _attach_orders(self, frame):
        part = self.runtime.state.orders
        if (
            not part.HasField("snapshot")
            or part.unavailable
            or part.generation != self.runtime.generation
            or clock_now_ms() - part.sampled_at_ms > 5000
        ):
            return
        snapshot = order_snapshot(self.runtime.state.binding, part.snapshot)
        frame.current_orders_json = encode(_merge_snapshot(self.orders, snapshot))


def _scope(symbol, limit):
    if not re.fullmatch(r"[A-Za-z0-9_.:/-]{0,100}", symbol) or not 1 <= limit <= 500:
        raise ValueError("无效的记录范围")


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


async def _public_update(update, account, state):
    public = pb.AccountUpdate(instance_id=update.instance_id, revision=update.revision, reset=update.reset)
    public.connection.CopyFrom(update.connection)
    public.connection.trading.ClearField("session")
    public.connection.trading.ClearField("progress_json")
    public.execution.CopyFrom(update.execution)
    if update.HasField("equity"):
        public.equity.CopyFrom(update.equity)
    if update.HasField("quota"):
        quota = json.loads(update.quota.control_json or b"{}")
        public.quota.sampled_at_ms = update.quota.sampled_at_ms
        public.quota.control_json = encode(
            {
                k: quota[k]
                for k in ("status", "committed", "waiting_total", "incomplete", "risk_operations_blocked", "rules")
                if k in quota
            }
        )
    if update.HasField("assets_json"):
        public.assets_json = encode(_public(json.loads(update.assets_json)))
    if update.HasField("activity_json"):
        activity = json.loads(update.activity_json)
        await _link_executions(account, activity["orders"] + activity["ended_orders"])
        public.activity_json = encode(_public(activity))
    if state.reconciliations:
        public.reconciliations_json = encode(state.reconciliations)
    if update.HasField("current_orders_json") and public.connection.ready:
        snapshot = json.loads(update.current_orders_json)
        await _link_executions(account, snapshot["data"])
        public.current_orders_json = encode(_public(snapshot))
    public.DiscardUnknownFields()
    return public


class PublicAccount(PublicAccountServicer):
    """只注册在账户子进程；与内部服务共享同一个执行器、槽位和回执。"""

    def __init__(self, service: AccountService):
        self.service = service
        self.runtime = service.runtime
        self.state = service.orders
        self._commands = {}

    async def Watch(self, request, context):
        """仅向浏览器发布可展示字段。"""
        import grpc

        try:
            _scope(request.activity_symbol, request.activity_limit or 100)
        except ValueError:
            await context.abort(grpc.StatusCode.INVALID_ARGUMENT, "无效的记录范围")
        account = await self.runtime.current()
        async for update in self.service.Watch(request, context):
            if not request.assets and not update.HasField("current_orders_json"):
                self.service._attach_orders(update)
            yield await _public_update(update, account, self.state)

    async def RefreshAssets(self, request, context):
        """只返回落库编号和流水同步结果。"""
        result = await self.service.RefreshAssets(request, context)
        snapshot = json.loads(result.result_json)
        return pb.CommandResult(result_json=encode({k: snapshot[k] for k in ("id", "cash_flow_sync")}))

    async def _reconcile(self, identity):
        # 核对之前已启动的资产查询不能证明最新成交已反映到持仓。
        previous = self.service._asset_task
        if previous and not previous.done():
            await asyncio.gather(asyncio.shield(previous), return_exceptions=True)
        try:
            while not self.runtime.closing:
                try:
                    result = await self.service.RefreshAssets(pb.Empty(), None)
                    status = {"status": "updated", "snapshot_id": json.loads(result.result_json)["id"]}
                    break
                except Busy:
                    await clock_async_sleep(1)
            else:
                return
        except Exception:
            logger.exception("联动持仓核对失败")
            status = {"status": "failed", "message": "持仓核对失败"}
        results = self.state.reconciliations
        results[identity] = {**status, "reconciliation_id": identity}
        ended = [key for key, value in results.items() if value["status"] != "pending"]
        for key in ended[:-50]:
            results.pop(key)
        self.runtime.state.changed.set()

    async def _verify(self, activity=None):
        async with self.state.lock:
            data = {}
            if activity is None:
                await self.service.GetOrders(pb.OrdersRequest(read=pb.OrdersRequest.REFRESH), None)
            else:
                reply = await self.service.GetActivity(activity, None)
                data["errors"] = json.loads(reply.activity_json)["errors"]
        identity = uuid4().hex
        pending = {"status": "pending", "reconciliation_id": identity, "message": "持仓仍在核对，完成后自动保存"}
        self.state.reconciliations[identity] = pending
        _background(self._reconcile(identity))
        return pb.CommandResult(result_json=encode({**data, "asset_refresh": pending} if activity else pending))

    async def VerifyOrders(self, request, context):
        """并发核对共用同一任务。"""
        if self.state.refresh_task is None or self.state.refresh_task.done():
            self.state.refresh_task = _background(self._verify())
        return await asyncio.shield(self.state.refresh_task)

    async def VerifyActivity(self, request, context):
        """显式核对记录后，资产结果随 Watch 交付。"""
        _scope(request.symbol, request.limit)
        request.refresh = True
        return await asyncio.shield(_background(self._verify(request)))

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
        async with self.state.lock:
            if request.instance_id != self.runtime.order_instance:
                raise ValueError("委托会话已变化")
            key = request.command_id
            previous = self._commands.get(key)
            if previous:
                original, receipt = previous
                if original != request:
                    raise ValueError("同一请求标识不能用于不同订单或代际")
                return receipt
            receipts = self.state.receipts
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
        async with self.state.lock:
            if receipt["state"] in {"terminal", "failed"} or instance != self.runtime.order_instance:
                return
            order = pb.OrderKey(symbol=receipt["symbol"], order_id=receipt["order_id"])
            try:
                await self.service.GetOrders(pb.OrdersRequest(read=pb.OrdersRequest.VERIFY, tracked=[order]), None)
            except Exception:
                logger.exception("撤单终态核实未完成")
            if receipt["state"] not in {"terminal", "failed"}:
                receipt.update(state="unknown", message="撤单终态尚未确认，请核对委托；未自动重发")
            self.runtime.state.changed.set()
