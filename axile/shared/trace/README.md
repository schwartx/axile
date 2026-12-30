# AXTRACE4 采集与复查

[生产诊断基准](../../../docs/architecture/trace-production.md) 定义了业务事实、操作归属、凭证和发布的边界。写入、采集、接口和离线工具只维护 AXTRACE4。旧材料原样放在原处，需要时使用对应旧版本的独立工具。

## 记录真实判断

在原始判断处记录一次。变量和成员直接传入，例如 `trace!(cmd.ticket, sub.quantity, sub.price)`。工具按末级名称识别字段。相同字段不重复传，不手填站点、位置或类型。取值表达式可起一个便于引用的名字。普通站点无需说明，有业务含义时在前一行加一条简短标注，正文不超过 64 字符。时间上限等实际参数引用本次使用的字段。批量翻译放在该模块的独立文件里。

```rust
// @trace $定价依据
trace!(price, tick, lower, upper, valid);
```

```python
from axile.trace import bind as bind_trace

trace = bind_trace(__file__)

# @trace 已取得账户资金和持仓
trace(self.account_id, available_cash, len(account_positions), assets.market_value)
```

```cpp
// @trace 查询已结束
AX_TRACE(request_id, count);
```

- Rust 宏和 C++ 模板使用调用位置及编译器推导的标量布局。工具核对最终二进制和源码。Python 模块在导入时固定构建标识，写入器按实际值确定类型。支持空值、布尔、整数、浮点、文本和字节。单个站点最多 31 个值。
- 不填写站点号、类型表、字段下标和状态常量。原始枚举、接口码、计数、耗时和实际条件直接记录。例如 `trace!(error.code)` 由宿主适配 gRPC 原有枚举值，HTTP 状态同理，无需在埋点转换成整数。不同失败原因在命中分支记录。对控制流没有影响的代码应能整段去掉。
- 短句通过 `{字段名}` 引用标量。成组规则在所属原生模块的 `trace-business.json` 或 Python 文件旁的 `*.trace.json` 中复用。按声明顺序匹配等值条件和可选值是否存在（如 `until?`），通配项放最后。以 `$定价依据` 为例，只有 `valid=false` 时解释为价格未按最小变动价位对齐。成功仍保留精确值。复杂判断留在做决定的地方。
- `@trace` 给操作过程使用。只有判断已经确定终态原因或恢复结果时才能用 `@summary` 或 `@recovered`。在规则中也可使用这两个前缀。原有连接面板先核对业务终态，禁止用记录先后猜测失败原因。
- 只取必要的标量。禁止传入密码、密钥、令牌、签名、会话、带凭据的地址、请求头、完整配置、响应。常规站点禁止记录异常原文或用户代码。分享保留真实业务值，发送前核对预览。

## 用户脚本异常

组合、行情和通知脚本在编译或执行失败时，由 `shared.python_exception` 记录 Python 原生异常与完整回溯，包含栈帧对应的代码行。只从本次执行的脚本补行，不采集源码快照、源码指纹或局部变量。通知密钥按已知值隐藏。原文仍可能包含敏感信息。

`# @traceback` 站点按异常序号、分片序号、总片数和原文分片写入。读取时按实例、作用域和异常序号重组，缺片时显示缺口。诊断弹窗直接展示回溯。摘要、分享副本和批量证据包排除原文。明文预览和单次内部诊断分别征得授权后才保留异常原文及栈帧代码行。离线读取器在标准错误输出还原的回溯，标准输出保留 AXTRACE4 文本。

## 归属和开销

沿用已有业务编号。一次调用通过 `Operation` 保存账户、操作和种类。跨进程传递同一个业务编号，在本进程分配普通 `Context`。异步任务跨线程时只恢复身份。在 SDK 中用原请求保存的上下文处理对应应答。原生插件的可选连接点与交易 ABI 独立，插件和服务均可在诊断不可用时继续交易。

执行委托、成交和撤单使用原有执行腿。回报可以先写 Pending，确认委托和执行腿之后追加 Bind。引用带有流身份，冲突或缺失时标记不确定。同一块中的其他账户、不可判定的回报和不匹配的构建不会随操作原文下发。

本地限价单可以分多轮成交。新盘口触发挂单撮合时，行情线程只在该笔委托的结算期间恢复下单时的归属。按执行腿、盘口编号和本轮开始时的已成交量核对剩余数量。连续撮合时，最小委托量与最小名义价值按原单检查。

