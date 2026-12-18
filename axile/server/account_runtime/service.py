"""账户进程的原生 gRPC 接口。凭证、可执行对象和 SDK 对象均留在本机账户内。"""

from __future__ import annotations

import asyncio
import json

from axile.common.serialization import parse_input, to_payload
from axile.executor.algorithms.utils.clock import clock_monotonic
from axile.executor.instrument_catalog import CatalogError
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import replay
from axile.server.account_runtime.account_pb2_grpc import AccountServiceServicer
from axile.server.account_runtime.activity import query_activity
from axile.server.account_runtime.catalog import wire
from axile.server.account_runtime.execution import accept, terminate
from axile.server.account_runtime.orders import cancel_order, query_orders
from axile.server.account_runtime.runtime import AccountRuntime, bounded
from axile.server.account_runtime.transport import PROTOCOL_VERSION, Busy, encode
from axile.server.db.models.account_order import OrderCancelRequest
from axile.server.native_store import native_call, native_operation
from axile.server.portfolio_runner import calculate_portfolio


class AccountService(AccountServiceServicer):
    """每个本地端点只服务一个已验证的账户。"""

    def __init__(self, runtime: AccountRuntime):
        self.runtime = runtime
        self.shutdown = asyncio.Event()
        self._cancellations = {}
        self._cancel_lock = asyncio.Lock()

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
        from axile.server.asset_snapshots import save_manual_asset_snapshot

        runtime = self.runtime
        async with runtime.slot:
            account = await runtime.current()
            assets = await bounded(
                runtime.read_sync, account, lambda executor: executor.get_account_assets(), seconds=30
            )
            data = to_payload(assets, mode="json")
            snapshot = await save_manual_asset_snapshot(runtime.account_id, data)
            runtime.state.changed.set()
            return pb.CommandResult(result_json=encode({**snapshot, "assets": data}))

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
        return await self.runtime.order_operation(
            await self.runtime.current(), lambda executor: query_orders(self.runtime, executor, request)
        )

    async def CancelOrder(self, request, context):
        """按委托代际和业务命令身份提交一次撤单，保留未确认回执。"""
        account = await self.runtime.current()
        if request.instance_id != self.runtime.order_instance:
            raise ValueError("委托会话已变化，请先核对当前委托")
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
        async with self._cancel_lock:
            key = request.command_id
            previous = self._cancellations.get(key)
            if previous:
                original, reply = previous
                if original != request:
                    raise ValueError("同一撤单标识不能用于不同委托或代际")
                return reply
            # 先记录不确定结果。即使 RPC 在 SDK 返回之前取消，也不能再次提交。
            reply = pb.Cancellation(command_id=key, state="unknown", message="撤单结果待确认")
            self._cancellations[key] = (request, reply)
            result = await self.runtime.order_operation(
                account, lambda executor: cancel_order(executor, request), cancel_instance=request.instance_id
            )
            reply.CopyFrom(result)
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
            yield frame
