# Axile 执行算法与常驻插件 SDK v1

公共协议见 [axile_plugin.h](include/axile_plugin.h)。账户执行引擎和 sim 使用同一加载器、请求协议和插件二进制。Rust SDK 依赖底层 ABI 声明、futures-util 和 serde_json，官方 [SINGLE-MAKER](../plugins/single-maker) 和 [TWAP](../plugins/twap) 也按第三方插件方式构建。

## Python 算法插件

账户和 sim 都先选定插件，再由同一个 Rust Driver 处理请求、撤回和成交回报。内置 [Python Adapter](../plugins/python) 通过 `axile_plugin_init` 加载，安装在 `axile/shared/_native/adapters/python/`。宿主单独指定这个目录，用户算法目录不能覆盖适配器。加载失败会阻止执行。

Python 作者继续注册异步函数并使用 AlgorithmContext。每个执行实例有一个 asyncio 线程，同步属性读取只等待本实例的 ABI 响应。异步等待按 request_id 匹配 Future，取消协程时撤回对应请求。账户模式通过 wake 通知宿主处理待发动作。sim 在同一批回报引发的协程处理完毕后推进虚拟时钟。两种模式都由宿主回调提交交易动作。

同一轮重规划时，Python 的 ctx.memory 通过 AX_MEMORY 保存可序列化状态。账户模式下 ctx.runtime 继续提供既有的只读 StrategyAccount 视图。Python 插件依赖宿主已初始化的 CPython 和 Axile 包，PyO3 类型注册后动态库会留在进程内，升级需重启进程。

## 选择实现

SINGLE-MAKER 和 TWAP 只随包提供原生实现。旧配置显式指定 python 时请删除 implementation。

| method | implementation | 宿主行为 |
|---|---|---|
| SINGLE-MAKER | 省略、native 或 axile.single-maker.native | 加载 wheel 内的 Rust 动态库 |
| TWAP | 省略、native 或 axile.twap.native | 加载 wheel 内的 Rust 动态库 |
| Python 算法 | 省略或 python | 通过同一 Python Adapter 执行 |
| 外部原生算法 | 完整插件 ID | 核对 method 和 ID 后加载 |
| 其他算法 | native | 只在该 method 有唯一原生实现时加载 |

```json
{"method":"SINGLE-MAKER","params":{"price_strategy":"PASSIVE"}}
```

账户默认、清仓、时段和按品种选择均在实现选择之前完成。原生实例的执行结果在 memory.plugin 中保存 id、version、abi 和 implementation。清单损坏、版本不符、缺失库或导出时阻止执行。禁止运行中接管原先的委托。替换二进制或设置清单 enabled 为 false 后重启账户进程。停用默认插件前应显式切换所有相关配置。

## 编译、安装和发现

Rust 宿主和插件与 Broker 一样，构建时通过 bindgen 从公共 C 头文件生成绑定。修改协议只需维护头文件。源码构建需要 libclang，运行时无需加载 libclang。

源码构建使用 Axile 锁文件和工作树外的目标目录。运行 `python scripts/build_native_analysis.py` 会构建并暂存 Python 扩展与官方插件。独立构建插件使用以下命令。

```sh
export CARGO_TARGET_DIR="$(mktemp -d)"
cargo build --locked --profile plugin -p axile-single-maker -p axile-twap -p axile-algorithm-python
```

发布 wheel 包含官方插件、清单、参数 Schema 和 axile/sdk/include/axile_plugin.h。最终用户无需安装 Rust。自行编译 C 示例只需头文件和 C11 编译器。以下命令从 Axile 仓库根目录运行。

```sh
dest="$PWD/user_algorithms/passive"
mkdir -p "$dest"
cp sdk/examples/minimal-c/*.json "$dest/"
cc -std=c11 -fPIC -shared -Isdk/include sdk/examples/minimal-c/passive.c -o "$dest/libpassive.so"
export AXILE_ALGORITHM_DIRECTORIES="$PWD/user_algorithms"
```

macOS 使用 libpassive.dylib，Windows 使用 passive.dll。宿主从本机平台推导前后缀。算法和参数示例为 `{"method":"PASSIVE-C","implementation":"example.passive","params":{}}`。sim 的外部目录通过 SIM_ALGORITHM_DIR 指定，现金模拟只接受限价单。目录的每个直接子目录可有一个 plugin.json，已有 Python 单文件发现保持不变。

