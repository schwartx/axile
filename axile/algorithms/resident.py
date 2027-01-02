"""常驻策略和组合增强算法共用的 Python 插件入口。"""

from __future__ import annotations

import asyncio
import importlib.util
import inspect
import json
import sys
from itertools import count
from typing import Any
from uuid import uuid4

from axile.algorithms.core.runtime import Scope
from axile.shared._native import _core


class TradingApi:
    """一次事件的交易权限。命令返回请求编号，结果由后续 receipt 事件交付。"""

    def __init__(self, event, serial):
        self.now_us = event["time_us"]
        self.sequence = event["sequence"]
        self.symbol = event["symbol"]
        self.base = event["base"]
        self._serial = serial
        self._commands = []

    def _send(self, command, **fields) -> int:
        if self._commands is None:
            raise RuntimeError("本次事件的交易权限已结束")
        if fields.get("symbol") is None:
            fields.pop("symbol", None)
        ticket = next(self._serial)
        self._commands.append({"op": "resident", "id": ticket, "data": {"command": command, **fields}})
        return ticket

    def subscribe(self, symbols: list[str]) -> int:
        """增量订阅合约，回执返回期望订阅集合。"""
        return self._send("subscribe", symbols=symbols)

    def unsubscribe(self, symbols: list[str]) -> int:
        """释放本策略的订阅，其他消费者不受影响。"""
        return self._send("unsubscribe", symbols=symbols)

    def quote(self, symbol: str) -> int:
        """读取本策略收到的新鲜行情。"""
        return self._send("quote", symbol=symbol)

    def assets(self) -> int:
        """读取账户资金及持仓。"""
        return self._send("assets")

    def submit(
        self, side: str, quantity: float, price: float | None, *, intent: str, protection=None, symbol=None
    ) -> int:
        """用稳定的业务编号报单。price 为 None 时以当前有效盘口申请市价单。"""
        return self._send(
            "submit", side=side, quantity=quantity, price=price, intent=intent, protection=protection, symbol=symbol
        )

    def buy_open(self, quantity, price, *, intent, protection=None, symbol=None) -> int:
        """买入开多，仅事件策略可随主单附带保护。"""
        return self.submit("buy_open", quantity, price, intent=intent, protection=protection, symbol=symbol)

    def sell_open(self, quantity, price, *, intent, protection=None, symbol=None) -> int:
        """卖出开空，仅事件策略可随主单附带保护。"""
        return self.submit("sell_open", quantity, price, intent=intent, protection=protection, symbol=symbol)

    def buy_close(self, quantity, price, *, intent, symbol=None) -> int:
        """买入平空，今昨仓由宿主按规则分配。"""
        return self.submit("buy_close", quantity, price, intent=intent, symbol=symbol)

    def sell_close(self, quantity, price, *, intent, symbol=None) -> int:
        """卖出平多，今昨仓由宿主按规则分配。"""
        return self.submit("sell_close", quantity, price, intent=intent, symbol=symbol)

    def snapshot(self, *, symbol=None) -> int:
        """账户策略默认查询全部持仓和未结委托，可指定单个合约。"""
        return self._send("snapshot", symbol=symbol)

    def order(self, order_id: str, *, symbol=None) -> int:
        """查询当前账本中的本实例委托和成交明细。"""
        return self._send("order", order_id=order_id, symbol=symbol)

    def intent(self, intent: str) -> int:
        """按业务编号查询本实例历次发送记录，包含拆单和重启前的回执。"""
        return self._send("intent", intent=intent)

    def cancel(self, order_id: str, *, symbol=None) -> int:
        """申请撤销本实例的未结委托，结果以回报为准。"""
        return self._send("cancel", order_id=order_id, symbol=symbol)

    def protect_position(self, *, long: bool, quantity: float, average: float, plan: dict, symbol=None) -> int:
        """为已有可平仓位创建独立保护组。"""
        return self._send("protect_position", long=long, quantity=quantity, average=average, plan=plan, symbol=symbol)

    def cancel_protection(self, group_id: str, *, symbol=None) -> int:
        """撤销本实例尚未触发且已核清的保护。"""
        return self._send("cancel_protection", group_id=group_id, symbol=symbol)

    def conditional_detail(self, group_id: str, *, symbol=None) -> int:
        """查询本实例创建的保护组和触发记录。"""
        return self._send("conditional_detail", group_id=group_id, symbol=symbol)

    def set_timer(self, key: str, due_us: int, expires_us: int | None = None) -> None:
        """按宿主微秒时钟设置或替换同名计时器。"""
        self._send("timer", key=key, due_us=due_us, expires_us=expires_us)

    def after_timer(self, key: str, after_us: int, expires_us: int | None = None) -> None:
        """从本次事件时间起等待指定微秒。"""
        self._send("after_timer", key=key, after_us=after_us, expires_us=expires_us)

    def trading_timer(self, key: str, minutes: int, cutoff_us: int, *, symbol=None) -> None:
        """按合约交易分钟计时，跳过休市并受截止时间约束。"""
        self._send("trading_timer", key=key, minutes=minutes, cutoff_us=cutoff_us, symbol=symbol)

    def cancel_timer(self, key: str) -> None:
        """取消本实例的同名计时器。"""
        self._send("cancel_timer", key=key)

    def checkpoint(self, payload: Any) -> None:
        """回调完成后保存可序列化的插件状态。"""
        self._send("checkpoint", payload=payload)

    def trace(self, message: str) -> None:
        """将日志关联至本实例和合约。"""
        self._send("trace", message=message)


