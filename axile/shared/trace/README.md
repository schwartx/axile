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
- 只取必要的标量。禁止传入密码、密钥、令牌、签名、会话、带凭据的地址、请求头、完整配置、响应、异常原文或用户代码。所有构建都遵守这一条。分享保留真实业务值，发送前核对预览。

## 归属和开销

沿用已有业务编号。一次调用通过 `Operation` 保存账户、操作和种类。跨进程传递同一个业务编号，在本进程分配普通 `Context`。异步任务跨线程时只恢复身份。在 SDK 中用原请求保存的上下文处理对应应答。原生插件的可选连接点与交易 ABI 独立，插件和服务均可在诊断不可用时继续交易。

执行委托、成交和撤单使用原有执行腿。回报可以先写 Pending，确认委托和执行腿之后追加 Bind。引用带有流身份，冲突或缺失时标记不确定。同一块中的其他账户、不可判定的回报和不匹配的构建不会随操作原文下发。

后台预备每个 1 MiB 的 Ring。稳定布局引用短字典项，超过字典容量的布局可以内联。热路径不打开映射、生成文案或等待归档。单条记录上限 4096 字节，截断、覆盖、缺少完成标记或未绑定要分别处理。采集频率和预热不保证零丢失。

## 归档与读取

- 默认目录为业务数据库路径附加 `.trace`。初始化向导在配置文件旁单独采集。可以指定绝对路径 `AXILE_TRACE_DIR`，空值禁用。目录只能由本人访问。校验失败会通知子进程一起停写。每次采集按流将 AXTRACE4 块、游标、稀疏归属和缺口写入 `trace.sqlite3`，压缩较小时保存 Zstd 帧。可以用 `python -m axile.main.execution_trace --once` 补采。
- 新归档默认保留 14 天，块数据上限 512 MiB。可以设置正整数 `AXILE_TRACE_DAYS` 和 `AXILE_TRACE_MIB`。SQLite 索引、空闲页、Ring 和历史材料另计。过期标记保留 30 天。
- 本机接口 `GET /api/v1/diagnostics` 按 `account_id` 列出操作索引。单次操作使用 `GET /api/v1/diagnostics/{run}`。已有账户的验证和其他操作都要求对应账户仍然存在。服务使用 0，未开户验证使用 -1 和已签发的任务号。只读摘要使用 `summary=1`。每页携带实例、缺口、修订和后续页位置。修订改变时重新读取。
- 浏览器仅在需要时启动 Worker。明文逐行列出操作内顺序、微秒时间、作用域、模块构建、站点、按位置排列的类型及值、业务解释。感叹号行注明缺口。保存和复制均使用预览中的同一份文本。
- 内部执行证据 ZIP 使用同一提取范围和生产映射筛选。仅 `profile=internal` 可含 `trace.bin`。普通分享包没有二进制 Trace。旧展开表、历史文本日志和旧来源均不参与本次读取。

## 构建与版本

日常开发、可编辑安装和 Debug 不生成映射，也不复制源码。原生构建仅对模块的显式输入计算指纹。新增原生源文件应加入本模块的 `trace-inputs.txt`，发布校验会拒绝漏列的已链接站点。正式 wheel 为各发布模块生成一份精简映射，随包安装到 `share/axile/trace`。独立原生插件可在其安装目录中的 `trace` 交付。开发调试可以用 `AXILE_TRACE_MAPS` 显式指定生产映射绝对目录，多个目录按平台路径分隔符连接。

离线复查用与记录构建匹配的源码。在 Axile 仓库根目录运行下列命令。构建目录应在工作树外，映射目录与生产目录分开。

```bash
export CARGO_TARGET_DIR="$(mktemp -d)"
maps="$(mktemp -d)"
python scripts/trace_maps.py --source --output "$maps"
cargo build --locked --release --manifest-path axile/shared/trace/Cargo.toml --bin trace-reader
"$CARGO_TARGET_DIR/release/trace-reader" --share "$maps" /path/to/diagnostics.txt
```

可加 `--build` 只定位某个模块，未匹配时不套用其他版本。原生源码定位可同时提供匹配的 `--artifact` 和 `--local` 校验已链接的静态类型。外部插件从对应插件版本生成源码映射，再交给同一命令。离线输出按序列出定位行和参数名。工具只重新解释可见字段，缺失的内容不能复原。

## 独立解码器

`decoder` 只依赖字节、映射和各目标的输入输出适配。`Decoder::push` 接受原始块或独立 Zstd 帧，传入实例标签以隔离不同进程。`Decoder::finish` 解释绑定及字段，`Report::text` 生成可检查的明文。`Report::parse` 和 `explain` 用于离线定位。原生服务与 WASM 共享相同的规则和资源上限。

开发者持有已授权的二进制块时可以使用 `trace-reader --decode MAP_DIR BLOCK...`。同一调用中的原始块要属于同一进程实例。用 `-` 代替映射目录可检查原始类型和缺口。文件采集模式为 `trace-reader RING OUT [STOP]`，输出必须是新文件。
