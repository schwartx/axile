# Trace 原始记录与离线解码

账户进程用 AXTRACE4 写结构化二进制日志。采集器和 trace-reader 保留 AXTRACE2、AXTRACE3 的读取能力。没有写入端时，采集器不会创建归档库。

## 显式记录

```python
from axile.trace import trace

def check_risk(used, limit, amount):
    trace(used, limit, amount)
```

开发模式用 Python 3.12+ 的调用位置和源文件内容确定 Site。首次执行需要可读的源码和列号。发布前可在构建机生成预绑定副本，热路径直接调用原生 TraceSite。只处理显式的、未被重新绑定的 `trace(...)`，每个源文件独立运行。省略 `--output` 时只生成离线映射。

```sh
python -m axile.trace risk.py --maps ./trace-maps --output ./dist/risk.py
```

源文件须使用 UTF-8。预绑定要求模块顶层单独一行 `from axile.trace import trace`，参数明确列出。运行时只接受 None、bool、int、float、str 和 bytes 原生值，不调用对象序列化方法。整数优先使用 i64，较大的非负整数可到 u64 上限。超出范围、不支持的类型、超过 31 个字段或记录过长会留下 TRUNCATED。独立 Python 记录不推断执行腿，按执行筛选的证据包只收录有明确归属的记录。

Rust 直接写入示例，build 为构建期生成的非零 128 位标识，路径指向当前线程的独占 Ring。

```rust
use axile_trace::{register_module, Value, Writer};
let base = register_module(build, &[(127, &[3, 3, 3])]).unwrap();
let mut writer = Writer::with_schemas(path, 1 << 20)?;
writer.write_fixed(2 * (base + 1), &[Value::Sint(10), Value::Sint(50), Value::Sint(20)]);
```

框架回调范围内使用 `axile_trace::fixed`，值和回调共享同一条归属记录。插件可导出 `axile_broker_schemas_v1`，通过 axile_broker.h 中的只读描述表和同步回调接入，交易接口 ABI 已升到 v4，所有插件须重新构建。委托、成交、拒单、资金和持仓的诊断字段直接进入 Trace。成交的已实现盈亏是独立业务字段，记录在 account_trade.realized_pnl。

## 编号与编码

- 模块以 Build ID 和 Site ID 定位源码。静态描述表在模块初始化时一次性分配区间，同一 Build 重载复用原区间，进程内不回收。静态编号为 2 × (Base + 从 1 开始的局部编号)。每进程最多 1024 个静态布局，超限返回注册失败。
- 动态编号从 1 开始逐次加 2，在各 Ring 内按 Build、Site 和类型序列复用。最近一次命中无需哈希查表。每个 Ring 最多缓存 1024 个动态布局。后续新组合使用保留编号 0，在记录内附带小端 Build、变长 Site 和小端类型签名。
- 依次以 0～7 表示 NULL、BOOL、UINT、SINT、F32、F64、STR、BYTES。签名每字段 4 位，最低半字节是首字段，最高有效半字节用 1 结束。整数用无符号 Varint，有符号数先 ZigZag。浮点数按 IEEE 754 小端序保存。布尔值一个字节，NULL 无载荷。字符串为 UTF-8，和字节串一样使用变长字节长度前缀。
- 普通记录依次写入相对 Ring 时间锚点的单调微秒数、Schema ID、值、尾标 0x42 和零分隔符。时间和 ID 使用 Varint。载荷中的 00、FF 分别转义为 FF 01、FF 02。回调内同样的载荷由 04 01 引出，沿用原有执行腿和 Bind 尾标。
- 每个 Ring 在循环区之外额外预留 100 KiB 的只追加元数据。先发布描述，再发布记录。采集时先确定已提交记录范围，再复制已发布的元数据快照。快照由纪元微秒锚点及连续的 (ID, Build, Site, 签名) 四元组构成，均用非零 Varint，尾标为 0x41。每次读到快照时重置解码表，允许不同流的编号重叠。

## 回报归属

CTP 插件通过可选导出 `axile_broker_trace_v1` 注册同步回调范围，沿用原有 AxHost ABI。宿主包住一次 C++ 回调，在返回前把 C++ 入口和 Rust 处理点作为一条 Record 提交。旧插件可以继续交易，但没有这段跨语言追踪。每个写入线程第一次记录时创建 1 MiB 的 Ring。无法打开或同线程重入时跳过本次记录，回调仍执行一次。

委托和拒单按合约、委托号查当前执行的 owned，执行结束后回退到会话内最近 4096 条 OrderMetadata。成交先通过账本的交易所身份绑定查委托号。撤单拒绝关联的是原委托的执行腿。leg 只在所属账户账本实例内解释。

成交先到时，账本在首次放入 `pending_fills` 时保留原 Record 的引用，由 Ring 的随机标识和绝对写入位置相加得到。后续 `settle_trades` 或带有委托号的重报确认归属且能查到 leg 时，追加一条 `Bind`，不修改原 Record。解码器只按引用合并，不需要解释交易所字段。重复的相同绑定不影响结果，缺少绑定、绑定冲突或无法确认归属时保持 unknown。

