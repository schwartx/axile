# Rust SQLite 存储边界

第一方生产代码的 SQLite 查询、业务写入、初始化和迁移由 Rust 负责。Python 保留 HTTP 鉴权与参数校验、普通 dataclass 数据对象、策略、渠道 SDK、Clock 和调度编排。`db/models/` 中的模型保留业务字段、默认值和验证规则，不持有 ORM 会话。

存储层通过 `_core` 提供账户快照的持久化。`rust/trading` 通过 `_trading` 暴露 `rust/accounting` 的账户账本、执行引擎和流控，供实盘与仿真共用。模拟撮合和跟随结算也由 `rust/trading` 提供。`scripts/build_native_analysis.py` 同时构建这两个扩展。

## 调用与事务

Python 通过 `native_operation()` 或 `native_operation_sync()` 调用一个完整业务阶段，每个阶段只跨一次 FFI 边界，传入数据库路径和请求。Rust 返回必要的 DTO、回执，纯 HTTP 查询直接返回最终 JSON 字节，避免结果在两种语言之间反复拆装。数据库路径来自服务配置；显式路径用于已捕获数据库的记录器、探测或测试边界，不由前端查询参数指定。原生错误保留 `(code, message)`，由所属 API 映射为既有错误响应。Rust 内部直接传递 `AnalysisError`，数据库和 I/O 失败保留底层 `source`；仅旧读取与编码接口在边界适配字符串错误，不把结构化错误拼成字符串再解析。

PyO3 入口在持有 GIL 时取得请求和路径，等待数据库、查询、计算和编码时释放 GIL。异步入口在线程中执行，避免 SQLite 等待阻塞事件循环。Python 只保留少量按领域命名的读取和模型辅助函数，例如 `repositories.py`；不要增加 Session 兼容层、通用 SQL 代理或 Python 存储回退。

原始回放的独立索引使用 `ReplayIndex` 固定只读查询目录。Python 只传查询名和绑定参数，不能提交 SQL；原生连接按请求持有读快照，查询每 100 条 SQLite 指令检查取消和预算，页面缓存 2 MiB、预编译语句缓存最多 64 项，关闭 mmap。单次结果最多 256 行和 1 MiB，HTTP 元数据还受更小的既有响应预算约束；每次响应发送前结束索引事务。

## 前端响应边界

前端 API 不注册 Pydantic 响应模型。已有 Rust JSON 出口继续以 `Response` 逐字节透传；Python 只负责必要协调和公开字段投影，并在返回普通值的路由显式声明 `response_model=None`。默认值、空值、数值口径、排序与时间格式由所属输出函数负责。账户配置仍通过渠道声明的连接字段白名单回显，Webhook 和其他内部配置不进入响应。

委托与撤单回执由账户服务使用普通字典管理，HTTP 与 SSE 共用同一份公开快照；任务身份、版本、终态和核对落库规则不变。算法目录直接消费原生扫描结果，算法参数 JSON Schema 继续由参数模型生成。

第一方内部对象使用 dataclass，输入校验集中在配置编辑和执行入口，不在数据库读取、worker 转发或普通对象复制时重复运行。算法参数与表单 Schema 共享类型声明；见[内部数据对象与输入校验](internal-data.md)。不得再建立一套仅用于响应的模型。路由结构检查见 `scripts/check_public_boundaries.py`。

## 账户控制配置

`control_policy.rs` 是 override、完整策略、默认值、严格校验和 preset 合并规则的唯一实现。
Python 渠道声明 operation、group 和 preset，默认注册表在注册时将合法键发布给 Rust；私有插件仍通过原有注册入口扩展。
HTTP 外层账户模型只承接 JSON 对象，配置校验由 Rust 执行。服务不再提供 OpenAPI、Swagger UI 或 ReDoc；接口行为通过 HTTP 测试验证。

- 保存：Python 校验账户其他字段，Rust 在写入前校验 override，数据库保留原始稀疏 JSON。
- 读取：Rust 用配置类型补齐公开字段，并直接生成账户详情、列表的最终 JSON 字节；Python 直接返回响应。
- 执行：Python 将 preset 和 override 交给 Rust 一次解析，取得独立、只读的有效策略快照；guard 继续负责 Clock、排队、计数、等待与阻断。
- 监控：每轮刷新为每个账户解析一次快照，持久化请求、历史展示和当前展示复用该快照。

创建、更新、复制、详情、列表及 policy 的 override 使用相同的公开形状。
`null` 仍表示清除，PATCH 省略字段仍表示保留；规则中的 `unlimited`、优先级 0、操作覆盖存在时关闭缺省预警，以及 `symbol: null` 与 `symbol: {}` 的区别保持不变。
持久化配置损坏时读取返回 `ACCOUNT_DATA` / 500，不以默认策略掩盖；非法写入返回 `ACCOUNT_INPUT` / 422。

