"""同一操作者实例间的数据传送入口。"""

from __future__ import annotations

import json
import tempfile
from pathlib import Path

from fastapi import APIRouter, File, HTTPException, UploadFile
from fastapi.responses import FileResponse

from axile.common.serialization import parse_input
from axile.server import data_transfer as service
from axile.server.native_store import native_call

router = APIRouter(prefix="/transfer", tags=["transfer"])


def _package(batch: str) -> Path:
    if len(batch) != 32 or any(c not in "0123456789abcdef" for c in batch):
        raise HTTPException(422, "无效传送批次")
    path = service.root() / "outbox" / batch / "data.axile"
    if path.is_symlink() or path.parent.is_symlink() or not path.is_file():
        raise HTTPException(404, "数据包已确认、取消或不存在")
    return path


@router.post("/packages", response_model=None)
async def prepare_download(plan: dict):
    """Prepare once, then let the browser download without a JavaScript-sized package buffer."""
    try:
        async with service._lock:
            package, manifest = await native_call(service.export_package, _plan(plan))
    except ValueError as exc:
        raise HTTPException(409, str(exc)) from exc
    return {"batch": manifest["batch"], "size": package.stat().st_size}


@router.get("/packages/{batch}", response_model=None)
async def download_package(batch: str):
    """Stream a prepared package through the browser download manager."""
    return FileResponse(_package(batch), filename="data.axile", media_type="application/octet-stream")


@router.delete("/packages/{batch}", response_model=None)
async def cancel_package(batch: str):
    """Remove the pending copy while retaining original recordings."""
    _package(batch)
    async with service._lock:
        return await native_call(service._operation, "cancel_package", batch=batch)


def _plan(value: dict) -> service.TransferPlan:

    try:
        return parse_input(service.TransferPlan, value)
    except ValueError as exc:
        raise HTTPException(
            422,
            {
                "message": "请检查时间范围、来源端、定时间隔",
                "errors": [{"type": "value_error", "msg": str(exc)}],
            },
        ) from exc


@router.get("/settings", response_model=None)
def get_settings():
    """返回规则与最近调度结果。"""
    value = service.settings()
    last = service.root() / "last-run.json"
    return {**value, "last_run": json.loads(last.read_text(encoding="utf-8")) if last.exists() else None}


@router.put("/settings", response_model=None)
async def save_settings(plan: dict):
    """保存规则并更新定时任务。"""
    await native_call(service.save_plan, _plan(plan))
    service.configure_schedule()
    return {"saved": True}


@router.post("/export", response_model=None)
async def export(plan: dict, requester: str = ""):
    """响应远端拉取或导出离线包。"""
    try:
        async with service._lock:
            if requester:
                try:
                    package = await native_call(service.prepare_package, _plan(plan), requester)
                finally:
                    # 准备包时可能补交上次回执，回到事件循环后更新清理计划。
                    service.configure_cleanup_schedule()
            else:
                package, _ = await native_call(service.export_package, _plan(plan))
        return FileResponse(package, filename=package.name, media_type="application/octet-stream")
    except Exception as exc:
        raise HTTPException(409, "无法导出，请检查时间范围与数据库版本") from exc


async def receive_file(file: UploadFile) -> dict:
    """流式接收有大小预算的数据包。"""
    async with service._lock:
        with tempfile.TemporaryDirectory(dir=service.root(), prefix="upload-") as temporary:
            path = Path(temporary) / "data.axile"
            total = 0
            try:
                with path.open("wb") as destination:
                    while data := await file.read(1024 * 1024):
                        total += len(data)
                        if total > service.MAX_BYTES:
                            raise HTTPException(413, "数据包过大，请缩短范围")
                        destination.write(data)
                return await native_call(service.import_package, path)
            except HTTPException:
                raise
            except Exception as exc:
                raise HTTPException(
                    409, "接收失败：请检查数据包完整性、版本和本机是否为空或属于同一来源；请暂停本机调度"
                ) from exc
            finally:
                await file.close()


@router.post("/import", response_model=None)
async def import_file(file: UploadFile = File(...)):
    """通过本机页面导入离线包。"""
    return await receive_file(file)


@router.get("/identity", response_model=None)
def identity():
    """返回实例身份，供拉取端拒绝请求本机。"""
    value = service.settings()
    return {"source_id": value["source_id"]}


@router.post("/check-source", response_model=None)
async def check_source(plan: dict):
    """检测来源端连接和身份，不拉取数据。"""
    value = _plan(plan)
    try:
        return await service.check_source(value.source_url)
    except ValueError as exc:
        raise HTTPException(409, str(exc)) from exc


@router.post("/pull", response_model=None)
async def pull(plan: dict):
    """主动从来源端拉取数据并交回接收确认。"""
    try:
        return await service.move(_plan(plan))
    except Exception as exc:
        raise HTTPException(409, "拉取未完成，请检查来源端；源数据仅在确认后清理") from exc


@router.post("/acknowledge", response_model=None)
async def acknowledge(receipt: dict, plan: dict):
    """验证确认并按保留规则清理已传送数据。"""
    try:
        async with service._lock:
            return await native_call(service.acknowledge, receipt, _plan(plan))
    except Exception as exc:
        raise HTTPException(409, "接收确认无效或清理未完成") from exc
    finally:
        # 回执处理可能在写入待清理标记后中断。
        service.configure_cleanup_schedule()


@router.post("/move", response_model=None)
async def prepare_move(plan: dict, requester: str = ""):
    """生成唯一的迁移清单和本批业务数据。"""
    try:
        async with service._lock:
            return await native_call(
                service._operation, "prepare_direct", requester=requester, **service._plan_request(_plan(plan))
            )
    except ValueError as exc:
        raise HTTPException(409, "无法创建在线迁移清单") from exc


@router.get("/move/{batch}/{name:path}", response_model=None)
async def move_file(batch: str, name: str):
    """直接从原始录制读取，支持按 Range 续传。"""
    try:
        value = await native_call(service._operation, "direct_file", batch=batch, name=name)
    except ValueError as exc:
        raise HTTPException(404, "迁移录制不可用") from exc
    return FileResponse(value["path"], media_type="application/octet-stream")
