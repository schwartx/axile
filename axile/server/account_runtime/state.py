"""同一账户的连接观察、当前阶段与按分区发布的只读状态。"""

from __future__ import annotations

import asyncio
import json
import threading
from collections import OrderedDict
from dataclasses import asdict
from hashlib import blake2b

from loguru import logger

from axile.channels import get_channel
from axile.common.serialization import to_payload
from axile.executor.algorithms.utils.clock import clock_now_ms, get_default_clock
from axile.executor.connection_state import ConnectionObservation
from axile.server.account_orders import link_executions, merge_snapshot
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.activity import read_activity
from axile.server.account_runtime.orders import cancellation_failures, order_snapshot, orders_message
from axile.server.account_runtime.topics import Topic, position_fields, read_topic
from axile.server.account_runtime.transport import encode
from axile.server.connection_state import ConnectionBinding, record_connection_observation
from axile.server.db.models import now_str
from axile.server.native_store import native_call

PHASE_ORDER = ("triggered", "snapshot", "planning", "executing", "settling")


class AccountState:
    """按主题合并唤醒。读者只保存内容摘要，首帧直接读事实源。"""

    def __init__(self, binding: ConnectionBinding):

        self.binding = binding
        self.receipts = {}
        self.cancel_commands = {}
        self.cancel_observations = OrderedDict()
        self._lock = threading.RLock()
        self._sequence = 0
        self._latest: ConnectionObservation | None = None
        self._progress: dict[str, object] | None = None
        self._session: ConnectionObservation | None = None
        self._last_success_at: str | None = None
        self._last_failure: dict[str, object] | None = None
        self.loop = asyncio.get_running_loop()
        self.maintenance = asyncio.Event()
        self.trace = asyncio.Event()
        self.trades = asyncio.Event()
        self.progress = pb.Progress()
        self.revision = 0
        self.readers: dict[int, set[asyncio.Event]] = {}
        self._pending: set[int] = set()
        self._estimate_lock = asyncio.Lock()
        self._expiry: asyncio.TimerHandle | None = None

    def notify(self, *topics: int) -> None:
        """渠道线程的突发回报只向账户循环提交一次唤醒。"""
        with self._lock:
            scheduled = bool(self._pending)
            self._pending.update(topic for topic in topics if topic in self.readers)
            if self._pending and not scheduled:
                self.loop.call_soon_threadsafe(self._wake)

    def _wake(self):
        with self._lock:
            for topic in self._pending:
                for event in self.readers.get(topic, ()):
                    event.set()
            self._pending.clear()

    def session_changed(self):
        """会话切换会撤销资产和委托同步的可信性。"""
        self.notify(Topic.CONNECTION, Topic.ORDERS, Topic.ASSETS, Topic.ACTIVITY, Topic.ESTIMATE, Topic.RECORDING)
        self.loop.call_soon_threadsafe(self.maintenance.set)

    def observe(self, observation: ConnectionObservation) -> None:
        """序列化观察来源；同一观察回放不刷新确认时间。"""
        with self._lock:
            if observation.kind == "progress":
                self._sequence += 1
                self._progress = observation.progress
                self.notify(Topic.CONNECTION)
                return
            if observation == self._latest:
                return
            self._sequence += 1
            self._latest = observation
            if observation.kind == "session":
                self._session = observation
            elif (
                observation.status in {"error", "recovering"}
                and self._session is not None
                and self._session.status in {"ok", "recovering"}
            ):
                self._session = observation
            if observation.kind == "access" and observation.status == "ok":
                self._last_success_at = observation.observed_at
            if observation.status in {"error", "cooldown"}:
                self._last_failure = {
                    key: value for key, value in asdict(observation).items() if key not in {"status", "kind"}
                }
            sequence = self._sequence
            history = {"last_success_at": self._last_success_at, "last_failure": self._last_failure}
        if observation.kind == "session":
            record_connection_observation(self.binding, sequence, observation, history=history)
        if observation.kind == "session" or observation.status in {"recovering", "error", "cooldown"}:
            self.session_changed()
        else:
            self.notify(Topic.CONNECTION)
            if self.needs_reconciliation:
                self.loop.call_soon_threadsafe(self.maintenance.set)

    @property
    def needs_reconciliation(self) -> bool:
        """原生连接故障恢复后仍需一次真实核对，成功回调不能直接恢复会话就绪。"""
        with self._lock:
            return self._session is not None and self._session.status in {"error", "recovering"}

    def begin(self, execution_id, kind):
        """新的执行拥有独立的阶段身份。"""
        self.progress = pb.Progress(
            execution_id=execution_id,
            phase="triggered",
            changed_at=now_str(),
            status="RUNNING",
            kind=kind.value,
        )
        self.notify(Topic.EXECUTION)
        self.maintenance.set()
        self.trace.set()

    def report(self, execution_id, phase):
        """从渠道线程投递阶段，所有写操作在账户事件循环内排序。"""
        self.loop.call_soon_threadsafe(self._advance, execution_id, phase)

    def _advance(self, execution_id, phase):
        if execution_id != self.progress.execution_id or phase not in PHASE_ORDER:
            return
        if PHASE_ORDER.index(phase) > PHASE_ORDER.index(self.progress.phase):
            self.progress.phase = phase
            self.progress.changed_at = now_str()
            self.notify(Topic.EXECUTION)

    def finish(self, execution_id):
        """清空已结束的进度，拒绝其迟到回调。"""
        if self.progress.execution_id == execution_id:
            self.progress.Clear()
            self.progress.changed_at = now_str()
            self.notify(Topic.EXECUTION)
            self.maintenance.set()
            self.trace.set()

    def connection_table(self, run_id: str, step_id: str) -> dict | None:
        """只返回同一次连接已生成的步骤表，不触发柜台查询。"""
        with self._lock:
            if not self._progress or self._progress.get("run_id") != run_id:
                return None
            return self._progress.get("tables", {}).get(step_id)

    def connection(self, runtime):
        """单次访问成功不改变会话的核对结论。"""
        with self._lock:
            session = self._session
            sequence = self._sequence
            progress = self._progress
            if progress:
                progress = {k: v for k, v in progress.items() if k != "tables"}
        if progress:
            progress = _summary(progress)
            progress["steps"] = [_summary(step) for step in progress.get("steps", [])]
        status = "disconnected" if runtime.disconnected else session.status if session else "uninitialized"
        market = None
        if not runtime.disconnected and (read := getattr(runtime.broker, "market_data_status", None)):
            try:
                status_market = read()
            except Exception:
                status_market = "unavailable"
            market = pb.MarketConnection(status=status_market, sampled_at_ms=clock_now_ms())
        return pb.Connection(
            market=market,
            last_success_at=self._last_success_at,
            last_failure_at=self._last_failure and self._last_failure["observed_at"],
            trading=pb.TradingConnection(
                status=status,
                session=pb.ConnectionSession(
                    status=session.status,
                    observed_at=session.observed_at,
                    message=session.message,
                    label=session.label,
                    kind=session.kind,
                    presentation_json=encode(session.presentation) if session.presentation is not None else None,
                )
                if session
                else None,
                progress_json=encode(progress) if progress is not None else None,
            ),
            ready=runtime.ready,
            needs_reconciliation=self.needs_reconciliation,
            sequence=sequence,
            sampled_at_ms=clock_now_ms(),
        )

    def end_stream(self) -> None:
        """唤醒所有读者以结束流。"""
        for readers in self.readers.values():
            for event in readers:
                event.set()

    async def watch(self, runtime, request):
        """先登记再读取。读取期间发生的新事件留给下一轮。"""
        topic = request.topic
        changed = asyncio.Event()
        with self._lock:
            self.readers.setdefault(topic, set()).add(changed)
        previous = None
        try:
            while not runtime.closing:
                changed.clear()
                frame = await self._frame(runtime, request)
                if (
                    topic in (Topic.ORDERS, Topic.ACTIVITY, Topic.ASSETS, Topic.ESTIMATE)
                    and frame.generation != runtime.generation
                ):
                    continue
                key = _content_key(frame)
                if key != previous:
                    self.revision += 1
                    frame.revision = self.revision
                    frame.reset = previous is None
                    previous = key
                    yield frame
                del frame
                if not runtime.closing:
                    await changed.wait()
        finally:
            with self._lock:
                self.readers[topic].remove(changed)
                if not self.readers[topic]:
                    del self.readers[topic]
            if topic == Topic.ESTIMATE and topic not in self.readers:
                await self._estimate(runtime, release=True)

    async def _estimate(self, runtime, release=False):
        async with self._estimate_lock:
            active = Topic.ESTIMATE in self.readers
            if release and active:
                return
            if self._expiry:
                self._expiry.cancel()
                self._expiry = None
            broker = runtime.broker
            estimate = runtime.plugin.estimate_equity if broker else None
            if estimate is None:
                return
            try:
                value = await native_call(estimate, runtime, subscribed=active and runtime.ready)
                if active and runtime.ready and broker is runtime.broker:
                    if value and (until := value.pop("valid_until", None)) is not None:
                        delay = until - get_default_clock().time() + 0.001
                        self._expiry = self.loop.call_later(max(0, delay), self.notify, Topic.ESTIMATE)
                    return value
            except Exception:
                logger.exception("账户权益读取失败")

    async def _frame(self, runtime, request):
        frame = pb.AccountUpdate(account_id=self.binding.account_id, instance_id=self.binding.instance_id)
        topic = request.topic
        if topic == Topic.CONNECTION:
            frame.generation = runtime.generation
            frame.connection.CopyFrom(self.connection(runtime))
        elif topic == Topic.EXECUTION:
            frame.execution.CopyFrom(self.progress)
            frame.execution.sampled_at_ms = clock_now_ms()
        elif topic == Topic.ESTIMATE:
            frame.generation = runtime.generation
            value = await self._estimate(runtime)
            frame.equity.CopyFrom(
                pb.Equity(sampled_at_ms=clock_now_ms(), estimate_json=encode(value) if value else None)
            )
        elif topic in (Topic.ORDERS, Topic.ASSETS, Topic.ACTIVITY):
            frame.generation = runtime.generation
            await self._attach_ledger(runtime, frame, request)
        else:
            await read_topic(runtime, topic, frame)
        return frame

    async def _attach_ledger(self, runtime, frame, request):
        if not runtime.ready:
            return
        if request.topic == pb.WatchRequest.ORDERS:
            snapshot = self._current_orders(runtime)
            if snapshot is not None:
                await link_executions(runtime.config, snapshot["data"])
                frame.current_orders_json = encode(display_fields(snapshot))
        elif request.topic == pb.WatchRequest.ASSETS:
            try:
                assets = runtime.ledger.read_assets(None, execution=None)
            except RuntimeError:
                return  # 未核清不能用旧快照补齐。
            payload = display_fields(to_payload(assets, mode="json"))
            canonicalize = get_channel(runtime.config.trade_channel).canonicalize_symbol
            for position in payload.get("positions") or []:
                position.update(position_fields(position, canonicalize))
            frame.assets_json = encode(payload)
        elif request.topic == pb.WatchRequest.ACTIVITY:
            activity = read_activity(runtime, request.activity_symbol or None, request.activity_limit or 100)
            await link_executions(runtime.config, activity["orders"] + activity["ended_orders"])
            frame.activity_json = encode(display_fields(activity))

    def _current_orders(self, runtime):
        tracked = list(self.cancel_observations)
        failures = cancellation_failures(runtime, tracked, persist=False)
        message = orders_message(runtime, runtime.ledger.order_view(), failures)
        snapshot = order_snapshot(self.binding, message)
        return merge_snapshot(snapshot, self.receipts)