Python SDK 的配置类仍从 `axile.executor.account_control.models` 导入，实际类型为 PyO3 快照，
不再继承 Pydantic。构造、`model_validate()`、`model_dump()` 和 `model_copy()` 保留；
配置校验抛出 `AccountControlConfigError`，提供 `code`、`path` 和 `message`；HTTP 写入错误返回 422，持久化配置损坏返回 500，并保留同一结构。导出结果使用 JSON 兼容的字符串和列表。
账户快照的 `account_control_override` 为普通字典。修改策略时应修改导出的字典后重新解析，
或使用会重新校验的 `model_copy(update=...)`；嵌套属性不可赋值，修改 getter 返回的字典也不会改变快照。
Python 与原生扩展必须一起更新，wheel 构建会检查新增原生能力。此调整不迁移数据库。

## 其他存储约定

Rust 业务入口拥有连接和事务，内部辅助函数接收同一个 `&Connection`，不另开连接或自行提交。需要一起成功的写入包括：

- 账户变更及其绑定、运行状态、连接重置和补发取消；组合保存及目标快照。
- 执行终态主记录、输入引用、全部结果事实、资产历史和摘要引用。执行前输入与执行后资产分别是独立持久化阶段。
- 执行意图、补发步骤及通知 outbox。SDK 发送前必须提交 `pending`，发送成功后的记录故障不能把订单变成可重试发送。
- 账户控制批次整体提交；依赖已落库事实的预警另开后续事务。执行事件审计批次允许逐行 SAVEPOINT，保留单行失败隔离。

执行通知的内容统一由 `notification_context.rs` 投影，正常执行、历史预览和补发共用。Python 选择可信资产快照并提供渠道操作文字；纯计算入口 `execution_notification_context` 不接收数据库路径。补发模块只管理步骤、组状态及通知入队，通知仍在原事务内提交。账户持久化字段解码失败使用 `ACCOUNT_DATA`，HTTP 返回 500；请求校验继续使用 `ACCOUNT_INPUT` 和 422。

执行输入、终态、订单、成交和资产使用固定 SQL 绑定参数；JSON 字段显式序列化，文本和数值列直接绑定。字段整理函数由在线写入和迁移共用，不再先装入按表名组织的通用批次。历史转换在删除旧列前逐表核对预期字段和落库结果。

分析计算在一致性读快照中运行，通过另一条连接直接写磁盘暂存表。暂存对象负责库和事务的生命周期、完整区间校验及实际行数统计；计算代码不再经过行帧回调或动态列类型解释。最终仍在短写事务内复核源版本和任务身份，复制结果并切换快照指针。
成交只读取一次，同时生成日成本和成交明细；事件单次扫描后分发至三个区间，各保留最新 100 条及完整总数。

共用 JSON 解析、成本聚合及区间读取分别位于 `json_codec.rs`、`cost_summary.rs` 和 `performance_ranges.rs`。迁移与在线路径依赖这些共同能力，在线读取不再反向依赖迁移或发布写入器。

业务写连接使用 WAL、`synchronous=FULL` 和 30 秒 busy timeout，写事务使用 `BEGIN IMMEDIATE`。事务只包住本阶段数据库工作，不能持锁等待策略、worker 或网络。业务读写只打开已有文件，路径错误不能悄悄创建空库。业务时间戳由 Python Clock 生成并传入 Rust，保持仿真时钟可替换。

连接复用由 Rust 统一管理，所有数据库路径合计最多缓存 8 条空闲连接；读连接、写连接和不同 `foreign_keys` 模式分别复用。Python 的 `analysis_store()` 按当前数据库路径缓存一个只保存路径的 `Store` 句柄，避免重复调用原生构造器；Python 不缓存 SQLite 连接。借用连接时核对数据库文件身份，文件替换后不沿用旧连接；迁移会使对应路径的连接缓存失效。Windows 替换或删除数据库文件前，需先关闭服务或调用 `close_database` 释放缓存句柄。

连接归还前重置未结束的事务；不能重置，或留有附加数据库、临时对象的连接不再复用。分析计算不占用全局独占写入租约，写入互斥由实际的 `BEGIN IMMEDIATE` 事务保证。SDK 日历评估仍在数据库租约和事务之外完成。服务关闭时先停止后台任务、调度与 worker，再通过 `close_database` 释放对应数据库的空闲连接，避免句柄和 WAL 文件继续占用。

异步调用被取消后，桥接层会等待原生线程结束，再传播取消，调用方的锁也须保留到这一步。取消、回执丢失或调用进程退出都不能证明事务已回滚；恢复依据数据库已提交状态和本次操作身份，不能仅因缺少回执而重发。

## 迁移与维护