后台预备每个 1 MiB 的 Ring。稳定布局引用短字典项，超过字典容量的布局可以内联。热路径不打开映射、生成文案或等待归档。单条记录上限 4096 字节，截断、覆盖、缺少完成标记或未绑定要分别处理。采集频率和预热不保证零丢失。

同一进程的 Ring 从同一个单调时钟基准计算时间。AXTRACE4 字典的起始微秒数使用无符号变长整数，第 64 位标明后续增量为纳秒，未设置这一位的原有数据仍用微秒。新记录在作用域内用一个字节同时表示结构标记和前 105 项布局中的一个。其余项带变长字典引用，字典用尽仍可内联。业务调用不填写这些值。布局、顺序和时间由同一读取库还原。

## 归档与读取

- 默认目录为业务数据库路径附加 `.trace`。初始化向导在配置文件旁单独采集。可以指定绝对路径 `AXILE_TRACE_DIR`，空值禁用。目录只能由本人访问。校验失败会通知子进程一起停写。每次采集按流将 AXTRACE4 块、游标、稀疏归属和缺口写入 `trace.sqlite3`，压缩较小时保存 Zstd 帧。可以用 `python -m axile.main.execution_trace --once` 补采。
- 采集时，确认只含归属或结束标记的行在同一事务写入索引，块内不再重复保存。保留成交绑定。若累计字典比本块记录区还大，复用结构筛选器去掉未用的布局，记录区须逐字节相同。只含索引的块可只剩 AXTRACE4 文件头。结构缺口保留原块。旧归档保持不变。
- 新归档默认保留 14 天，块数据上限 512 MiB。可以设置正整数 `AXILE_TRACE_DAYS` 和 `AXILE_TRACE_MIB`。SQLite 索引、空闲页、Ring 和历史材料另计。过期标记保留 30 天。
- 本机接口 `GET /api/v1/diagnostics` 按 `account_id` 列出操作索引。单次操作使用 `GET /api/v1/diagnostics/{run}`，传入 `account_id` 和 `view`。已有账户的验证和其他操作都要求对应账户仍然存在。服务使用 0，未开户验证使用 -1 和已签发的任务号。
- `view=summary` 只读取标注终态原因或恢复结果的站点。`view=detail` 读取有业务解释的站点和 Python 回溯片段。进入分享预览时才用 `view=full` 读取本次操作全部通过映射校验的记录，生成分享明文。Python 异常原文和回溯中的代码行默认从分享文本中省略。
- 每页将所需的生产映射和各进程的 AXTRACE4 帧一起用 Zstd 压缩。首行为紧凑 JSON，`maps` 按构建和站点裁剪，`streams` 按顺序列出帧的进程实例和字节数。换行后紧跟各帧。缺口、修订和后续页位置分别由 `X-Axile-Gaps`、`X-Axile-Revision` 和 `X-Axile-Next` 返回。续页传入 `revision` 和 `start`，修订冲突时丢弃本次读取并从头重试一次。
- 浏览器仅在需要时启动 Worker。明文逐行列出操作内顺序、微秒时间、作用域、模块构建、站点、按位置排列的类型及值、业务解释。微秒后的三位小数表示剩余纳秒。排序保留同一进程快速切换 Ring 时的时间差。不同进程的时钟可能有偏差，需按明确的请求和绑定关系判断前因后果。感叹号行注明缺口。保存和复制均使用预览中的同一份文本。

## 离线证据包 v4

- `GET /api/v1/diagnostics/{run}/evidence?account_id=…&profile=internal` 使用诊断页的归属校验。开户前需提供仍有效的验证任务号和 `account_id=-1`。只写操作清单和可归属的二进制 Trace。
- `GET /api/v1/account/executions/{execution_id}/evidence`、按日期 GET 或按执行列表 POST `/api/v1/account/{account_id}/evidence` 默认返回 `shareable`，账户使用别名且不含 Trace。指定 `profile=internal` 才附带能关联的 Trace。只有单次执行和单次操作的内部诊断可另传 `include_python_exception=true`。默认过滤 Python 异常站点。
- 先核对 `manifest.json` 中 `files` 的路径、原始长度和 SHA-256。按 `trace.items[].run_id` 查 `files` 和构建列表。单实例使用 `trace.bin`，多实例使用 `trace/{instance}/trace.bin`。两个实例的相同局部 ID 互不相关。不要跨实例拼接原始块。
- `coverage` 区分分享排除、不可用、有缺口和尽力采集。`missing`、`pending`、`instance_gap`、`lost` 和 `evicted` 记录提取失败、待绑定、实例不确定、丢失和淘汰。`unmapped` 为生产映射无法匹配而已过滤的记录数，换本地映射不能复原。`python_exception_omitted` 单独统计因未授权而省略的异常记录。已交付的记录若离线定位失败，先核对模块构建、站点和字段布局。