class Session:
    """由 Python ABI 适配器在实例工作线程创建。入口文件来自已安装清单。"""

    def __init__(self, config, symbol, rules):
        config = json.loads(config)
        self.serial = count(1)
        rules = json.loads(rules)
        self.account = rules.pop("runtime", None)
        self.generation = rules.pop("generation", None)
        self.symbol = symbol.decode()
        self.retired = None
        self.scope = None
        self.module = f"_axile_resident_{uuid4().hex}"
        spec = importlib.util.spec_from_file_location(self.module, config["resident"]["source"])
        if not spec or not spec.loader:
            raise ImportError(f"无法加载常驻插件 {config['method']}")
        module = importlib.util.module_from_spec(spec)
        sys.modules[self.module] = module
        try:
            spec.loader.exec_module(module)
            self.plugin = module.create(self.symbol, config["params"], rules)
            if not callable(getattr(self.plugin, "on_event", None)):
                raise TypeError("常驻插件需要实现 on_event(event, api)")
        except BaseException:
            sys.modules.pop(self.module, None)
            raise

    async def _event(self, callback):
        if self.retired is None:
            owner = _core._strategy_view(self.account)
            self.retired = owner._resident_closed(self.symbol, self.generation)
        task = asyncio.current_task()

        def cancel(_):
            task.cancel()

        self.retired.add_done_callback(cancel)
        try:
            return await callback
        finally:
            self.retired.remove_done_callback(cancel)

    def _invoke(self, fn, *args):
        result = fn(*args)
        if inspect.isawaitable(result):
            if self.scope is None:
                self.scope = Scope(self.account)
            if self.plugin is not None and self.generation is not None:
                result = self._event(result)
            return self.scope.submit(result).result()
        return result

    def drive(self, raw, _wake):
        """交付一次事件，收集并封存本次回调发出的命令。"""
        event = json.loads(raw)
        api = TradingApi(event, self.serial)
        try:
            self._invoke(self.plugin.on_event, event, api)
            return json.dumps(api._commands, allow_nan=False, separators=(",", ":"))
        except Exception as error:
            # 失败的回调丢弃整批未提交命令，原因由宿主写入实例状态。
            return json.dumps(
                [{"op": "resident", "id": next(self.serial), "data": {"command": "fail", "message": str(error)[:512]}}]
            )
        finally:
            api._commands = None

    def close(self):
        """停止插件并释放实例的异步运行环境。"""
        plugin, self.plugin = self.plugin, None
        if plugin is None:
            return
        try:
            if callback := getattr(plugin, "on_stop", None):
                self._invoke(callback)
        finally:
            if self.scope is not None:
                self.scope.close()
            sys.modules.pop(self.module, None)