```python
from axile.algorithms.algorithm_loading import load_configured_algorithm_directories, list_native_plugins

load_configured_algorithm_directories()
for plugin in list_native_plugins():
    print(plugin["method"], plugin["id"], plugin["version"])
```

读取原生清单不会加载动态库。账户和 sim 的算法目录按 method 聚合，implementations 中每个实现提供自己的参数定义。选择外部插件请保存它的完整 ID。用 [示例清单](examples/minimal-c/plugin.json) 声明唯一 id、版本、业务 method、language、library 文件基名、entry、闭区间 abi_min 和 abi_max、required 能力以及同目录 schema 文件。可选 brokers、models 是交易接口和委托参数模型的允许列表，空列表表示不限。原生任务入口只接受 kind=algorithm 和 lifecycle=task。策略常驻订阅和恢复由账户调度器另行提供。

required 可以声明 quote、depth、quote_stream、market_trade、volume、order、trade、position、limit、market、retain、cancel、replace、timer、concurrent、memory 和 trace。optional 记录可选能力。宿主拒绝未知必需能力。现金 sim 缺少市价单和市场逐笔成交，缺量数据也不能运行依赖 volume 的算法。账户需要逐笔成交时，宿主在创建实例前请求柜台订阅。下单仍由原有 Driver 和交易接口逐笔校验。

Schema 使用 JSON Schema 的对象子集。支持 properties、required、additionalProperties=false、default、boolean、string、integer、number、array/items、enum、minimum、maximum。其他业务约束由 validate 检查。失败时向 error 缓冲区写入含 NUL 在内不超过 capacity 字节的 UTF-8 诊断。宿主在创建实例前先补齐默认值、检查字段并调用 validate。官方参数表与 Python SingleMakerParams 和 TwapParams 对应。修改参数时须同时同步 params.schema.json 和 Rust 解析器。

## 插件计时

| 时间 | 调仓算法异步等待 | 常驻插件注册回调 |
|---|---|---|
| Unix 微秒 | `until_us(due_us)` | `set_timer(key, due_us, expires_us)` |
| 相对时间 | `sleep(seconds)` | `after_timer(key, after_us, expires_us)` |
| 合约交易分钟 | `sleep_trading(minutes)` | `trading_timer(key, minutes, cutoff_us)` |

Python 和 Rust 使用同名接口。算法原有 `until(deadline)` 仍接收单调秒，执行超时和取消照常生效。常驻插件按事件时间起算，断线和重启不会重置等待时长。交易分钟跳过休市，常驻交易计时触及当日上限时仅收到过期通知。独立回放从虚拟交易所时钟取时，可通过配置 `market_schedule` 指定 `cn_stock`、`cn_futures`，未指定时沿用连续交易。

## 常驻算法和事件策略

组合增强按合约绑定插件。独立策略每账户创建一个实例，创建时合约名为空字符串。配置、底仓、安全边界和故障恢复见[账户常驻运行时](../docs/architecture/resident-runtime.md)。外部目录仍由 `AXILE_ALGORITHM_DIRECTORIES` 指定。将下列 `plugin.json`、入口文件和参数 Schema 放在同一子目录。无参数时 `params.schema.json` 可写为 `{"type":"object","properties":{},"additionalProperties":false}`。

```json
{
  "id":"example.signal", "version":"1.0.0", "kind":"strategy", "lifecycle":"resident",
  "language":"python", "library":"plugin.py", "entry":"create",
  "abi_min":1, "abi_max":1, "models":["offset","position_side","directional"],
  "required":["quote","position","order","trade","direct","limit","cancel","checkpoint"],
  "schema":"params.schema.json"
}
```

独立策略使用 `kind=strategy`，组合增强使用 `kind=algorithm`。两者都使用 `lifecycle=resident`，不要求 method。仅增强算法可声明 `target`。可额外声明 `depth`、`market`、`timer`、`trace` 和 `conditional`。能力声明用于筛选兼容性，交易仍须逐笔授权。

Python 入口返回带有 `on_event(event, api)` 的对象，回调可同步或异步。以下账户策略订阅两个合约并核对上次委托，不产生交易。

