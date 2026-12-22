# 测试指南

## 永久测试准入

每次修改都要验证，默认不新增永久单元测试。优先复用已有检查，普通修改用一次性脚本、
临时断言或交互验证，记录结果后清理。

默认删除，举证保留。优先保护错单与资金风险、不可逆数据损失、难以人工验证的核心算法和状态机、重大故障复发。
删掉它，哪种严重业务故障会失去最后一道有效检查？
说不清后果、已有同等保障或只检查实现细节的用例应删除，同时清理专用夹具。行数和函数数没有最低要求。

- 围绕业务能力组织用例。计算、持久化和事务规则由实现它们的层验证。Python 调用 Rust 时，
  只额外验证跨语言特有的风险，例如数值精度、错误映射和调用取消，避免两边复制整套输入。
- 优先使用真实业务组件、临时数据库和可控时钟。仅模拟外部依赖或注入必要故障。
- 按准备、执行、断言写直线流程。预期结果应独立可核对。超限先删重复场景和替身，禁止压行、搬目录、拆出无意义的辅助函数或用宏和数据生成隐藏逻辑。

## Test Quality 硬限制

存量和新增统一全量检查。配置见 [pyproject.toml](../pyproject.toml) 的 `[tool.test-quality]`。

| 指标 | Python | Rust | 前端 |
|---|---:|---:|---:|
| 测试函数有效行 | 30 | 30 | 20 |
| 辅助函数及 fixture 有效行 | 25 | 25 | 15 |
| 圈复杂度 | 2 | 2 | 1 |
| 控制流嵌套 | 1 | 1 | 0 |
| 函数参数 | 4 | 4 | 2 |
| 单文件测试有效行 | 150 | 150 | 60 |
| 永久测试物理行 | 2,500 | 1,500 | 150 |

- 有效行含装饰器、属性和参数表，排除空行和纯注释。物理行含所有专用辅助代码，Rust 只计测试区域和独立测试文件。Python、Rust 维护目标分别为 2,000、1,200 行。
- 单函数最多 1 个 Mock、2 次 monkeypatch 修改，辅助函数同样检查。单测试最多 5 个参数化场景。使用显式列表或元组，pytest 收集时还会核对 fixture 组合后的实际数量。
- 禁止一行塞多条语句、嵌套推导式或三元表达式、在测试内定义函数或类型。单表达式最多 2 个布尔运算符，语言自身的复杂度限制同时生效。禁止用 Rust 宏隐藏控制流和生成测试。

## 前端与 PR 门禁

前端默认不保留永久测试。仅前端独有的交易资金风险、推送乱序与重连、复杂二进制协议或 WASM 边界、
重大历史故障可例外。页面、样式、普通表单和封装在开发期间使用类型检查、lint、构建和本地真实浏览器验证。
临时脚本用后删除，CI 不启动浏览器。现有回归在 ui 下运行 `bun test`。

三种语言的新功能和修复都不强制增加测试。禁止为假设性异常、覆盖率数字或重复验证其他层的规则编写用例。
PR 与共同祖先比较，各语言物理行正增量之和超过 30 行警告、超过 80 行失败，前端单独净增超过 20 行失败。
历史样本单独报告字节数及变化，只允许保存输入与独立期望。

以下情况只警告，审查时说明具体风险或简化代码。

- 新增永久测试。前端必须说明其他层无法验证的风险。
- 单行超过 120 字符、单函数超过 6 条断言、单文件超过 6 个辅助函数或同文件直接辅助调用超过 3 层。
- 新增连续 15 行重复测试代码。检查器只识别语法结构和直接调用，跨语言重复、动态调用和用例价值仍需人工判断。

本地 pre-push 运行全量门禁。第二条命令额外检查 PR 增量。

```sh
uv run python scripts/check_test_quality.py
uv run python scripts/check_test_quality.py --base origin/main
```

## 运行现有测试

交易约束与订单状态在 `trading/`，
业务编排在 `workflows/`，迁移和原生事务在 `storage/`，交易接口、发行和公共边界在 `contracts/`。
共用时钟、数据库和交易接口构造器在 `support/`。历史样本保存在 `fixtures/`。

先按[源码安装](../docs/site/guide/install.md)构建核心和独立的 Python 适配器，再安装测试依赖。

```sh
uv sync --locked --group dev --extra tqsdk --extra gm
uv run --no-sync pytest tests/
uv run --no-sync pytest tests/trading/
uv run --no-sync pytest tests/storage/ tests/contracts/
```

离线回归使用本地数据和模拟交易接口。只有构建 CTP 插件时才需要官方 SDK。Linux CI 会导入天勤和掘金 SDK，macOS 跳过掘金。
pytest 使用临时 config.toml、SQLite 库和日志目录，子进程共用 AXILE_CONFIG_TOML。
测试不得读写工作目录中的 axile.db。

Rust 测试按业务选择 crate，使用工作树外的任务专用 `CARGO_TARGET_DIR`，顺序运行。
以下命令覆盖无 Python 账户、记账、分析、存储和原始回放。原始回放测试需要 `raw-only`。

```bash
cargo test --locked --features runtime --lib
cargo test --locked --manifest-path axile/shared/accounting/Cargo.toml --lib
cargo test --locked --manifest-path axile/shared/analysis-core/Cargo.toml
cargo test --locked --manifest-path axile/shared/storage/Cargo.toml
cargo test --locked --manifest-path axile/shared/storage/Cargo.toml --features python
cargo test --locked --manifest-path axile/shared/replay-heat/Cargo.toml --features raw-only
```

默认存储测试不包含 `python` 特性下的代码。跨语言行为另用当前源码构建的原生扩展验证。

CTP 目录、天勤资产等联机查询仅在明确授权后做一次性只读验证。凭据来自环境或外部配置，不入库。

新增测试应保持确定性，不依赖执行顺序、真实时钟或公网服务。交易接口插件自身的实现测试
应放在对应插件项目，公共核心只验证开放注册协议与通用行为。

## 维护约定

- 普通组件、布局、文案、截图和源码字符串不作为前端永久回归。页面检查在本地用 ego-browser 或 agent-browser。
- 资金、数量、开平仓、撤单、成交去重、故障恢复和迁移必须验证独立失败边界。不要为百分比补断言。
- 修改检查脚本、预算、CI 或解析器时独立审阅规则变化。静态检查与功能回归都必须运行。


## 关键风险与验收

- Axile 不维护离线交易执行器，不模拟下单、撤单、成交和持仓演变。减仓失败阻断开仓、撤单后迟到成交和重启后持仓确认等交易链路由真实交易接口或独立仿真环境验收。
- Rust 直接验证交易费用未知、零值、返佣、缺失资产与成交回放。绩效刷新、图表前收与一般输入检查采用一次性验证。
- 迁移和传送验证版本、业务事实和事务一起回滚。变更迁移时另用已发布版本实际生成非空库，验证升级、降级、重复运行及失败原子性。
- 前端只保留订单和执行推送的合并顺序校验。服务端无法观察浏览器接收顺序或本地缓存覆盖。

CI 和 pre-push 运行 `python3 scripts/check_public_boundaries.py`，检查私有交易接口边界和主进程是否重新依赖 Python Web 框架。