Rust 的迁移引擎负责空库直建最终 `0034`、已发布 `0033` 到 `0034` 的转换，以及符合条件时回退到 `0033`。`0001`—`0032` 在数据库变更前拒绝，提示先用 Axile `v0.23.1` 升至 `0033`。无版本的非空库、未知版本及开发期中间结构也拒绝转换。Axon 将私有规则作为数据一次传入，Rust 在同一事务中完成公共迁移和私有 `axon_0001` 迁移，全部成功后提交。继续使用 `alembic_version`、`axon_alembic_version`，不调用 Python Alembic 回调；`ANALYSIS_FACT_SCHEMA=40` 是分析事实版本，不是迁移修订号。`current` 和 `check` 只读，数据库不存在时保持不存在。降级保留证据可表示性和字段恢复冲突检查，不能为完成降级丢弃证据。
迁移验收以真实标签 `v0.23.1` 生成的 `0033` 数据库为起点，验证升级、降级、重复升级和失败回滚；开发期 `0034`—`0039` 不作为兼容基线，新版 `0034` 还需核对最终结构。

最终 0034 将账户主键改为 SQLite `AUTOINCREMENT`，新编号也避开旧库残留的账户编号；降级到 0033 恢复原主键规则。执行摘要从冻结事实按需计算，通知捕获保存当时的完整正文。绩效缓存从业务事实重算，线上读取只接受最终五表格式。

跨入 0034 自动保存包含已提交 WAL 数据的一致备份。业务转换和公共/私有版本写入原子提交；失败回滚原库，成功降级重新生成 0033 业务文档，无法无损承接的待完成事实会阻止降级。操作边界和备份恢复见[升级与回退](../performance/business-facts.md#升级与回退)。

测试 oracle、SQLite 夹具以及历史 Alembic/SQLAlchemy 对照留在开发测试侧，不进入生产存储路径。原生初始化与只读迁移检查见 `tests/contracts/test_native_storage_runtime.py`，桥接取消和真实事务契约分别见 `tests/contracts/test_native_store_bridge.py`、`tests/storage/test_native_storage_transactions.py`。维护目标是 Python 更薄、存储边界统一、行为容易核对；总行数可以随 Rust 实现和必要验证增加。

入口代码见 [`native_store.py`](../../axile/server/native_store.py)、[`python.rs`](../../rust/storage/src/python.rs) 和 [`migrations.rs`](../../rust/storage/src/migrations.rs)。结构化事实的表结构与证据语义见[执行业务事实的结构化存储](../performance/business-facts.md)。

## Crate 命名与拆分评估

Rust 实现在 `rust/storage/`，Cargo 包名为 `axile-storage`。Python 导入入口仍是
`axile.server._native._core`；构建脚本仍使用 `scripts/build_native_analysis.py`。
crate 同时承担 SQLite 业务存储和分析，`analysis` 不再适合作为整个 crate 的名字。
Rust 工具链固定为 1.99.1，由 Axile、Axon 各自根目录的 `rust-toolchain.toml` 声明。质量检查和发布工作流使用同一版本，不维护最低版本验证。

当前保留单 crate。按现有源码依赖，拆分边界如下：

| 候选 | 当前依赖与调用方 | 结论 |
| --- | --- | --- |
| `replay.rs` | 只依赖标准库和 `serde::Serialize`；`performance.rs` 消费账本，`fact_observation.rs` 构造 `Observation` | 可直接提取纯计算 crate；现有 14 个单元测试可随迁 |
| `performance.rs` | 依赖 SQLite、事实扫描与完整性校验、数据库日历 | 不能直接作为纯计算 crate 提取；需先分离数据库读取和计算 |
| `costs.rs` | SQL 聚合、成交事实类型、快照时间、迁移兼容逻辑和发布范围读取 | 暂留存储层；整体移入计算 crate 会反向引入存储依赖 |
| `publication.rs` 与 `native_publication/` | 读取一致性快照、流式结果暂存、版本校验及原子发布 | 作为一个存储流程保留，避免跨 crate 分散事务职责 |
| `python.rs` | 直接调用多个存储领域入口 | 技术上可独立绑定 crate，但目前会扩大存储 API 的公开面，收益不足 |

若出现独立计算调用方，第一步仅提取 `replay.rs` 到 `axile-analytics`，依赖方向为
`axile-storage -> axile-analytics -> serde`。账本的 `Observation`、`ReplayClose`、
`ReplayLedger` 和引擎版本由计算 crate 持有，事实读取器继续留在存储层构造输入。
先保持现有输入语义，不增加通用数据源接口或额外 DTO 转换。验收包括随迁账本测试、
收益分析回归和发布集成测试。

当前账本只有一个生产计算消费模块，也没有独立发布需求；因此本次只改名，
不增加第二个 crate。这是一份源码依赖评估，尚未通过试拆编译验证。