```python
def create(symbol, params, rules):
    return Plugin()


class Plugin:
    def on_event(self, event, api):
        if event["kind"] == "reconciled":
            api.subscribe(["c2701", "m2701"])
            saved = event["data"]["checkpoint"] or {}
            if "intent" in saved:
                api.intent(saved["intent"])
        elif event["kind"] == "receipt":
            api.trace(str(event["data"]["result"]))
```

Rust 实现 [Resident](rust/src/resident.rs) 并调用 `axile_plugin_sdk::export_resident!(MyPlugin)`。原生清单的 `language` 填实现语言，`library` 填去掉平台前后缀的库名，入口为 `axile_plugin_init`。C ABI 使用 `AX_RESIDENT`，宿主以 `request_id=0` 投递 JSON。插件在回调内用同一操作码调用 `host->submit`，每个请求给出非零编号和一个 JSON 命令。无需轮询、唤醒或提交 `AX_FINISH`。回调返回后令牌失效。

### 账户级订阅与交易

独立策略可以空订阅启动，重建插件后自行恢复订阅。所有合约共用一个串行事件流、检查点和计时器命名空间。跨合约请求各自校验和成交，宿主不保证多腿原子成交。

- `subscribe(symbols)` 和 `unsubscribe(symbols)` 增减本插件订阅。原生命令如 `{"command":"subscribe","symbols":["c2701","m2701"]}`。回执中的 `subscriptions` 表示期望集合，实际可交易须等新鲜推送。订阅错误见账户运行状态。
- `api.quote("c2701")` 读取当前有效推送，`api.assets()` 读取账户资金和持仓。原生命令为 `quote`（带 `symbol`）和 `assets`。账户策略的 `snapshot()` 和 `reconciled` 使用按合约索引的 `positions` 和全账户未结单。增强仍读取 `position`。
- 行情、成交、委托、持仓变化和行情超时事件带实际 `symbol`。交易命令默认使用事件合约。跨合约或没有事件合约时，报撤单、保护、按单查询和交易分钟计时需显式指定合约，例如 `api.buy_open(1, 2300, intent="pair-42-a", symbol="c2701")`。C ABI 在命令 JSON 中加入 `symbol`，Rust 可调用 `send_for`。业务编号应在整个插件内唯一。
- 保护接管期间继续接收事件，受限合约的交易申请会被拒绝。其他合约仍可按各自行情和权限交易。组合增强不能改订阅或跨合约交易。

### 事件与请求

事件含 `kind`、`data`、`symbol`、`owner`、`sequence`、`time_us`、`base`。独立策略的 `base` 为空。增强算法可读取 `base.version`、`target`、`long`、`short` 和可选的 `sides`。时间取自宿主，微秒为单位，条件单中带 `_ms` 的字段用毫秒。

- 首次及重连后交付 `reconciled`，包含 `day`、`position`、`orders`、`checkpoint`、`processed` 和 `timers`。持仓依次为净仓、多仓、空仓、可平多和可平空。核对事件只用于恢复，等待新行情再发单。
- `quote` 包含 `last_price`、`bids` 和 `asks` 等账户行情字段。其他事件包括 `order`、`fill`、`position`、`timer`、`target`、`outcome`、`connection`、`stale`、`paused` 和 `resumed`。
- 交易与查询返回请求编号，稍后的 `receipt.data` 包含 `request_id` 和 `result`。成功时读取 `ok` 和 `value`，失败时读取 `code`、`message` 和已受理子单 `accepted`。回执继承请求的交易授权和截止时间。原授权已失效的回执仍可用于核单，不能据此继续报撤单。受理与成交分别处理。不要在当前回调里等回执。
- Python [TradingApi](../axile/algorithms/resident.py) 的 `api.buy_open(1, price, intent=key)` 对应 `{"command":"submit","side":"buy_open","quantity":1,"price":2300,"intent":"signal-42"}`。支持 `buy_open`、`sell_open`、`buy_close`、`sell_close`。支持市价的柜台允许价格为空。业务编号在同一实例内唯一，重启仍有效。用 `cancel(order_id)` 撤单。
- `snapshot()` 获取核清的持仓和本实例未结单，`order(order_id)` 读取当前账本的委托和成交，`intent(key)` 查询持久化的子单和成交汇总。原生请求分别为 `snapshot`、`order` 和 `intent`。Rust 的 `TradingApi::send` 也接受相同的 JSON 命令。
- 开仓可附 `protection`，已有仓位可用 `api.protect_position(long=True, quantity=2, average=10.0, plan=plan)`。规则沿用条件单 Plan。用 `conditional_detail(group_id)` 查询或 `cancel_protection(group_id)` 撤回本实例尚可取消的保护。保护组由账户独立监控。
- 带保护的开仓拆成多笔时，组编号最多 100 字节，退出规则省略 `quantity`，每组只保护对应子单的实际成交。例如 `protect` 拆成两笔后，组编号分别为 `protect-1` 和 `protect-2`。从成功回执的 `result.value.orders` 或失败回执的 `result.accepted` 读取已受理的子单和 `group_id`。若首笔触发保护，后续子单可能被拦截。先用 `intent(key)` 核对原请求，避免重复报单。
- `set_timer(key, due_us, expires_us)` 使用 Unix 微秒，`after_timer(key, after_us, expires_us)` 相对本次事件等待指定微秒，`trading_timer(key, minutes, cutoff_us)` 按交易分钟计时。键以 `__axile_` 开头时由宿主保留。`cancel_timer`、`checkpoint(payload)`、`trace(message)` 和设置计时器一样不产生回执。插件可实现 `on_stop()` 释放资源。

