# Axile 原生执行算法 SDK v1

公共协议见 [axile_plugin.h](include/axile_plugin.h)。账户执行引擎和 sim 使用同一加载器、请求协议和插件二进制。Rust SDK 依赖底层 ABI 声明和 futures-util，官方 [SINGLE-MAKER](../plugins/single-maker) 也按第三方插件方式构建。

## 使用和回退

现有配置无需迁移。默认和显式选择方式如下。

| method | implementation | 宿主行为 |
|---|---|---|
| SINGLE-MAKER | 省略、native 或 axile.single-maker.native | 加载 wheel 内的 Rust 动态库 |
| SINGLE-MAKER | python | 执行原有 Python 协程 |
| TWAP 等已有算法 | 省略或 python | 继续使用 Python |
| 外部原生算法 | 完整插件 ID | 核对 method 和 ID 后加载 |
| 其他算法 | native | 只在该 method 有唯一原生实现时加载 |

```json
{"method":"SINGLE-MAKER","implementation":"python","params":{"price_strategy":"PASSIVE"}}
```

账户默认、清仓、时段和按品种选择均在实现选择之前完成。原生实例的执行结果在 memory.plugin 中保存 id、version、abi 和 implementation。清单损坏、版本不符、缺失库或导出时阻止执行。要回退，请先停止执行、核对在途委托，再显式选择 python。禁止运行中接管原先的委托。替换二进制或设置清单 enabled 为 false 后重启账户进程。停用默认插件前应显式切换所有相关配置。

## 编译、安装和发现

Rust 宿主和插件与 Broker 一样，构建时通过 bindgen 从公共 C 头文件生成绑定。修改协议只需维护头文件。源码构建需要 libclang，运行时无需加载 libclang。

源码构建使用 Axile 锁文件和工作树外的目标目录。运行 `python scripts/build_native_analysis.py` 会构建并暂存 Python 扩展与官方插件。独立构建插件使用以下命令。

