# Rust 同步执行追踪

独立诊断库。每个写入线程独占一个变长共享环，独立采集进程保存二进制文件。业务路径只写映射，采集落后时覆盖旧数据。

## 本地运行

在本目录执行。示例在提交结束后从另一个线程处理迟到回报，两个文件解码后首行均为 `context=1`。

```sh
export CARGO_TARGET_DIR="$(mktemp -d)"
cargo build --release --locked --example demo --bin trace-reader
"$CARGO_TARGET_DIR/release/examples/demo" "$CARGO_TARGET_DIR/sample"
cd "$CARGO_TARGET_DIR/sample"
for name in submit receive; do
  ../release/trace-reader "$name.ring" "$name.bin"
  ../release/trace-reader --decode map.tsv "$name.bin"
done
```

持续采集用 `trace-reader RING OUT STOP`。先建环，再启动采集器。生产者结束后创建 STOP 文件，采集器最后读取一次并同步输出。OUT 必须是新文件。重启时从当前最早可恢复的记录读取，可能重读。解码命令一次读取完整文件。

## 接入

1. 在内联模块上声明 `#[trace_module(0)]`、`#[trace_module(1)]` 等唯一模块号。用 `trace_map!(orders, checks)` 列出同一程序的所有模块并保存 TSV。清单在编译期检查模块号重复。高 16 位是模块号，低 16 位从 5 起，每模块 65531 个位置。映射必须与构建产物一同保存，不能混用。未指定模块号默认 0。
2. 同步函数、impl 方法、if 和 match 自动记录。可在函数上加 `#[capture(link(order_id), value(qty, price), result)]`。三项均可省略，参数用简单标识符。link 和 value 在映射中区分关联键和普通值，result 捕获正常返回含提前返回。只支持基础数值、布尔、字符串及其共享引用。字段按 UTF-8 文本明文保存，避免敏感参数。不展开其他宏，不遍历嵌套模块、异步和 const 函数。
3. 在私有目录用 `Writer::create` 创建独占文件，禁止外部改写或截断。数据区取 2 的幂且至少 8192 字节，另有 4096 字节头部。初始化失败由调用方选择继续无追踪运行。
4. `writer.record(|| business())` 自动生成进程内递增上下文，每条记录只写一次。嵌套的 `record` 和传入当前令牌的 `record_with` 复用当前记录。用另一个 Writer 调用 `record_with` 并传入不同的令牌时，写入该 Writer 的独立环。正常返回或异常展开时都会恢复外层记录。用 `Context::current()` 保存可复制的令牌，在线程或迟到回报入口调用 `writer.record_with(context, || callback())`。示例见 examples/demo.rs。应用负责按业务键保存和传递令牌，进程重启后编号会重用。

## 读取结果

环与采集文件均使用 AXTRACE2，不兼容第一版。正整数使用无符号变长编码。0 分隔记录，空记录表示 GAP。字段内的空字节编码为 255。单条记录含结束符最多 4096 字节，字段最多 255 字节。超限后停止采集本条后续事件，保留 TRUNCATED 和故障信息。GAP 不统计丢失条数。

标准错误的 location 是当前函数编号，0 表示无活动函数。硬终止时只能读最后位置和已完成记录。启用 panic 展开时，每次可区分的展开用 UNWIND 标记最内层插桩函数。捕获异常后，下一次正常追踪操作将区分前后两次展开。若中间没有任何可观察的追踪操作，无法区分两次展开。PANIC 表示异常逃逸出记录边界，全部捕获则以 END 结束。逃逸时最后观察到的展开位置保留到下一条记录开始。函数位置不能证明死锁或指明具体异常行。