## 单轮任务事件协议

1. 宿主用 ABI 版本及结构容量初始化函数表，调用 axile_plugin_init 并核对全部必需函数、ID、版本。ABI v1 字段只允许在尾部追加。插件只能写入宿主声明的容量。每个库可以有多个实例。
2. create 接收 UTF-8 参数 JSON、合约名和交易规则 JSON。首次 on_event 收到 AX_START，request_id 为零，包含买卖方向、开平、初始数量、目标、最小价位和宿主单调起点。
3. 每次 on_event 可多次调用 host->submit 或 host->withdraw。回调成功退出后宿主才执行动作，立即完成的结果也排队交付。未取得非零唤醒编号时，返回前须提交 AX_FINISH 或至少保留一个未交付结果的请求。
4. AX_QUOTE 返回买一、卖一、最新价和有效标志。报单关联原始决策帧。AX_PROGRESS 返回已成交、在途、剩余、可用量和持仓确认状态。position 数组依次为净仓、多仓、空仓、可平多、可平空，confirmed 为零时不可依赖这些数值。AX_ORDER 查询当前执行腿的逻辑委托。AX_TRADE 等待下一笔已核销成交。AX_WAIT_ORDER 可用 or_quote 同时观察新行情，status 包括 filled、cancelled、rejected、quote、timeout。AX_TIMER 和 AX_WAIT_QUOTE 使用同一宿主时钟。
5. AX_LIMIT、AX_MARKET 和 AX_REPLACE 以 has_quantity=0 且 quantity=0 表示使用可用余量。显式数量必须为正，零数量请求返回 AX_INVALID。首次提交可设 retain 保留挂单。先 AX_PREPARE_REPLACE，等待 cancelled 后重新读取行情，再用原句柄 AX_REPLACE。撤中成交、额度递延、成交归属、最小数量和发送授权由账户引擎处理。插件不得自行补算可报余额。deadline 使用绝对单调秒数，零代表时钟原点。等待或下单可用 no_deadline=1 且 deadline=0 省略请求截止时间，仍受任务截止时间及停机控制。Rust 直接传 None。
6. AX_TRACE 记录非敏感消息。AX_FINISH 正常结束，失败时填写 code、message、blocked。设置 has_retry_after=1 时用 retry_after 指定非负重试秒数。若必须中止整轮执行并恢复账户会话，on_event 返回 AX_RECOVERY。异步失败由宿主在事件中携带同类字段及 retry_after，负值表示没有重试建议。请求本身的负返回码表示无效输入、过期令牌、不支持能力或回调失败。扩展通过 extension 按编号和版本请求，v1 遇到未提供的能力返回 AX_UNSUPPORTED。
7. 强制停止时宿主撤销挂起等待、失效令牌、调用 stop 并最终 destroy。主动完成后直接 destroy。交易侧清理与核销继续由宿主承担。库在全部实例销毁前保持加载。

