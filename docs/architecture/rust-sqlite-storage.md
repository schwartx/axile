# Rust SQLite 存储边界

Python CLI 通过 PyO3（`abi3-py312`）在主进程启动 Rust 服务。Axum 处理 HTTP、WebSocket、SSE 和静态资源。Tokio 运行后台任务和通知投递，Supervisor 管理各账户子进程。脚本校验、算法元数据、Python 交易接口和自定义通知脚本按需调用 Python。首次需要交易接口信息时，Rust 缓存插件声明、市场和账户字段。启动监听、读取静态资源和健康检查均不依赖插件加载。

SQLite 初始化、迁移、查询和业务写入由 Rust 负责。`scripts/build_native_analysis.py` 构建一个 `_core` 扩展，其中的 `_trading` 子模块提供独立账本、策略上下文和离线校验接口。账户进程由 Rust 核心管理账本、执行引擎、流控和回放，所有柜台通过 `axile_broker.h` 加载。`scripts/build_python_adapter.sh` 分别构建 Rust 本地模拟柜台和 Python 交易接口的 PyO3 适配器，两者各自提供独立的动态库。

## 调用与事务

Axum 路由直接调用 Rust 存储层。主进程从服务配置取得数据库路径，通过 Tokio 的 `spawn_blocking` 执行同步 SQLite 操作。前端不能指定数据库路径。存储错误通过 `AnalysisError` 传递，API 将其映射为 HTTP 错误响应。

Python 调用方通过 `native_operation()` 或 `native_operation_sync()` 提交一个完整业务阶段。PyO3 入口在持有 GIL 时提取请求和路径，执行数据库操作、计算和编码时释放 GIL。异步调用在线程中执行，避免阻塞 Python 事件循环。

原始回放的 Axum 路由直接打开 Rust `ReplayIndex`，调用固定的只读查询获取元数据和分块位置。每次请求持有独立读快照，发送响应前结束索引事务。每 100 条 SQLite 指令检查一次取消和预算。页面缓存为 2 MiB，预编译语句缓存最多 64 项，关闭 mmap。单次查询最多返回 256 行和 1 MiB，HTTP 元数据另有响应预算。

## 前端响应边界

Axum 直接返回存储层已编码的 JSON 字节，其他结构化响应使用 `Json`。输出函数负责默认值、空值、数值口径、排序和时间格式。账户配置只回显交易接口声明的公开连接字段，Webhook 和其他内部配置不进入响应。

HTTP 与 SSE 共用委托和撤单回执的公开快照。Rust 扫描算法目录，Python 加载算法并根据参数模型生成 JSON Schema。

Python 内部对象和参数校验见[内部数据对象与输入校验](internal-data.md)。`scripts/check_public_boundaries.py` 检查运行时依赖和源码导入，防止重新引入 Python Web 框架。

## 账户控制配置

`control_policy.rs` 是 override、完整策略、默认值、严格校验和 preset 合并规则的唯一实现。
Rust 账本和存储共享操作与分组定义。默认和 CTP 预设由存储层解析，交易接口只负责提交操作。
Axum 接收 JSON 请求，配置校验由 Rust 执行。接口行为通过 HTTP 测试验证。服务不提供 OpenAPI、Swagger UI 或 ReDoc。

- 保存账户时，Python 校验账户模型与交易接口参数，Rust 在写入前校验 override，数据库保留原始稀疏 JSON。
- 读取账户时，Rust 用配置类型补齐公开字段，Axum 直接返回账户详情的 JSON 字节。
- 执行时，账户子进程中的 Rust 账本负责排队、计数和阻断。主进程的 Supervisor 汇总额度快照，Axum 通过 SSE 分发变化。
- 从 0047 起，计数增量携带最近放行时间。恢复时同时读取旧审计数据，按操作和品种取最新时间。正常放行不再逐笔落库，历史事件只用于诊断，不能用事件条数推算用量。

创建、更新、复制、详情、列表及 policy 的 override 使用相同的公开形状。
`null` 仍表示清除，PATCH 省略字段仍表示保留；规则中的 `unlimited`、优先级 0、操作覆盖存在时关闭缺省预警，以及 `symbol: null` 与 `symbol: {}` 的区别保持不变。
持久化配置损坏时读取返回 `ACCOUNT_DATA` / 500，不以默认策略掩盖；非法写入返回 `ACCOUNT_INPUT` / 422。

