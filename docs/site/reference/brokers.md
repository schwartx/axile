# 交易接口与配置

Axile 公共核心内置 CTP、掘金和天勤。使用前需要安装对应依赖，确认 SDK 支持的运行平台，并选择账户模式。

## 安装交易接口依赖

以下命令在独立 Axile 仓库根目录执行：

| 交易接口 | 命令 | 说明 |
| --- | --- | --- |
| 天勤 | `uv sync --extra tqsdk` | 本指南使用的连接表单；支持实盘、快期模拟、本地模拟 |
| CTP | `uv sync --extra ctp` | 安装头文件依赖，另需按下文从官方 SDK 构建插件 |
| 掘金 | `uv sync --extra gm` | SDK 支持的平台运行；macOS 不安装 GM SDK |
| 全部 extras | `uv sync --extra all` | 仍受平台与第三方 SDK 限制 |

依赖要求见 [pyproject.toml](https://github.com/schwartx/axile/blob/next/pyproject.toml)。交易接口显示“暂不可用”时，先检查对应依赖是否已安装；反复提交连接表单无法解决依赖缺失。

## 安装官方 CTP 插件

从[上期技术 SimNow](https://www.simnow.com.cn/) 下载适合本机的 CTP API。macOS 使用 6.7.13 的交易和行情两个 Framework，解压后将**同时包含两个 Framework 的目录**传给构建工具。先安装 Xcode 命令行工具。

```bash
uv run --extra ctp python -m axile.brokers.ctp.build /path/to/macOS_API_6.7.13
```

默认安装到 `~/.axile/brokers/ctp/`。macOS 构建工具会从官方通用二进制中提取本机架构，复制并签名这两份 Framework。原始 SDK 保持不变。Linux 和 Windows 使用包含官方头文件和对应动态库的目录，Windows 还需要导入库和 MSVC 开发者命令行。

构建工具用 Python 定位 C++ 头文件并调用编译器。可用 `--output /path/to/brokers/ctp` 指定安装目录。部署时复制整个目录，保留 Framework 的符号链接，目标机器需与构建机器的平台和架构匹配。

## 安装第三方原生插件

1. 以 [axile_broker.h](https://github.com/schwartx/axile/blob/next/axile/brokers/abi/axile_broker.h) 为接口定义，导出 `axile_broker_init`。Rust 插件可以直接依赖仓库内的 `axile-broker-abi`，它在编译期用 bindgen 从同一头文件生成声明。
2. 参考 [CTP 的 broker.json](https://github.com/schwartx/axile/blob/next/axile/brokers/ctp/broker.json) 声明账户表单、市场、合约类型和实际支持的能力。Rust 根据 `descriptor.account_form.fields` 校验必填项、选项、金额和地址，应用默认值并移除隐藏字段。可在清单顶层用 `config_patterns` 为文本字段指定 Rust 正则表达式。需要匹配整个字段时使用 `^` 和 `$`。保存参数不会登录柜台。
3. 在 `~/.axile/brokers/<id>/` 下放入 `broker.json`、动态库和随附依赖。若 `descriptor.broker_type` 为 `demo`，库名在 macOS、Linux、Windows 分别为 `libaxile_demo.dylib`、`libaxile_demo.so`、`axile_demo.dll`。安装或更新后，重启主服务和使用该插件的账户进程。

每个进程首次查找交易接口时，Rust 扫描上述目录、`AXILE_BROKER_PATH` 指定的绝对路径列表和安装前缀下的 `share/axile/brokers/`。清单在进程内复用，动态库按需加载。每一项指向插件目录的**上一级**，路径之间在 Unix 用 `:`，在 Windows 用 `;`。只安装可信插件，同一标识只保留一份。账户配置只能选择标识。

### 插件与账户的约定

ABI v6 要求核心和所有原生插件按同一版 `axile_broker.h` 重新编译并一起升级。加载器会检查版本、函数表大小和各结构体的本地 `sizeof`，拒绝旧版本或布局不匹配的插件。自定义插件还需同步调整以下请求。

- 下单成功时，只有委托身份就调用一次 `AxCall.ack`，有真实委托快照就调用一次 `AxCall.receipt`。两者只能选一个。撤单仍可返回一份快照或不返回。
- `assets` 中的 `wallet[1]` 固定为 5 项，`snapshot[0][6]` 和 `liquidation[0][6]` 固定为 10 项。末项必须填写。可用资金已折算时填 `null`，真实零余额也按此处理。缺少汇率时保留 `[原币可用额, 币种]`，数值可用额填零，界面显示未折算。
- `signal_quotes` 始终通过 `AxCall.quotes` 传行情，额外返回 `{"events": {}, "depth_ids": {}}` 两张按标的索引的表。没有标的也保留两张表。缺少历史时省略对应标的，确认没有事件时传空数组。仅在请求 `include_depth_ids=true` 且行情源有原生盘口编号时填入正整数编号，行情时间独立传递。
- 声明 `metered_recent_trades=true` 的插件只用 `recent_trades` 查单品种，首笔由宿主计量。全账户走 `metered_recent_trades`，插件在发现品种后从首笔起逐次申请额度。两条路径补页都要单独计量，额度被拒时立即停止。未声明这项能力的插件沿用原查询范围。

标记价和市场逐笔成交分别调用 `AxHost.mark` 和 `AxHost.market_trade`，不再发送同名 JSON 事件。前者使用事件时间，后者使用成交时间，单位都是 Unix 毫秒。`is_maker` 为 1 表示买方是挂单方。结构体和合约字符串只在回调期间有效，异步保留时需复制。账户自身的成交回报仍调用 `AxHost.trade`。

钱包增量通过 `AxHost.wallet` 同步传递。余额和持仓分别按行数借用，可独立为空，缺席的行保持不变。变更行给出绝对值，数量为零表示清空对应方向。净仓、多仓、空仓分别用 `AX_WALLET_NET`、`AX_WALLET_LONG`、`AX_WALLET_SHORT` 表示。批次使用 Unix 毫秒交易时间及订单标志。更新插件时需按同一版头文件重编，旧版插件不兼容。

`AxOrder.identity` 和 `AxCancelRequest.identity` 共用 `AxIdentity`。字段名唯一，键值均为 UTF-8，保留空格。空指针表示缺省，非空指针配零行表示空映射。撤单仍须核对合约和委托号。CTP 的系统号仅在成交关联时去除首尾空格，撤单使用柜台原值。

常驻账户在创建插件时可声明 `supports_read_only_orders=true`。此时插件可通过 `AxHost.event` 发送 `read_only_orders`，其中 `rows` 是全账户仍在途的只读 `LiveOrder` 列表。使用独立的委托编号和明确的只读状态，不能与普通委托重号。快照不完整时保留上次的行，提供 `error` 说明原因。单品种核对也要保留其他品种的记录。只读委托不会进入执行账本、自动撤单和成交关联。

委托、成交、资金和持仓只传递业务字段。成交的已实现盈亏使用 `AxTrade.realized_pnl`，由 `has_realized_pnl` 区分零值和未知值。账户数据库升级到 0055 时回填历史盈亏，后续分析直接读取成交列。

插件可选导出 `int32_t axile_broker_trade_maker_v1(const AxTrade *)`。宿主仅在 `AxHost.trade` 或 `AxCall.trades` 同步回调内用原行指针查询，不保留指针。返回 1 表示本账户被动成交，0 表示主动成交，未知返回 -1。公开市场成交流的买方标记不能代替本账户标记。该扩展不改变 ABI v4 的结构体布局。执行详情仅在逐笔标记齐全且数量与对账一致时采用柜台结果，其他情况会标明盘口估算或省略判读。

插件只记录已取得的标量事实。Rust 用 `trace!(price, tick, valid)`，C++ 用 `AX_TRACE(request_id, count)`，Python 在模块导入时调用 `bind(__file__)` 后使用 `trace(...)`。工具从调用位置和字段自动生成站点与布局。需要展示的站点在上一行写一句 `@trace`，批量翻译单独随该模块维护。禁止传入凭据、签名、完整请求响应、用户代码或原始异常。

可选的 `axile_broker_trace_build_v1` 和 `axile_broker_trace_link_v1` 分别提供构建标识和宿主回调。异步查询保留原请求的 Context，委托和成交回报在独立作用域内绑定执行腿。诊断不可用时仍按交易 ABI 完成调用。已安装的原生插件缺少这些入口时，诊断信息标明接口内部记录缺失，仍可核对宿主收到的结果。正式发布附精简生产映射，开发者需要复查时才从对应版本生成源码映射。

- `instrument_kind` 取 `stock`、`spot`、`linear`、`futures` 或 `integer_futures`。后两种使用国内期货合约目录，组合目标传本地代码（如 `rb2705`），下单的 `instrument` 携带交易所限定代码。`uppercase_symbols` 让完整交易对按大写匹配算法配置。
- `max_parallel_symbols` 省略时串行执行，正整数限制同时执行的标的数，`null` 使用宿主的并发上限。`daily_limits` 要求按交易日核对合约和价格限制。
- 设置 `descriptor.futures_close: true` 可使用 Rust 提供的国内期货平仓预设。账户未配置 `avoid_close_today` 时沿用默认锁今品种，显式传入空数组可关闭锁今。
- 设置顶层 `reference_quotes: true` 可为已连接账户提供参考行情。手动重算默认使用参考价，试跑和调仓预览需要脚本显式传入 `allow_stale=True`。正式调仓仍按交易行情取价。
- `market_fields` 仅列出独立行情所需的账户配置字段。无需凭据时填 `[]`，省略表示不提供独立行情。
- 账户用 `subscribe` 请求执行行情，带 `valuation: true` 时更新持仓估值需要的合约。空合约列表只释放相应用途。合约同时用于执行和估值时，两个用途都结束后再退订。
- 参与率算法可用累计成交量、推送的每帧增量或 `market_trade` 逐笔成交。行情或成交流中断时分别发送 `clear_books` 或 `clear_trades`。
- 回执、推送、查询和撤单共用同一 `order_id`。交易所单号单独填 `exchange_order_id`。撤单所需的原生字段保存在 `identity`，宿主会将它交还插件。发送前必须调用 `authorize` 并确认返回值为零。获准发送后超时，只有柜台明确拒绝时才能标记拒单。

## 嵌入 Rust 账户运行时

在仓库根目录运行 `cargo build --locked --features runtime --lib`。构建时需要 libclang。宿主在 Tokio 运行时中调用 `axile_trading::start_account`，传入已初始化的数据库路径、账户 ID、访问令牌、`AccountClock` 和 `Strategy`。运行时在调用组合前校准账户快照。`Strategy.portfolio` 返回组合目标，`Strategy.algorithms` 为每次执行创建独立的算法会话，实现 `Algorithms`。账户连接、风控、限流、委托、回报、记账与回放均由 Rust 处理。

`Running.port` 提供 [AccountService](https://github.com/schwartx/axile/blob/next/axile_protocol/account.proto)，请求携带 `authorization: Bearer <令牌>`。退出时调用 `Running.stop()`，等待 `Running.worker` 完成。此构建无需 Python 解释器。

管理端的「验证连接」在独立进程中执行。原生接口由 `axile-validate` 直接加载，Python 接口由解释器启动同一套 Rust 验证逻辑。配置通过标准输入传递。验证只进行连接和只读查询，取消或超时后回收进程。

创建、复制和编辑账户共用 Rust 字段校验。原生交易接口的凭据由 Rust 按插件清单校验，算法校验只接收交易接口标识、委托模型和算法参数。Python 适配器在创建会话前通过同一个 C ABI 处理连接参数、专属排程和品种代码，不登录柜台。行情试价优先复用关联账户，未绑定账户时通过独立进程查询。原生行情查询直接运行 `axile-validate`，自定义行情函数由 Python 子进程执行。

## Python 策略和交易接口

Python 宿主启动账户时注册 `run_account_portfolio`，主服务启动时注册自定义通知入口。组合和通知使用每次请求的代码。账户按本次执行的配置加载 C ABI 算法插件，Python 协程由独立的 `axile.algorithm.python` 插件运行。`axile-core` 不加载解释器，也不查找 Python 模块。天勤和掘金通过独立的 PyO3 动态库接入。官方 wheel 把它安装到 `share/axile/brokers/python/`，源码构建步骤见[安装与启动](/guide/install)。

Rust 先按 `descriptor.broker_type` 查找交易接口。直接命中时只加载对应动态库。适配器的 `broker.json` 声明 `{"adapter":"python"}`，通过同一张函数表上的 `request(NULL, "manifest", ...)` 返回目标接口的描述。参数为 JSON null 时，适配器返回全部接口描述的数组，供 Rust 生成管理界面的能力清单。适配器在运行中的解释器内创建 Python 交易接口并调用 SDK。管理界面通过 Rust 获取原生插件清单，Python 入口点只用于 Python 插件。账户关闭时销毁实例，动态库保留到进程退出。

### Python 插件与管理端查询

天勤和掘金的 `broker.json` 与原生插件使用相同的清单结构。可参考 `axile/brokers/tq/` 和 `axile/brokers/gm/`。表单、市场、连接步骤、默认值、组合试算样例和所需模块 `required_modules` 放入清单。`config.py` 校验账户参数，`plugin.py` 绑定 SDK 工厂。旧的 `BrokerDescriptor` 等 Python 描述类已移除。

第三方包要将 `broker.json` 打入 wheel，放在 `plugin.py` 旁边。在 `pyproject.toml` 注册入口点。

```toml
[project.entry-points."axile.brokers"]
example = "example_broker.plugin:plugin"
```

在 `example_broker/plugin.py` 返回 `BrokerPlugin`。`module=__name__` 让适配器从该模块所在目录读取清单。只在创建会话时导入依赖交易 SDK 的代码。

```python
from axile.brokers import BrokerPlugin
from example_broker.config import AccountConfig


def create_broker(config):
    from example_broker.broker import ExampleBroker

    return ExampleBroker(config)


def plugin():
    return BrokerPlugin(module=__name__, account_config_model=AccountConfig, create_broker=create_broker)
```

账户配置继承 `axile.brokers.BaseAccountConfig`，交易会话基类为 `axile.brokers.Broker`。清单的 `descriptor.broker_type` 必须全局唯一。独立行情须同时提供 `market_fields` 和 `configure_market_data` 工厂。纯行情插件可省略 `create_broker`，此时不能作为交易账户保存。Python 适配器当前不支持历史成交、历史价格、收入、信号行情、信号参数和结算查询，声明这些能力会使插件注册失败。

品种代码先按 `descriptor.algorithm_scope.pattern` 使用 Rust 正则校验。国内期货按交易所和品种归一化，`uppercase_symbols: true` 将其他市场的代码转大写。只有需要自定义归一化时才提供 `algorithm_scope_key` 回调。

原生插件由 Rust 发现和管理。`axile.brokers` 仅提供 Python 插件开发接口。账户通知从 `context.get("broker", {})` 读取接口名称、市场、币种和单位。Python 插件不能覆盖同名原生接口。

## 账户连接模式

天勤三种模式共用天勤账号与密码。实盘模式另外填写期货公司和交易账户凭据；本地模拟另外填写初始资金。

本地模拟状态保存在当前 Worker 中，日盘或夜盘 Worker 重建后会重置。实盘或模拟由账户连接模式决定，运行环境 `environment=local` 只影响日志，不会把账户改成模拟账户。

## 连接与记录核对

账户概览的连接开关用于连接或断开账户，旁边的详情入口显示进度、核对结果和失败原因。修改连接设置后，重新确认账户状态。连接就绪后再查询资产、计算目标或执行交易。

打开页面不会登录账户。执行结束或暂停自动执行后，已有连接仍保留；主动断开后需要显式重新连接，重连不会解除暂停或触发调仓。断线期间的历史成功状态不能证明当前在线，先核对连接详情和最新观测时间。

CTP 和天勤的近期委托、成交查询覆盖柜台当前交易日，并合并本次连接的观测记录；掘金使用当前可查询记录。具体范围以弹窗中的“记录范围说明”为准。各交易接口提供的开平仓、交易日、费用等字段不同，缺少字段时不补算。

主动核对最近委托、成交或在途委托后，服务端会联动查询并保存资产持仓，账户概览及持仓目标对照随之刷新；重新打开页面也使用已保存的新快照。普通轮询、分页不额外查询交易接口持仓。执行中无法补查、查询失败或仍在等待时，记录和持仓结果分别报告，旧持仓保留并提示待核对。

关闭弹窗后，已开始的核对仍在后台继续；执行中的账户会等执行结束后补查。页面按本次任务的最终结果确认成功，并等待概览读到对应资产快照后清除提示，其他查询写入的新快照不会代替本次核对结果。服务重启或任务结果已失效时，需要重新核对。

操作步骤见[第一个组合](/guide/first-portfolio)和[委托与成交](/guide/activity)。

CTP 和天勤账户直接读写同一份 SQLite 合约资料。查不到时，账户只向自己的柜台补查。天勤下载的资料不会覆盖已有的 CTP 资料。管理页面直接查库，手动下载使用指定的已连接账户。

行情订阅保留报价所需的字段，持仓保留乘数，交易计划保存完整合约。删除库里的资料后，新查询会重新取数，已有订阅和计划仍使用准备时的数据。CTP 生成交易计划时会补查当日的报单限制。发单前再次检查合约有效期、CTP 交易日和手数限制，检查不通过就停止发单。

成交按对应委托或持仓的乘数记账。外部首次开仓时如果拿不到乘数，账户会暂停新单和实时估值，等持仓核对后恢复。国内期货模拟账户读取本地品种规则，可手填或从已连接的期货账户下载。

## 调仓收尾规则

各交易接口继续按先减后增执行，品种并发方式不变。减仓结束后的账户查询同时用于阶段到位判断和下一阶段目标重算；新一阶段执行后再查询账户，统一生成最终持仓与到位结论。

仅由旧持仓观测产生的“目标未完成”可以根据收尾快照纠正；实际报单、撤单和账户控制错误继续保留。账户查询失败时保留已有执行证据，继续阻断后续开仓。休市跳过规则不变，历史记录不自动改写。

掘金的撤单拒绝等非成交回报不会记为成交；实时回调和历史查询使用相同的成交转换规则。

## 高级设置

![系统高级设置中的数据库和用户算法目录](../assets/screenshots/08-reference/03-advanced-settings.png)

| 设置 | 含义 |
| --- | --- |
| 数据库 | 主服务使用 SQLite；默认位于运行目录 |
| 运行环境 | 区分本地开发、预发布与生产 |
| 运行记录 | Trace 默认使用数据库旁的私有目录，可通过 `AXILE_TRACE_DIR` 指定绝对路径 |
| 用户算法目录 | 启动时扫描并注册自定义算法的目录 |

主服务读取配置文件和代码默认值，不从 `.env` 读取业务配置。`AXILE_CONFIG_TOML` 用来指定配置文件路径，不能逐项覆盖配置。

保存需要重新读取的配置后，要重启服务。直接用 CLI 启动的，再执行一次启动命令；托管运行的，由外部 supervisor 重启。

## 调仓信号

本地模拟柜台为独立 Rust 插件，安装在 `share/axile/brokers/rebalance_signal/`。Rust 核心通过同一份 C ABI 加载它。柜台使用当前账户的快照恢复持仓、成本和结算进度，发出成交回报前先保存资产。选择自定义 Python 行情、Python 策略或天勤、掘金等 Python 行情源时，才需要对应的 Python 入口。

从「新建账户」选择「调仓信号」，选择市场与组合，设置模拟资产、行情来源和执行时间。每次调仓都在本地模拟成交和结算，委托不会发送至真实柜台。定时执行可单独设置。

- A 股模拟账户共享「高级设置 → 证券基础资料」中的静态资料。用掘金行情账户下载，或在使用掘金行情时按需补齐。证券代码、名称、类别、板块、最小价位和交易制度用于展示和模拟调仓，不保存每日行情。使用 Tushare 或自定义行情时需预先准备资料。
- 国内期货使用 CTP 行情时，请直接填写行情前置地址。
- 支持合约档位的市场可手填模拟参数，或在「合约参数」选择已连接的真实账户，全量读取正在交易的合约的杠杆、保证金模式和档位。已有参数时默认「补齐缺失」，保留同名合约和持仓模式。「更新全部」会覆盖成功读取的同名合约并采用来源账户的持仓模式。新合约跟随模拟账户默认手续费。现有单独费率默认保留，更新全部时可勾选「改用默认手续费」。预览后应用到草稿并保存。其他合约可使用默认值和 `*` 档位。
- 调仓和结算使用本地参数，真实账户的参数变化需主动重新导入。市场行情和公开交易规则仍需独立获取。
- 行情来源可以选掘金、Tushare、CTP、天勤或自定义函数。掘金填写 Token，远程连接时另填服务地址。Tushare 填写 Token 与 API URL，使用 HTTP 协议查询 A 股和 ETF 实时报价。最新价和盘口以来源实际返回的字段为准。
- 自定义行情仅接受 `async def subscribe(symbols, on_quote)`，保持订阅并逐条调用 `on_quote(quote)`。`PriceData` 从 `axile` 导入。组合取价复用有效推送，缺少时临时订阅获取首份行情。`context.get_price()` 读取最新成交价，`context.get_quote()` 取得统一行情快照。
- 组合可以返回权重目标或数量目标 `{"mode": "quantity", "targets": {...}}`。CTP 独立行情的权重目标需要 SQLite 中已保存的合约乘数。启用定时执行前，可在组合编辑页选此账户试跑，检查能否换算手数。缺少乘数时，可通过已连接的期货账户按品种下载合约资料，或改用数量目标。
- 在「调仓记录」查看目标、实际模拟成交、费用和失败原因。原有信号记录仍可查询。在「模拟绩效」查看绩效与成交分析。