### 执行事实

单次包在根目录写 `facts.json`，批量包按 `executions[].facts` 和 `account_operations[].facts` 读取。每项只含本次操作已留存的材料，可缺省空集合。清单中的 `missing` 和 `in_flight` 用于识别材料缺口和在途执行。v3 的 CSV 和 Markdown 以及清单内的分析报告在 v4 移除。

| 材料 | 写入来源和核对用途 |
| --- | --- |
| `input`、`intent`、`record` | 执行器冻结的目标、换算依据和任务回执。按执行号查回执中的品种结果、原始订单及成交标识，核对交易接口实际留存的成交，含原执行下的后续回报。未归档时另列已写入的 `trades`。 |
| `events`、`artifacts`、`asset_observations` | 审计写入的事件、凭证和输入绑定的前后资产观测。按 `fact_path`、`asset_id` 和有效性核对执行前后的实际持仓，保留不同快照。 |
| `sessions`、`controls`、`counters` | 账户控制写入的会话、命中和计数变化，核对操作及窗口。次数拦截时，`prior_counters` 仅补充同一账户、操作、作用域及窗口内，明确早于拦截的其他执行计数。 |

相同输入或资产可按 `record.result.inputs_ref` → `input_id` 和 `account_assets_ref` → `asset_observations[].asset_id` 在本操作内查回。历史引用 `business_facts_ref` 按 `view` 和对应标识读取。业务库读事务和 Trace 采集时点独立，成交时间无法证明首次接收时间。迟到成交需要重新核对，不能用较早的资产观测确认最终持仓。

## 构建与版本

可编辑安装和正式 wheel 共用构建钩子。每个模块生成一份精简映射，随包安装到当前环境的 `share/axile/trace`。独立原生插件在其安装目录的 `trace` 下交付映射。运行时按构建 ID 读取，不复制源码。新增原生源文件应加入本模块的 `trace-inputs.txt`，构建校验会拒绝漏列的已链接站点。

离线复查用与记录构建匹配的源码。在 Axile 仓库根目录运行下列命令。构建目录应在工作树外，映射目录与生产目录分开。

```bash
export CARGO_TARGET_DIR="$(mktemp -d)"
maps="$(mktemp -d)"
python scripts/trace_maps.py --source --output "$maps"
cargo build --locked --release --manifest-path axile/shared/trace/Cargo.toml --bin trace-reader
reader="$CARGO_TARGET_DIR/release/trace-reader"
# 按清单每次处理一个实例，已有分享明文时可直接运行最后一行
"$reader" --decode "$maps" /path/to/trace.bin > diagnostics.txt 2> traceback.txt
"$reader" --share "$maps" diagnostics.txt
```

可加 `--build` 只定位某个模块，未匹配时不套用其他版本。原生源码定位可同时提供匹配的 `--artifact` 和 `--local` 校验已链接的静态类型。外部插件从对应插件版本生成源码映射，再交给同一命令。离线输出按序列出定位行和参数名。工具只重新解释可见字段，缺失的内容不能复原。

## 独立解码器

`decoder` 只依赖字节、映射和各目标的输入输出适配。`Decoder::push` 接受原始块或独立 Zstd 帧，传入实例标签以隔离不同进程。`Decoder::finish` 解释绑定及字段，`Report::text` 生成可检查的明文。`Report::parse` 和 `explain` 用于离线定位。原生服务与 WASM 共享相同的规则和资源上限。

开发者持有已授权的二进制块时可以使用 `trace-reader --decode MAP_DIR BLOCK...`。同一调用中的原始块要属于同一进程实例。用 `-` 代替映射目录可检查原始类型和缺口。文件采集模式为 `trace-reader RING OUT [STOP]`，输出必须是新文件。
