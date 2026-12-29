"""校验并缓存通知脚本。编译产物不持有账户的全局变量和凭据。"""

from __future__ import annotations

import ast
from functools import lru_cache
from types import CodeType

from axile.shared.function_contract import FunctionInputError, has_generator_yield
from axile.shared.python_exception import record_exception

_REQUIREMENTS = frozenset({"daily_return", "supplement_history"})


@lru_cache(maxsize=128)
def compile_notification(code: str) -> tuple[CodeType, tuple[str, ...]]:
    """解析一次，保存声明和包含 notify 函数体的字节码。"""
    if not code.strip():
        raise FunctionInputError("通知函数不能为空")
    try:
        tree = ast.parse(code, filename="<notification>")
        requirements = _validate(tree)
        return compile(tree, "<notification>", "exec"), requirements
    except SyntaxError as exc:
        record_exception(exc, code, "<notification>")
        raise FunctionInputError(f"第 {exc.lineno} 行语法错误") from exc


def validate_notification_function(code: str) -> tuple[str, ...]:
    """校验通知入口并返回静态声明的附加数据需求。"""
    return compile_notification(code)[1]


def _validate(tree: ast.Module) -> tuple[str, ...]:
    functions = [
        node
        for node in tree.body
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name == "notify"
    ]
    if not functions:
        raise FunctionInputError("脚本必须定义 notify(context) 函数")
    if has_generator_yield(functions[-1]):
        raise FunctionInputError("notify 不支持生成器或异步生成器函数")
    parameters = functions[-1].args
    if (
        len(parameters.posonlyargs) + len(parameters.args) != 1
        or parameters.vararg
        or parameters.kwarg
        or parameters.kwonlyargs
    ):
        raise FunctionInputError("notify 必须且只能接收一个 context 参数")

    declarations = [
        node
        for node in tree.body
        if isinstance(node, (ast.Assign, ast.AnnAssign))
        and any(
            isinstance(target, ast.Name) and target.id == "NOTIFICATION_REQUIRES"
            for target in (node.targets if isinstance(node, ast.Assign) else [node.target])
        )
    ]
    if not declarations:
        return ()
    if len(declarations) != 1:
        raise FunctionInputError("NOTIFICATION_REQUIRES 只能声明一次")
    value = declarations[0].value
    if value is None:
        raise FunctionInputError("NOTIFICATION_REQUIRES 必须是字符串列表或元组字面量")
    try:
        requirements = ast.literal_eval(value)
    except (ValueError, TypeError) as exc:
        raise FunctionInputError("NOTIFICATION_REQUIRES 必须是字符串列表或元组字面量") from exc
    if not isinstance(requirements, (tuple, list)) or any(
        not isinstance(name, str) or name not in _REQUIREMENTS for name in requirements
    ):
        raise FunctionInputError("NOTIFICATION_REQUIRES 仅支持 daily_return 和 supplement_history")
    return tuple(dict.fromkeys(requirements))
