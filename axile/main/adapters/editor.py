"""通过当前 CPython 的 AST 检查编辑器入口，不执行用户代码。"""

from dataclasses import dataclass
from typing import Annotated

from msgspec import Meta

from axile.main.adapters import parse_body
from axile.main.editor_contract import EditorKind, check_editor_contract


@dataclass(kw_only=True)
class ContractRequest:
    """当前代码及页面要求的入口契约。"""

    code: Annotated[str, Meta(max_length=2 * 1024 * 1024)]
    kind: EditorKind


def contract(payload: dict) -> dict[str, list[dict[str, object]]]:
    """返回入口函数诊断与类型标注修复。"""
    request = parse_body(ContractRequest, payload)
    return check_editor_contract(request.code, request.kind)


def executable(tool: str) -> str:
    """在当前 Python 环境查找工具，避免 Windows 模块启动器额外创建孙进程。"""
    if tool == "ty":
        from ty import find_ty_bin

        return find_ty_bin()
    from ruff import find_ruff_bin

    return find_ruff_bin()