AXTRACE3 的事件序列后追加非零 Context 编号（无符号变长整数）、一个尾标和 0 分隔符。尾标 1 到 10 表示普通编号的字节数，执行腿编号额外置位 0x10。0x20 表示未知，此时无编号。待关联记录的尾标为 0x60 与引用字节数（1 到 19）的按位或。独立 Bind 依次写入引用、leg、尾标 0x40 和 0 分隔符。每次读取块时保留原始格式版本。

## 采集

正常启动账户服务后，后台每轮采集结束后等待一秒，独立扫描私有目录 `AXILE_TRACE_DIR`（默认是业务数据库路径加 `.trace`）。每个写入线程独占一个 `<pid>-<进程实例>-<Ring 标识>/events.ring`，文件不得替换或截断。账户退出时按 PID 补采，也可以执行 `python -m axile.main.execution_trace --once`。

采集器给新增的完整记录附上当前表，不重新编码字段。AXTRACE4 块尝试 Zstd 1 级压缩，仅在体积变小时保留压缩帧。每块可独立读取，写到 `trace.sqlite3` 的 `chunk` 表，与 `stream.cursor` 同事务提交。不读取生产目录的 map.tsv，不新增展开的 JSON 或业务解释。旧库已有的记录仍可通过历史接口查询。新块按 stream、pos 读取。Ring 被覆盖时空记录标记 GAP，单条超过 4096 字节或字段超过 255 字节时标记 TRUNCATED。采集间隔不保证无丢失。

## 内部证据下载

使用现有执行或账户证据接口，指定 `profile=internal`，例如 `GET /api/v1/account/executions/{execution_id}/evidence?profile=internal`。每笔执行的 `trace.bin` 位于 ZIP 的 `executions/<目录>/` 下，路径和 SHA-256 见 `manifest.json`。默认分享版不包含原始 Trace。内部包含账户和执行标识，请按内部资料保管。

框架在启动执行腿时用站点 111 写一次账户和执行 ID。采集器只解析记录尾部和该站点的两个字段，将进程实例、leg 和执行归属关联起来。每个块中同一 leg 只索引一次。首次采集会回填旧块索引，缺少实例或执行归属的旧数据仍可手动离线解码，不能按 PID 猜测归属。

挂起记录的位置和 Bind 原始字节分别按 Record 引用索引，与原块、采集游标一起提交。两者均采到后，即使删除 Bind 块，原始成交仍可携带绑定导出。删除原始成交块时，SQLite 触发器清理对应索引。尚未采到原始记录的孤立 Bind 随其所在块淘汰。此机制不设置磁盘配额或自动清理周期。

一次下载使用同一个 Trace 库读快照，仅复制属于选中执行的记录，并将对应 Bind 紧随原始成交写入。导出顺序不代表跨线程时间顺序。用 `trace-reader --decode PATH/TO/map.tsv trace.bin` 即可还原，无需原数据库。

清单的 `trace.coverage` 为 `excluded`（分享版）、`unavailable`（无可用归属）、`incomplete`（发现缺失或冲突）或 `best_effort`（仅覆盖已采集材料）。`instance_gap_or_pending` 表示同一进程仍有无法归属的挂起记录或采集缺口，不能断定属于本次执行。`evicted` 表示该执行腿有材料被淘汰。采集前被覆盖、尚未提交或尚未采到的内容无法保证恢复。

## 开发端源码映射

在 Axile 根目录运行 `scripts/build_native_analysis.py` 时，构建机按原生扩展的 SHA-256 将映射保存到 Cargo 目标目录下的 `trace-maps/<sha256>/map.tsv`。构建脚本从显式标记提取位置。CTP 插件必须与该源码版本匹配。已有的完整 TSV 或多个片段可通过重复的 `--trace-map FILE` 传入，每行由数字 Site ID、制表符和源码描述组成。重复 ID 或同一产物的不同映射会报错。将此目录和对应版本源码一起留在开发端，勿放进 wheel。

在本目录执行 `cargo build --locked --bin trace-reader`。对单个块的 data 原样导出为 chunk.bin，使用 `trace-reader --decode PATH/TO/map.tsv chunk.bin` 解码。若原记录与 Bind 分散在多个流或块，用 `trace-reader --decode PATH/TO/map.tsv chunk1.bin chunk2.bin` 一起解码。工具先收集所有绑定，再逐块输出，文件顺序不影响归属。单独导出原块仍可解码，但缺少对应 Bind 时无法还原 leg。旧版数据需保留对应的旧映射。AXTRACE2 和 AXTRACE3 须自行核对产物。AXTRACE4 的类型化字段按 Build ID 和 Site ID 选择映射。

Rust 核心的静态布局使用 commands.rs、broker/events.rs 和 trace.rs 拼接内容的 SHA-256 前 128 位。CTP 的构建命令加上 `--trace-maps DIR` 时，插件按最终动态库 SHA-256 前 128 位输出字段映射和源码。Python 使用源文件 SHA-256 前 128 位及调用位置，预绑定与开发模式共用映射。多个映射可一起传入，缺少对应映射时仍能查看类型化记录的编号、时间和值。

```sh
trace-reader --decode - chunk.bin
trace-reader --decode core/map.tsv --map ctp/map.tsv --map strategy/map.tsv trace.bin
```

独立工具 `trace-reader RING OUT [STOP]` 可以直接复制 Ring 到新文件。指定 STOP 时持续运行直到该路径出现。此工具不使用数据库游标。
