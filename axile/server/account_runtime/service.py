"""账户进程的原生 gRPC 接口。凭证、可执行对象和 SDK 对象均留在本机账户内。"""

from __future__ import annotations

import asyncio
import json
import re
from uuid import uuid4

import grpc
from fastapi import HTTPException
from google.protobuf.message import DecodeError
from loguru import logger

from axile.channels import get_channel
from axile.common.serialization import to_payload
from axile.executor import asset_observations, ctp
from axile.executor.algorithms.utils.clock import clock_monotonic, clock_now_ms
from axile.executor.instrument_catalog import CatalogError
from axile.executor.quota import dispatch
from axile.server._native import _core
from axile.server.account_config import apply_config
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import activity, orders, providers
from axile.server.account_runtime.account_pb2_grpc import AccountServiceServicer
from axile.server.account_runtime.catalog import wire
from axile.server.account_runtime.changes import TOPICS
from axile.server.account_runtime.execution import accept, terminate
from axile.server.account_runtime.history_repair import (
    Corrections,
)
from axile.server.account_runtime.runtime import AccountRuntime
from axile.server.account_runtime.state import display_fields
from axile.server.account_runtime.transport import PROTOCOL_VERSION, Busy, encode, is_web
from axile.server.native_store import native_call
from axile.server.rebalance_preview import preview_portfolio, preview_rebalance


def _valid_watch(request):
    if request.topic == pb.WatchRequest.ACTIVITY:
        return activity.SYMBOL.fullmatch(request.activity_symbol) and request.activity_limit <= 500
    return (
        request.topic != pb.WatchRequest.UNSPECIFIED
        and request.topic in pb.WatchRequest.Topic.values()
        and not request.activity_symbol
        and not request.activity_limit
    )