def _content_key(frame):
    """比较时排除发送时间；不保留上一份持仓或委托载荷。"""
    stamps = [
        (item, item.sampled_at_ms)
        for item in (frame.connection, frame.connection.market, frame.execution, frame.equity)
        if item.sampled_at_ms
    ]
    for item, _ in stamps:
        item.sampled_at_ms = 0
    activity = frame.activity_json
    if activity:
        data = json.loads(activity)
        data.pop("sampled_at", None)
        frame.activity_json = encode(data)
    sequence = frame.connection.sequence
    if sequence:
        frame.connection.sequence = 0
    key = blake2b(frame.SerializeToString(), digest_size=16).digest()
    if sequence:
        frame.connection.sequence = sequence
    for item, stamp in stamps:
        item.sampled_at_ms = stamp
    if activity:
        frame.activity_json = activity
    return key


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


def display_fields(value):
    """只保留可展示的渠道字段。"""
    if isinstance(value, list):
        return [display_fields(item) for item in value]
    if not isinstance(value, dict):
        return value
    result = {k: display_fields(v) for k, v in value.items() if k != "raw"}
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


def _summary(item):
    if not (error := item.get("error")):
        return item
    return {**item, "error": {"reason_code": error.get("reason_code"), "message": "连接步骤失败"}}