配置类型由原生扩展提供。构造、`model_validate()`、`model_dump()` 和 `model_copy()` 保留。
配置校验抛出 `AccountControlConfigError`，提供 `code`、`path` 和 `message`；HTTP 写入错误返回 422，持久化配置损坏返回 500，并保留同一结构。导出结果使用 JSON 兼容的字符串和列表。
账户快照的 `account_control_override` 为普通字典。修改策略时应修改导出的字典后重新解析，
或使用会重新校验的 `model_copy(update=...)`；嵌套属性不可赋值，修改 getter 返回的字典也不会改变快照。
Python 与原生扩展必须一起更新，wheel 构建会检查新增原生能力。已有最近放行时间的数据库禁止降级到 0046，以免丢失额度恢复所需的数据。

## 其他存储约定

Rust 业务入口拥有连接和事务，内部辅助函数接收同一个 `&Connection`，不另开连接或自行提交。需要一起成功的写入包括：

- 账户变更及其绑定、运行状态、连接重置和补发取消；组合保存及目标快照。
- 执行终态主记录、输入引用、全部结果事实、资产历史和摘要引用。执行前输入与执行后资产分别是独立持久化阶段。
- 执行意图、补发步骤及通知 outbox。SDK 发送前必须提交 `pending`，发送成功后的记录故障不能把订单变成可重试发送。
- 账户控制批次整体提交；依赖已落库事实的预警另开后续事务。执行事件审计批次允许逐行 SAVEPOINT，保留单行失败隔离。

正常执行、历史预览和补发共用 `notification_context.rs` 生成的通知内容。通知事件和对应业务变更在同一事务中提交。Rust 后台任务领取事件、调度投递并记录结果，用户自定义通知脚本交给 Python 执行。账户持久化字段解码失败使用 `ACCOUNT_DATA` 和 HTTP 500，请求校验失败使用 `ACCOUNT_INPUT` 和 HTTP 422。

执行输入、终态、订单、成交和资产使用固定 SQL 绑定参数；JSON 字段显式序列化，文本和数值列直接绑定。字段整理函数由在线写入和迁移共用，不再先装入按表名组织的通用批次。历史转换在删除旧列前逐表核对预期字段和落库结果。

分析计算在一致性读快照中运行，通过另一条连接直接写磁盘暂存表。暂存对象负责库和事务的生命周期、完整区间校验及实际行数统计；计算代码不再经过行帧回调或动态列类型解释。最终仍在短写事务内复核源版本和任务身份，复制结果并切换快照指针。
成交只读取一次，同时生成日成本和成交明细；事件单次扫描后分发至三个区间，各保留最新 100 条及完整总数。

共用 JSON 解析、成本聚合及区间读取分别位于 `json_codec.rs`、`cost_summary.rs` 和 `performance_ranges.rs`。迁移与在线路径依赖这些共同能力，在线读取不再反向依赖迁移或发布写入器。

业务写连接使用 WAL、`synchronous=FULL` 和 30 秒 busy timeout，写事务使用 `BEGIN IMMEDIATE`。事务只包住本阶段数据库工作，不能持锁等待策略、worker 或网络。业务读写只打开已有文件，路径错误不能悄悄创建空库。主进程的服务时间由 Rust 生成。执行和算法使用可替换的 Clock，以支持仿真。

连接复用由 Rust 统一管理，所有数据库路径合计最多缓存 8 条空闲连接；读连接、写连接和不同 `foreign_keys` 模式分别复用。Python 的 `analysis_store()` 按当前数据库路径缓存一个只保存路径的 `Store` 句柄，避免重复调用原生构造器；Python 不缓存 SQLite 连接。借用连接时核对数据库文件身份，文件替换后不沿用旧连接；迁移会使对应路径的连接缓存失效。Windows 替换或删除数据库文件前，需先关闭服务或调用 `close_database` 释放缓存句柄。

连接归还前重置未结束的事务；不能重置，或留有附加数据库、临时对象的连接不再复用。分析计算不占用全局独占写入租约，写入互斥由实际的 `BEGIN IMMEDIATE` 事务保证。SDK 日历评估仍在数据库租约和事务之外完成。服务关闭时先停止后台任务、调度与 worker，再通过 `close_database` 释放对应数据库的空闲连接，避免句柄和 WAL 文件继续占用。

Python 异步存储调用被取消后，桥接层会等待原生线程结束，再传播取消，调用方的锁也须保留到这一步。取消、回执丢失或调用进程退出都不能证明事务已回滚；恢复依据数据库已提交状态和本次操作身份，不能仅因缺少回执而重发。

迁移目标及兼容检查见 [Rust 迁移入口](../../axile/shared/storage/src/migrations.rs)，备份与恢复见[升级与回退](../performance/business-facts.md#升级与回退)。