class AccountService(AccountServiceServicer):
    """每个本地端点只服务一个已验证的账户。"""

    def __init__(self, runtime: AccountRuntime):
        self.runtime = runtime
        self.shutdown = asyncio.Event()
        self.config_updates: dict[str, asyncio.Task] = {}
        self.corrections = Corrections()
        self.pending = set()
        self.committed = asyncio.Event()

    def database_changed(self, changes):
        """本地主题只读本账户。后台待办通过同一条 Watch 交给主进程。"""
        for account_id, source in changes:
            if account_id == self.runtime.account_id and source in TOPICS:
                self.runtime.state.notify(*TOPICS[source])
            if source in {
                "account_analysis",
                "feed",
                "notification_event",
                "execution_event",
                "system_notification_state",
            }:
                self.pending.add(source)
                self.committed.set()

    async def _changes(self, replies):
        self.pending.add("ready")
        self.committed.set()
        while True:
            await self.committed.wait()
            self.committed.clear()
            while self.pending:
                await replies.put(pb.RuntimeFrame(method=self.pending.pop()))

    async def UpdateConfig(self, request, context):
        """只确认受理。客户端断开不会取消账户进程已经接手的保存。"""
        r = self.runtime
        if r.closing or r.retired or self.runtime.repair:
            raise Busy("账户正在停止或修复历史数据")
        key = uuid4().hex
        deferred = bool(
            r.task
            or r.terminating
            or r.config_task
            or r.slot.locked()
            or r.order_lock.locked()
            or r.schedule.dispatch_lock.locked()
        )
        task = asyncio.create_task(apply_config(r, request.patch_json))
        self.config_updates[key] = r.config_task = task

        def finished(done):
            if r.config_task is done:
                r.config_task = None
                r.state.maintenance.set()
            # 回执有可能晚于保存完成才被订阅。仅短暂保留未领取的结果。
            asyncio.get_running_loop().call_later(60, self.config_updates.pop, key, None)

        task.add_done_callback(finished)
        return pb.ConfigReceipt(request_id=key, deferred=deferred)

    async def WaitConfig(self, request, context):
        """按受理编号等待最终结果，不重复提交配置。"""
        task = self.config_updates.get(request.request_id)
        if task is None:
            raise LookupError("账户配置回执已失效")
        result = await asyncio.shield(task)
        self.config_updates.pop(request.request_id, None)
        return result

    async def ScheduleIdle(self, request, context):
        """报告当前账户是否允许实例开始低优先级传输。"""
        return pb.IdleWindow(idle=self.runtime.schedule.idle(self.runtime))

    async def Identify(self, request, context):
        """返回版本、账户、连接实例和配置身份。"""
        binding = self.runtime.state.binding
        return pb.Identity(
            protocol=PROTOCOL_VERSION,
            account_id=binding.account_id,
            instance_id=binding.instance_id,
            config_key=binding.config_key,
        )

    async def Connect(self, request, context):
        """连接并确认交易事实。"""
        await self.runtime.require_idle()
        await self.runtime.connect(request.force, connect_account=request.connect_account)
        return self.runtime.state.connection(self.runtime)

    async def Disconnect(self, request, context):
        """断开柜台，不退出进程。"""
        await self.runtime.require_idle()
        await self.runtime.disconnect()
        return self.runtime.state.connection(self.runtime)

    async def GetConnectionTable(self, request, context):
        """读取指定连接步骤的快照。"""
        self.runtime.require_active()
        table = self.runtime.state.connection_table(request.run_id, request.step_id)
        if table is None:
            raise LookupError("连接过程记录不存在或已被替换")
        return pb.ConnectionTable(table_json=encode(table))

    async def Shutdown(self, request, context):
        """已受理执行保有槽位，不能直接销毁。"""
        if self.runtime.task or self.runtime.config_task or self.runtime.slot.locked() or self.runtime.terminating:
            raise Busy("账户正在执行操作")
        self.runtime.closing = True
        context.add_done_callback(lambda _: self.shutdown.set())
        return pb.Empty()

    async def Execute(self, request, context):
        """清仓与调仓共用账户准入。"""
        if is_web(context.invocation_metadata()) and (
            request.trigger_source != "manual"
            or request.HasField("supplement_step_id")
            or request.session_json
            or not re.fullmatch("[0-9a-f]{32}", request.command_id)
        ):
            raise ValueError("浏览器仅允许手动执行")
        return await asyncio.shield(accept(self.runtime, request))

    async def GetExecution(self, request, context):
        """仅返回当前账户已受理的执行。"""
        from axile.server.execution.receipts import receipt

        row = await receipt(request.execution_id, self.runtime.account_id)
        if not row or row.account_id != self.runtime.account_id:
            raise LookupError("未受理该执行")
        return pb.ExecutionStatus(execution_id=row.execution_id, status=row.status.value, kind=row.kind.value)

    async def Terminate(self, request, context):
        """明确终止一笔或账户全部执行。"""
        if is_web(context.invocation_metadata()):
            if request.HasField("execution_id") or request.mode not in (
                pb.TerminateRequest.GRACEFUL,
                pb.TerminateRequest.CANCEL_PENDING,
            ):
                raise ValueError("终止账户执行参数无效")
            await self.runtime.current()
        return await asyncio.shield(terminate(self.runtime, request))

    async def GetAssets(self, request, context):
        """读取已核对会话的资产。"""
        self.runtime.require_active()
        if not self.runtime.ready:
            raise ConnectionError("账户账本尚未就绪")
        assets = self.runtime.ledger.read_assets(None, execution=None)
        data = to_payload(assets, mode="json")
        return pb.Assets(assets_json=encode(data))

    async def GetIncomeStatement(self, request, context):
        """读取指定日期的收益明细。"""
        await self.runtime.require_idle()
        rows = await self.runtime.read(lambda owner: asset_observations.get_income_statement(owner, request.day))
        return pb.IncomeStatement(rows=[pb.Income(**to_payload(row, mode="json")) for row in rows])

    async def StageCorrections(self, request, context):
        """仅主进程可提供已核对的成交和结算单预览。"""
        self.corrections.stage(json.loads(request.data_json))
        return pb.Empty()

    async def RepairHistory(self, request, context):
        """自动补齐选区内的缺失数据。"""
        return await self._correct(request, automatic=True)

    async def SaveCorrections(self, request, context):
        """手动保存或撤销已预览的修正。"""
        return await self._correct(request, automatic=False)

    async def _correct(self, request, *, automatic):
        try:
            result = await self.corrections.correct(
                self.runtime, request.progress_id, json.loads(request.data_json), automatic=automatic
            )
            return pb.CommandResult(result_json=encode(result))
        except HTTPException as exc:
            return pb.CommandResult(result_json=encode({"error": exc.detail}))
        except _core.NativeError as exc:
            if exc.args[0] == "ACCOUNT_BUSY":
                raise Busy("账户正忙，暂时无法修复历史数据") from exc
            if exc.args[0] not in {
                "ANALYSIS_VERSION_CHANGED",
                "ACCOUNT_CONFLICT",
                "ANALYSIS_PENDING",
                "INVALID_REQUEST",
                "ANALYSIS_INPUT_LIMIT",
            }:
                raise
            return pb.CommandResult(result_json=encode({"error": exc.args[1]}))

    async def GetSignalParameters(self, request, context):
        """来源账户只返回计算所需的合约参数。"""
        provider = get_channel(self.runtime.config.trade_channel).signal_parameters
        if provider is None:
            raise NotImplementedError("渠道不支持合约参数")
        await self.runtime.require_idle()
        # 费率可能按合约逐笔查询，不与单次 SDK 调用共用一个硬超时。
        values = await self.runtime.read(lambda owner: provider(owner, list(request.symbols)), seconds=60)
        return pb.SignalParameters(parameters_json=encode(values))

    async def GetRepairTrades(self, request, context):
        """用户发起的成交核对。"""
        from axile.executor.ctp import settlement

        trades = await orders.operation(self.runtime, await self.runtime.current(), settlement.query_repair_trades)
        return pb.Trades(trades_json=[encode(row) for row in trades])

    async def CalculatePortfolio(self, request, context):
        """计算已保存的组合，进程间只传组合 ID 和试算选项。"""
        async with self.runtime.slot:
            return await preview_portfolio(self.runtime, request, await self.runtime.current())

    async def PlanRebalance(self, request, context):
        """在同一账户槽内运行一次组合，再从常驻账本规划净仓。"""
        return await preview_rebalance(self.runtime, request)

    async def GetQuota(self, request, context):
        """仅本机额度监控读取最近一次采样，不访问柜台。"""
        quota = await asyncio.to_thread(providers.snapshot, self.runtime.account_id)
        return pb.Quota(sampled_at_ms=clock_now_ms(), control_json=encode(quota) if quota else None)

    async def MirrorQuota(self, request_iterator, context):
        """同步保管 Rust 额度水位，独立于展示快照。"""
        await self.runtime.risk.stream.serve(context)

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
        await self.runtime.require_idle()
        return pb.Rates(rates_json=encode(await self._ctp(query)))

    async def GetMarginRates(self, request, context):
        """查询保证金率。"""
        return await self._contract_rates(
            request.symbol,
            lambda owner: dispatch(
                owner,
                "ReqQryInstrumentMarginRate",
                lambda: owner.broker.query_margin_rates(request.symbol),
                symbol=request.symbol,
            ),
        )

    async def GetSignalRates(self, request, context):
        """查询信号账户使用的费率。"""
        data = await self._ctp(lambda owner: ctp.query_signal_rates(owner, request.symbol))
        return pb.Rates(rates_json=encode(data))

    async def GetCommissionRates(self, request, context):
        """查询手续费率。"""
        return await self._contract_rates(
            request.symbol,
            lambda owner: dispatch(
                owner,
                "ReqQryInstrumentCommissionRate",
                lambda: owner.broker.query_commission_rates(request.symbol),
                symbol=request.symbol,
            ),
        )

    async def GetSettlementInfo(self, request, context):
        """读取并归档结算单。"""
        from axile.server.ctp_statements import archive_statements

        data = await self._ctp(
            lambda owner: dispatch(
                owner, "ReqQrySettlementInfo", lambda: owner.broker.query_settlement_info(request.day)
            )
        )
        await archive_statements(self.runtime.config, data)
        return pb.Settlement(statement_json=encode(data))

    async def GetValuationQuotes(self, request, context):
        """在 RPC 剩余预算内获取可用的估值行情。"""
        try:
            await self.runtime.require_idle()
        except Busy:
            return pb.Quotes()
        deadline = clock_monotonic() + (context.time_remaining() or 5)

        from axile.executor.ctp.settlement import get_valuation_quote

        def quotes(owner):
            rows = {}
            for symbol in request.symbols:
                if clock_monotonic() >= deadline:
                    break
                try:
                    rows[symbol] = encode(to_payload(get_valuation_quote(owner, symbol), mode="json"))
                except (CatalogError, ValueError):
                    continue
            return pb.Quotes(quotes_json=rows)

        return await self._ctp(quotes)

    async def GetProductInstruments(self, request, context):
        """按品种查询合约。"""
        timeout = context.time_remaining() or 5
        rows = await self._ctp(lambda owner: ctp.query_catalog(owner, list(request.symbols), timeout, by_product=True))
        return pb.Instruments(rows=[wire(row) for row in rows])

    async def Watch(self, requests, context):
        """复用账户业务流。单项退订或请求错误只结束对应编号。"""
        if is_web(context.invocation_metadata()):
            await self.runtime.current()
        replies = asyncio.Queue(maxsize=1)
        tasks = {}

        async def read():
            async for frame in requests:
                key = frame.request_id
                if not key:
                    if frame.method == "ready" and key not in tasks:
                        tasks[key] = group.create_task(self._changes(replies))
                    elif frame.method in TOPICS:
                        self.runtime.state.notify(*TOPICS[frame.method])
                    continue
                if previous := tasks.pop(key, None):
                    previous.cancel()
                if frame.HasField("payload"):
                    task = group.create_task(self._watch_one(frame, replies))
                    tasks[key] = task
            await replies.put(None)

        async with asyncio.TaskGroup() as group:
            reader = group.create_task(read())
            try:
                while (reply := await replies.get()) is not None:
                    if reply.request_id in tasks:
                        await context.write(reply)
                        if reply.status:
                            tasks.pop(reply.request_id, None)
            finally:
                reader.cancel()
                for task in tasks.values():
                    task.cancel()

    async def _watch_one(self, frame, replies):
        key = frame.request_id
        try:
            request = pb.WatchRequest.FromString(frame.payload)
            if not _valid_watch(request):
                raise DecodeError("无效的订阅主题或筛选范围")
            self.runtime.require_active()
            async for update in self.runtime.state.watch(self.runtime, request):
                await replies.put(pb.RuntimeFrame(request_id=key, payload=update.SerializeToString()))
                del update
            await replies.put(None)
            return
        except DecodeError:
            code = grpc.StatusCode.INVALID_ARGUMENT
        except Exception:
            logger.exception("账户订阅失败 request_id={}", key)
            code = grpc.StatusCode.INTERNAL
        await replies.put(pb.RuntimeFrame(request_id=key, status=code.value[0]))

    async def Sync(self, request, context):
        """同步指定账本事实。"""
        return await activity.sync(self.runtime, request)

    async def CancelOrder(self, request, context):
        """命令回执不包含渠道原始报文。"""
        receipt = await orders.cancel(self.runtime, request)
        return pb.CommandResult(result_json=encode(display_fields(receipt)))
