//! Python 只交付业务参数。只读调用必须匹配已存在的配置，不能隐式启动账户。
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axile_storage::python::json_to_py;
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::future_into_py;
use serde_json::{json, Value};
use tokio::sync::{watch, OwnedMutexGuard};
use tokio::task::JoinSet;
use tonic::{Code, Status};

use super::catalog::CatalogView;
use super::process::{Options, Process};
use super::proto::*;
use super::proxy::RuntimeSocket;
use super::{internal, quota, rpc, transaction, Manager, Result};

pyo3::import_exception!(axile.server.account_runtime.transport, Busy);

type Session = (i64, String);
type Awaitable<'py> = PyResult<Bound<'py, PyAny>>;
const DEFAULT: Option<Duration> = Some(Duration::from_secs(30));

fn duration(seconds: f64) -> Result<Duration> {
    Duration::try_from_secs_f64(seconds).map_err(|_| Status::invalid_argument("无效 RPC 超时"))
}

fn value(data: &[u8]) -> Result<Value> {
    serde_json::from_slice(data).map_err(internal)
}

fn output(data: Result<Value>) -> PyResult<Py<PyAny>> {
    let data = data.map_err(rpc::error)?;
    Python::attach(|py| json_to_py(py, &data))
}

impl Manager {
    fn existing(&self, (id, key): Session) -> Result<Arc<Process>> {
        self.current(id)
            .filter(|p| p.identity.config_key == key)
            .ok_or_else(|| Status::failed_precondition("账户尚未连接或会话未就绪，请先连接账户"))
    }
}

#[pyclass]
struct Lease(Option<OwnedMutexGuard<()>>);

#[pymethods]
impl Lease {
    fn release(&mut self) {
        self.0.take();
    }
}

#[pyclass(frozen)]
pub(super) struct AccountSupervisor(Arc<Manager>);

#[pymethods]
impl AccountSupervisor {
    #[new]
    fn new(options: Options, catalog: &CatalogView) -> PyResult<Self> {
        Ok(Self(Arc::new(Manager {
            options,
            slots: Mutex::default(),
            closed: false.into(),
            events: Default::default(),
            quota: quota::Monitor::new(),
            catalog: catalog.0.clone(),
            directory: watch::Sender::new(()),
            sampling: Mutex::default(),
        })))
    }

    fn start(&self, py: Python<'_>, date: String) -> PyResult<()> {
        py.detach(|| {
            let options = &self.0.options;
            if !options.diagnostic {
                axile_storage::connection_recover(&options.database, &Value::Null)?;
                axile_storage::control_monitor_recover(
                    &options.database,
                    &json!({"now_ms":super::now_us()/1000}),
                )?;
            }
            self.0.catalog.restore(&date)
        })
        .map_err(axile_storage::python::raise)?;
        self.0.listen()?;
        Ok(())
    }

    fn socket(&self) -> RuntimeSocket {
        RuntimeSocket::new(self.0.clone())
    }

