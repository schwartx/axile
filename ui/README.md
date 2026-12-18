# Axile 管理界面

在 `ui/` 运行 `bun install --frozen-lockfile` 安装依赖。按改动运行 `bun run typecheck`、`bun run lint` 或 `bun run build`。交互验证见[测试指南](../tests/README.md)。

## 错误处理维护

错误归属、全局断连收口和只读恢复约定见 [错误展示与连接恢复](docs/error-handling.md)。
新增错误入口须声明操作语义；恢复回调只允许读取，不得重放写操作。