## 并发和取消

清单 required 声明 concurrent，使用前核对宿主函数表、请求和事件的 size。C 示例见 [passive.c](examples/minimal-c/passive.c)，Rust 示例见 [concurrent.rs](rust/examples/concurrent.rs)。

- 仅在 AX_START 回调中调用 `host->waker(token)` 取得唤醒编号。返回零表示宿主要求同步调度，sim 使用这种模式。取得非零编号后允许暂时没有挂起请求。后台线程只能调用 `wake(id)`，宿主可合并多次唤醒并串行交付 AX_WAKE（request_id=0）。该编号不能提交请求，停止后唤醒返回 AX_STALE。销毁前须结束后台工作。
- 事件的 more 非零说明本批还有待交付的结果。插件可以先收齐同批结果再唤醒协程。
- token 仅在当前线程的本次回调中有效。submit 的 request_id 由插件分配，必须非零且不能与未完成请求重复。事件回显 request_id 和 op。Driver 的内部票据由宿主维护。每实例最多 4096 个未完成请求，每轮连续同步动作上限 4096。
- 按提交顺序向同一个 Driver 登记操作。各等待有独立截止时间，同一笔成交只交付给一个 AX_TRADE 等待者。AX_WAIT_QUOTE 成功时附带最新盘口。宿主按 Driver 完成顺序交付，单实例回调始终串行。
- withdraw(token, request_id) 抑制尚未交付的结果，包括同批已就绪的结果。同次回调内提交后又撤回的动作不会进入 Driver。已交付或已撤回的编号返回 AX_STALE。撤回订单等待保留原挂单，撤销挂单需要 AX_CANCEL。撤回报单请求时，未发送部分丢弃，已进入柜台的部分由 Driver 等待回执并按归属收回。
- Rust SDK 提供 join!、try_join! 和 select_biased!。使用 FutureExt::fuse() 组合等待，丢弃未完成的请求 Future 自动触发撤回。next_quote、next_trade、until 接受宿主绝对单调秒数，sleep 接受相对秒数。行情和成交等待超时返回 Ok(None)。

```rust
use axile_plugin_sdk::try_join;

let deadline = ctx.now() + 5.;
let (first, second) = try_join!(
    ctx.wait(order_a, deadline, false),
    ctx.wait(order_b, deadline, false)
)?;
```

## 决策行情的生命周期

每个成功交付的 AX_QUOTE 或 AX_WAIT_QUOTE 行情事件给插件一份引用。非零 quote_id 只在当前实例有效。宿主持有的快照不会因后续读取次数而淘汰。**持有引用不会延长报价有效期**，发送时仍按原始决策帧检查时效和交易权限。

C 插件可在回调内使用当前 token 同步调用以下函数。它们不会产生事件。

- `host->quote_retain(token, id)` 为另一个持有者增加一份引用。单纯复制编号不会增加引用。
- `host->quote_release(token, id)` 归还一份引用。最后一次释放后，继续引用该编号、重复释放或跨实例使用均返回 AX_STALE。
- AX_LIMIT、AX_MARKET、AX_REPLACE 在 submit 成功返回时已独立保存决策帧，可在同一回调释放插件的引用。quote_id 为零时按提交时的最新行情处理。未交付就撤回的响应无需插件释放。实例退出时宿主回收余下引用。

Python 用 ContextVar 保存并消费当前协程的决策行情。Rust 把对应快照作为 Quote 显式传给 submit_at 或 replace_at，传 None 则读取最新行情。quote、snapshot、next_quote 和 next_frame 都会自动管理行情引用。snapshot 和 next_frame 的深度数据通过 `q.data()` 读取。底层调用使用 exchange 和 Response::into_quote，单独复制 Event 不会保留引用。

```rust
let q = ctx.quote().await?;
let price = q.bid;
let deadline = ctx.now() + 5.;
let (a, b) = axile_plugin_sdk::try_join!(
    ctx.submit_at(Some(q.clone()), Some(price), Some(1.), false, deadline),
    ctx.submit_at(Some(q), Some(price), Some(1.), false, deadline),
)?;
```

克隆的 Quote 共享同一份宿主引用。最后一份 Quote 被消费、离开作用域或随 Future 取消时，SDK 把释放操作排到本轮提交之后，使用当前回调的令牌执行。无需手动释放。长期保存快照会占用内存，使用完应及时丢弃。