```sh
export CARGO_TARGET_DIR="$(mktemp -d)"
cargo build --locked --profile plugin -p axile-single-maker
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

读取原生清单不会加载动态库。用 [示例清单](examples/minimal-c/plugin.json) 声明唯一 id、版本、业务 method、language、library 文件基名、entry、闭区间 abi_min 和 abi_max、required 能力以及同目录 schema 文件。可选 brokers、models 是交易接口和委托参数模型的允许列表，空列表表示不限。原生任务入口只接受 kind=algorithm 和 lifecycle=task。策略常驻订阅和恢复由账户调度器另行提供。

Schema 使用 JSON Schema 的对象子集。支持 properties、required、additionalProperties=false、default、boolean、string、integer、number、array/items、enum、minimum、maximum。其他业务约束由 validate 检查。宿主在创建实例前先补齐默认值、检查字段并调用 validate。官方参数表取自 Python SingleMakerParams。修改参数时须同时同步 params.schema.json 和 Rust 解析器。

## 事件协议

1. 宿主用 ABI 版本及结构容量初始化函数表，调用 axile_plugin_init 并核对全部必需函数、ID、版本。ABI v1 字段只允许在尾部追加。插件只能写入宿主声明的容量。每个库可以有多个实例。
2. create 接收 UTF-8 参数 JSON、合约名和交易规则 JSON。首次 on_event 收到 AX_START，ticket 为零，包含买卖方向、开平、初始数量、目标、最小价位和宿主单调起点。
3. 每次 on_event 可多次调用 host->submit 或 host->withdraw。回调成功退出后宿主才执行动作，立即完成的结果也排队交付。返回时必须明确 AX_FINISH 或至少保留一个未交付结果的请求。旧插件可继续使用 host->request，每次只提交一个动作，事件 ticket 回显当次 token。
4. AX_QUOTE 返回买一、卖一、最新价和有效标志。报单关联原始决策帧。AX_PROGRESS 返回已成交、在途、剩余、可用量和持仓确认状态。position 数组依次为净仓、多仓、空仓、可平多、可平空，confirmed 为零时不可依赖这些数值。AX_ORDER 查询当前执行腿的逻辑委托。AX_TRADE 等待下一笔已核销成交。AX_WAIT_ORDER 可用 or_quote 同时观察新行情，status 包括 filled、cancelled、rejected、quote、timeout。AX_TIMER 和 AX_WAIT_QUOTE 使用同一宿主时钟。
5. AX_LIMIT、AX_MARKET 和 AX_REPLACE 数量为零时由宿主按可用余量定量。先 AX_PREPARE_REPLACE，等待 cancelled 后重新读取行情，再用原句柄 AX_REPLACE。撤中成交、额度递延、成交归属、最小数量和发送授权由账户引擎处理。插件不得自行补算可报余额。deadline 使用绝对单调秒数，零不是无限等待。
6. AX_TRACE 记录非敏感消息。AX_FINISH 正常结束，失败时填写 code、message、blocked。异步失败由宿主在事件中携带同类字段及 retry_after，负值表示没有重试建议。请求本身的负返回码表示无效输入、过期令牌、不支持能力或回调失败。扩展通过 extension 按编号和版本请求，v1 遇到未提供的能力返回 AX_UNSUPPORTED。
7. 强制停止时宿主撤销挂起等待、失效令牌、调用 stop 并最终 destroy。主动完成后直接 destroy。交易侧清理与核销继续由宿主承担。库在全部实例销毁前保持加载。

## 并发和取消

清单 required 声明 concurrent，使用前核对宿主函数表、请求和事件的 size。C 示例见 [passive.c](examples/minimal-c/passive.c)，Rust 示例见 [concurrent.rs](rust/examples/concurrent.rs)。

- token 仅在当前线程的本次回调中有效。submit 的 request_id 由插件分配，必须非零且不能与未完成请求重复。事件回显 request_id 和 op。Driver 的内部票据由宿主维护。每实例最多 4096 个未完成请求，每轮连续同步动作上限 4096。
- 按提交顺序向同一个 Driver 登记操作。各等待有独立截止时间，同一笔成交只交付给一个 AX_TRADE 等待者。AX_WAIT_QUOTE 成功时附带最新盘口。宿主按 Driver 完成顺序交付，单实例回调始终串行。
- withdraw(token, request_id) 抑制尚未交付的结果，包括同批已就绪的结果。同次回调内提交后又撤回的动作不会进入 Driver。已交付或已撤回的编号返回 AX_STALE。撤回订单等待保留原挂单，撤销挂单需要 AX_CANCEL。撤回报单请求时，未发送部分丢弃，已进入柜台的部分由 Driver 等待回执并按归属收回。
- 各独立决策分支使用不同的 quote_scope（0 到 4095）。每个分支用自己最后读取的行情作为下次报单依据，报单时消费该快照。Rust 默认使用 0，可用 ctx.branch(1) 等创建独立行情上下文。clone 共享同一编号。
- Rust SDK 提供 join!、try_join! 和 select_biased!。使用 FutureExt::fuse() 组合等待，丢弃未完成的请求 Future 自动触发撤回。next_quote、next_trade、until 接受宿主绝对单调秒数，sleep 接受相对秒数。行情和成交等待超时返回 Ok(None)。

```rust
use axile_plugin_sdk::try_join;

let deadline = ctx.now() + 5.;
let (first, second) = try_join!(
    ctx.wait(order_a, deadline, false),
    ctx.wait(order_b, deadline, false)
)?;
```

## 所有权与信任边界

入参指针只在当前调用期间有效，字节跨度以 len 为准。事件和请求的固定文本字段为 NUL 结尾 UTF-8。宿主同步复制请求。函数表中的 id、version 必须由动态库持有至卸载。实例由插件分配并由其 destroy 释放。每个实例串行、不可重入，调用线程可以改变。不同实例可并发。禁止保存宿主指针、在后台线程调用宿主、阻塞休眠或让异常跨 ABI。插件不得包含凭据或记录账户敏感信息。

只安装受信任的本机代码。进程内动态库具有进程权限，错误的指针、死循环、abort 或未捕获的异常可破坏整个账户进程。令牌和订单归属校验只保护正常接口调用。SDK 使用 unwind 构建并捕获 Rust panic；自行构建的 panic=abort 产物无法恢复。

Rust 开发者实现 axile_plugin_sdk::Algorithm 并调用 export_plugin!。SDK 按请求唤醒对应 Future，并在交还宿主前处理组合器的同步唤醒。只等待 Context 提供的操作，禁止依赖自行唤醒的异步运行时。所有 Future 和内存分配都留在插件内部。