    fn events<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let owner = self.0.clone();
        future_into_py(py, async move { Ok(owner.events.read().await) })
    }

    fn sessions(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let mut sessions = json!({});
        for (id, process) in self.0.running() {
            sessions[id.to_string()] = json!({
                "config_key":process.identity.config_key,
                "connection":{"worker_alive":true,"status":"unknown"},
            });
        }
        json_to_py(py, &sessions)
    }

    fn lock<'py>(&self, py: Python<'py>, id: i64) -> Awaitable<'py> {
        let gate = self.0.slot(id).gate.clone();
        future_into_py(py, async move { Ok(Lease(Some(gate.lock_owned().await))) })
    }

    fn restore<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let owner = self.0.clone();
        future_into_py(py, async move {
            transaction(owner.restore()).await.map_err(rpc::error)
        })
    }

    fn ensure_resident<'py>(&self, py: Python<'py>, id: i64) -> Awaitable<'py> {
        let owner = self.0.clone();
        future_into_py(py, async move {
            transaction(async move {
                let slot = owner.slot(id);
                let _gate = slot.gate.lock().await;
                owner.ensure(id, &slot).await;
                Ok(())
            })
            .await
            .map_err(rpc::error)
        })
    }

    fn restart<'py>(&self, py: Python<'py>, id: i64, instance_id: String) -> Awaitable<'py> {
        let owner = self.0.clone();
        future_into_py(py, async move {
            transaction(async move {
                let slot = owner.slot(id);
                let _gate = slot.gate.lock().await;
                let old = slot
                    .current()
                    .filter(|p| p.identity.instance_id == instance_id)
                    .ok_or_else(|| Status::aborted("账户进程已切换，请刷新连接详情"))?;
                old.stop.send_replace(Some(true));
                owner.start(id, &slot).await?;
                Ok(())
            })
            .await
            .map_err(|e| {
                if e.code() == Code::Aborted {
                    Busy::new_err(e.message().to_owned())
                } else {
                    rpc::error(e)
                }
            })
        })
    }

    fn stop_retired<'py>(&self, py: Python<'py>, id: i64) -> Awaitable<'py> {
        let owner = self.0.clone();
        future_into_py(py, async move {
            owner.stop(&owner.slot(id), true).await.map_err(rpc::error)
        })
    }

    fn shutdown<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let owner = self.0.clone();
        future_into_py(py, async move {
            transaction(owner.shutdown()).await.map_err(rpc::error)
        })
    }

    fn diagnose<'py>(&self, py: Python<'py>, id: i64, connect: bool) -> Awaitable<'py> {
        let owner = self.0.clone();
        future_into_py(py, async move {
            let process = owner.resolve(id, true).await.map_err(rpc::error)?;
            let identity = &process.identity;
            let mut data = json!({"account_id":id,"instance_id":identity.instance_id,"protocol":identity.protocol,"pid":process.pid});
            if connect {
                let reply: Connection = process
                    .call(
                        "Connect",
                        ConnectRequest {
                            force: true,
                            ..Default::default()
                        },
                        None,
                    )
                    .await
                    .map_err(rpc::error)?;
                data["ready"] = json!(reply.ready);
            }
            output(Ok(data))
        })
    }

    fn instance_id(&self, id: i64) -> Option<String> {
        self.0.current(id).map(|p| p.identity.instance_id.clone())
    }

    // 外部发行版可注册自己的 RPC。回放的资金和持仓属于原实例，不能跨实例继续。
    fn call_extension<'py>(
        &self,
        py: Python<'py>,
        id: i64,
        instance: String,
        path: String,
        data: Vec<u8>,
        timeout: f64,
    ) -> Awaitable<'py> {
        let process = self
            .0
            .current(id)
            .filter(|p| p.identity.instance_id == instance);
        future_into_py(py, async move {
            let p = process.ok_or_else(|| rpc::error(Status::unavailable("账户进程已切换")))?;
            p.unary(
                &path,
                data.into(),
                false,
                Some(duration(timeout).map_err(rpc::error)?),
            )
            .await
            .map(|b| b.to_vec())
            .map_err(rpc::error)
        })
    }

    fn update_config<'py>(
        &self,
        py: Python<'py>,
        id: i64,
        patch_json: Vec<u8>,
        timeout: f64,
    ) -> Awaitable<'py> {
        let owner = self.0.clone();
        future_into_py(py, async move {
            output(
                async {
                    let process = owner.resolve(id, true).await?;
                    let limit = Some(duration(timeout)?);
                    let receipt: ConfigReceipt = process
                        .call("UpdateConfig", ConfigUpdate { patch_json }, limit)
                        .await?;
                    let result: CommandResult = process.call("WaitConfig", receipt, limit).await?;
                    value(&result.result_json)
                }
                .await,
            )
        })
    }

    fn schedule_idle<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let owner = self.0.clone();
        future_into_py(py, async move {
            let ids = owner.resident_ids().await.map_err(rpc::error)?;
            let active = owner.running();
            if ids.iter().any(|id| !active.contains_key(id))
                || owner
                    .slots
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(id, slot)| slot.resident().is_some() && !active.contains_key(id))
            {
                return Ok(false);
            }
            let mut tasks = JoinSet::new();
            for process in active.into_values() {
                tasks.spawn(async move {
                    process
                        .call::<IdleWindow>("ScheduleIdle", Empty {}, Some(Duration::from_secs(2)))
                        .await
                        .is_ok_and(|v| v.idle)
                });
            }
            while let Some(result) = tasks.join_next().await {
                if !matches!(result, Ok(true)) {
                    return Ok(false);
                }
            }
            Ok(true)
        })
    }

    fn quota<'py>(&self, py: Python<'py>, id: i64) -> Awaitable<'py> {
        let owner = self.0.clone();
        future_into_py(py, async move {
            owner
                .quota
                .refresh(&owner, Some(id))
                .await
                .map_err(rpc::error)
        })
    }

    fn subscribe_quota<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let owner = self.0.clone();
        future_into_py(py, async move {
            owner.quota.subscribe(&owner).await.map_err(rpc::error)
        })
    }

    fn get_assets<'py>(&self, py: Python<'py>, account: Session) -> Awaitable<'py> {
        let process = self.0.existing(account);
        future_into_py(py, async move {
            output(
                async {
                    let reply: Assets = process?.call("GetAssets", Empty {}, DEFAULT).await?;
                    value(&reply.assets_json)
                }
                .await,
            )
        })
    }

    fn get_repair_trades<'py>(&self, py: Python<'py>, account: Session) -> Awaitable<'py> {
        let process = self.0.existing(account);
        future_into_py(py, async move {
            output(
                async {
                    let reply: Trades = process?.call("GetRepairTrades", Empty {}, DEFAULT).await?;
                    reply
                        .trades_json
                        .iter()
                        .map(|row| value(row))
                        .collect::<Result<Vec<_>>>()
                        .map(Value::Array)
                }
                .await,
            )
        })
    }

    fn get_income_statement<'py>(
        &self,
        py: Python<'py>,
        account: Session,
        day: String,
    ) -> Awaitable<'py> {
        let process = self.0.existing(account);
        future_into_py(py, async move {
            let reply: IncomeStatement = process
                .map_err(rpc::error)?
                .call("GetIncomeStatement", StatementDate { day }, DEFAULT)
                .await
                .map_err(rpc::error)?;
            Ok(reply.rows)
        })
    }

    fn get_settlement_info<'py>(
        &self,
        py: Python<'py>,
        account: Session,
        day: String,
    ) -> Awaitable<'py> {
        let process = self.0.existing(account);
        future_into_py(py, async move {
            output(
                async {
                    let reply: Settlement = process?
                        .call("GetSettlementInfo", StatementDate { day }, DEFAULT)
                        .await?;
                    value(&reply.statement_json)
                }
                .await,
            )
        })
    }

    fn get_valuation_quotes<'py>(
        &self,
        py: Python<'py>,
        account: Session,
        symbols: Vec<String>,
        timeout: f64,
    ) -> Awaitable<'py> {
        let process = self.0.existing(account);
        future_into_py(py, async move {
            output(
                async {
                    let reply: Quotes = process?
                        .call(
                            "GetValuationQuotes",
                            Symbols { symbols },
                            Some(duration(timeout)?),
                        )
                        .await?;
                    let mut quotes = json!({});
                    for (key, data) in reply.quotes_json {
                        quotes[key] = value(&data)?;
                    }
                    Ok(quotes)
                }
                .await,
            )
        })
    }

    fn get_instruments<'py>(
        &self,
        py: Python<'py>,
        account: Session,
        shared: bool,
        symbols: Vec<String>,
        timeout: f64,
        require_specs: bool,
        use_cache: bool,
        as_of: String,
    ) -> Awaitable<'py> {
        let catalog = self.0.catalog.clone();
        let demand = CatalogDemand {
            symbols,
            timeout: Some(timeout),
            require_specs,
            as_of,
            ..Default::default()
        };
        future_into_py(py, async move {
            let rows = catalog
                .query(account.0, account.1, shared, demand, use_cache)
                .await?;
            output(Ok(rows))
        })
    }

    fn get_product_instruments<'py>(
        &self,
        py: Python<'py>,
        account: Session,
        symbols: Vec<String>,
    ) -> Awaitable<'py> {
        let process = self.0.existing(account);
        future_into_py(py, async move {
            output(
                async {
                    let reply: Instruments = process?
                        .call(
                            "GetProductInstruments",
                            Symbols { symbols },
                            Some(Duration::from_secs(20)),
                        )
                        .await?;
                    reply
                        .rows
                        .iter()
                        .map(Instrument::wire)
                        .collect::<Result<Vec<_>>>()
                        .map(Value::Array)
                }
                .await,
            )
        })
    }

    fn get_signal_rates<'py>(
        &self,
        py: Python<'py>,
        account: Session,
        symbol: String,
    ) -> Awaitable<'py> {
        let process = self.0.existing(account);
        future_into_py(py, async move {
            output(
                async {
                    let reply: Rates = process?
                        .call("GetSignalRates", Symbol { symbol }, DEFAULT)
                        .await?;
                    value(&reply.rates_json)
                }
                .await,
            )
        })
    }

    fn stage_corrections<'py>(
        &self,
        py: Python<'py>,
        id: i64,
        reset: bool,
        data_json: Vec<u8>,
    ) -> Awaitable<'py> {
        let owner = self.0.clone();
        future_into_py(py, async move {
            let process = if reset {
                let Some(process) = owner.current(id) else {
                    return Ok(());
                };
                process
            } else {
                owner.resolve(id, true).await.map_err(rpc::error)?
            };
            process
                .call::<Empty>(
                    "StageCorrections",
                    HistoryRequest {
                        data_json,
                        ..Default::default()
                    },
                    DEFAULT,
                )
                .await
                .map_err(rpc::error)?;
            Ok(())
        })
    }

    #[pyo3(signature = (account, timeout, *, preview=false, trial=false, portfolio_id=0, draft_source=None, capture_output=false, long_leverage=None, short_leverage=None))]
    fn portfolio<'py>(
        &self,
        py: Python<'py>,
        account: Session,
        timeout: f64,
        preview: bool,
        trial: bool,
        portfolio_id: i64,
        draft_source: Option<String>,
        capture_output: bool,
        long_leverage: Option<f64>,
        short_leverage: Option<f64>,
    ) -> Awaitable<'py> {
        let owner = self.0.clone();
        future_into_py(py, async move {
            output(async {
                let process = if trial {owner.resolve(account.0,true).await?} else {owner.existing(account)?};
                let request = PortfolioRequest {portfolio_id, long_leverage,short_leverage,trial,capture_output,draft_source};
                let limit = Some(duration(timeout)?);
                let (portfolio, rows, error) = if preview {
                    let result: RebalancePlan = process.call("PlanRebalance",request,limit).await?;
                    let rows = if result.rows_json.is_empty(){json!([])}else{value(&result.rows_json)?};
                    (result.portfolio.unwrap_or_default(), rows, result.planning_error)
                } else {
                    (process.call::<Portfolio>("CalculatePortfolio",request,limit).await?, Value::Null,String::new())
                };
                let validation = portfolio.validation_error_json.as_deref().map(value).transpose()?;
                let quotes = if portfolio.reference_quotes_json.is_empty(){json!({})}else{value(&portfolio.reference_quotes_json)?};
                Ok(json!({"target":{"mode":portfolio.mode,"targets":portfolio.targets,"closed_symbols":portfolio.closed_symbols,
                    "reference_quotes":quotes},"rows":rows,"error":(!error.is_empty()).then_some(error),"output":portfolio.output,"validation_error":validation}))
            }.await)
        })
    }
}
