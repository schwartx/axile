# Axile

[![PyPI version](https://img.shields.io/pypi/v/axile)](https://pypi.org/project/axile/)

Axile 是一个通过 Web 界面配置和运行的交易执行服务。输入投资组合的目标权重或目标数量后，它按品种交易规则规划并执行调仓；权重模式会根据账户权益换算数量。内置 CTP、天勤和掘金交易接口，支持插件扩展。

[使用文档](https://schwartx.github.io/axile/) · [创建第一个组合](https://schwartx.github.io/axile/guide/first-portfolio.html)

## 功能

- 用 Python 编写和试跑组合函数，编辑器支持代码补全和类型检查。
- 多个账户跟随同一组合，分别设置杠杆、算法和执行时间。
- 手动或定时调仓，支持期货目标持仓、SINGLE-MAKER、TWAP 和 POV 等算法。
- 查看连接状态、持仓与目标差异、委托成交和执行记录。
- 配置操作额度、品种控制和通知。

## 界面

| 账户总览 | 组合列表 |
| --- | --- |
| ![账户总览](docs/site/assets/screenshots/01-introduction/01-dashboard.png) | ![组合列表](docs/site/assets/screenshots/01-introduction/03-portfolios.png) |

![账户概览与持仓目标对照](docs/site/assets/screenshots/01-introduction/02-account-overview.png)

## 安装

需要 Python 3.12 或以上。使用 [uv](https://docs.astral.sh/uv/) 从 [PyPI](https://pypi.org/project/axile/) 安装，以天勤交易接口为例：

```bash
mkdir axile-workspace
cd axile-workspace
uv venv --python 3.12
uv pip install 'axile[tqsdk]'
uv run axile
```

打开 <http://127.0.0.1:8000>，按向导完成初始化，保存后重新运行 `uv run axile`。后续从同一目录启动。

CTP 和掘金分别安装 `axile[ctp]`、`axile[gm]`，平台限制与账户模式见[交易接口与配置](https://schwartx.github.io/axile/reference/brokers.html)。服务仅允许监听本机回环地址。

升级前停服并备份数据库，先用副本验证。降包不能恢复旧库；恢复旧备份会丢失之后的新增记录。见[升级与回退](docs/performance/business-facts.md#升级与回退)。

旧配置中的 `app_log_dir` 和 `axile_log_rotation` 已停用。启动时仍可读取旧文件，向导提交时请省略这两个字段。若要手工清理，请先备份配置，只删除对应的两个顶层键，保留其他设置和注释。诊断目录遵循 [Trace 配置](docs/architecture/trace-production.md)。

### 从源码运行

源码构建需要 Rust、C 编译环境和 [Bun](https://bun.sh/)，步骤见[安装与启动](https://schwartx.github.io/axile/guide/install.html)。发布包已包含原生扩展与 Web 界面，无需自行构建。算法行为见[执行算法](https://schwartx.github.io/axile/reference/algorithms.html)，结果核对见[查看执行结果](https://schwartx.github.io/axile/guide/results.html)。

本项目采用 [Apache-2.0 许可证](LICENSE)。