## 可变长度数据

submit 的最后一个参数为 AxileBytes。不传数据使用 (AxileBytes){0}。on_event 的最后一个参数是本次调用借用的 UTF-8 JSON，空跨度表示无附加数据。Rust 的 exchange 返回 Response，固定字段见 event，JSON 见 data。

| 操作 | Rust 接口 | 结果与约束 |
|---|---|---|
| AX_START | identity | 插件标识、版本、ABI 与声明能力。账户模式还提供 leg 和 stock_session |
| AX_CLOCK | exchange | 读取事件的 now，单位为宿主单调秒 |
| AX_DIRECT | exchange | 自主执行腿传入 `{"side":"BUY_OPEN"}`，方向可选 BUY_OPEN、SELL_OPEN、BUY_CLOSE、SELL_CLOSE。必须给定数量。market 为 0 时指定限价 |
| AX_PROTECTED | exchange | 开仓主单附带 `{"plan":保护组对象}`，沿用委托数量、价格、行情引用和截止时间。保护组写入成功后才允许发送主单 |
| AX_PROTECT_POSITION | exchange | 传入 `{"request":[long,quantity,average,保护组对象]}`，为本合约已有持仓分配保护数量 |
| AX_CANCEL_PROTECTION、AX_CONDITIONAL_DETAIL | exchange | 传入 `{"id":"保护组编号"}`。撤销仅限当前执行来源。查询返回账户内保护组或审计记录 |
| AX_EXERCISE | exchange | 插件导出 axile_algorithm_features 并返回 1 时使用 Driver 的行权模式。请求附带 `{"request":[action,quantity,check_value,interval]}` |
| AX_QUOTE、AX_WAIT_QUOTE | snapshot、next_frame | timestamp 为毫秒。volume_known 和 volume_is_cumulative 说明成交量口径。details=1 返回含 bids、asks 的行情对象，每档为价格、数量对 |
| AX_STREAM_OPEN、AX_STREAM_CLOSE | open_stream、close_stream | 非零 stream 逐帧读取，独立排队。关闭前先撤回该流的等待。零表示合并为最新行情 |
| AX_MARKET_TRADE、AX_VOLUME | next_market_trade、market_volume | 逐笔市场成交与累计观测量。多个等待者争用一笔时，收到 retry 的等待者按原截止时间重试 |
| AX_ORDERS、AX_ORDER | orders、order_snapshot | 本腿逻辑句柄数组。按句柄查询且 details=1 时返回实际委托 ID 数组 |
| AX_TRADE、AX_TRADES | next_fill、trades | 逐笔消费成交对象，或只读查询成交数组。查询 handle=0 表示本腿全部。含 trade_id、order_id、trade_price、trade_volume 等账本字段 |
| AX_MEMORY、AX_TRACE | memory、set_memory、trace_fields | 输入为最多 1 MiB 的 JSON 对象，plugin 键由宿主保留。空输入读状态，非空输入覆盖状态。Trace 消息另填 message |

## 所有权与信任边界

入参指针只在当前调用期间有效，字节跨度以 len 为准。事件和请求的固定文本字段为 NUL 结尾 UTF-8。宿主同步复制请求。函数表中的 id、version 必须由动态库持有至卸载。实例由插件分配并由其 destroy 释放。每个实例串行、不可重入，调用线程可以改变。不同实例可并发。只有 wake 函数和唤醒编号可跨回调、跨线程使用。不得保存其他宿主指针、在回调内阻塞休眠或让异常跨 ABI。插件不得包含凭据或记录账户敏感信息。

只安装受信任的本机代码。进程内动态库具有进程权限，错误的指针、死循环、abort 或未捕获的异常可破坏整个账户进程。令牌和订单归属校验只保护正常接口调用。SDK 使用 unwind 构建并捕获 Rust panic；自行构建的 panic=abort 产物无法恢复。

Rust 开发者实现 axile_plugin_sdk::Algorithm 并调用 export_plugin!。SDK 按请求唤醒对应 Future，并在交还宿主前处理组合器的同步唤醒。只等待 Context 提供的操作，禁止依赖自行唤醒的异步运行时。所有 Future 和内存分配都留在插件内部。
