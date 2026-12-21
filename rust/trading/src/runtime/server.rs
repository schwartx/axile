//! 同一个本地端点承载原生方法和 Python SDK 方法。只解析 Rust 实际消费的 protobuf。
use super::{
    bridge::{Bridge, Event},
    execution, pb,
    quota::QuotaStream,
    watch, AccountRuntime,
};
use http::{Request, Response};
use prost::{
    bytes::{Buf, BufMut},
    Message,
};
use pyo3::{exceptions::PyRuntimeError, prelude::*};
use std::{
    collections::HashSet, convert::Infallible, future::Future, pin::Pin, sync::Arc, thread,
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    runtime::Builder,
    sync::{mpsc, oneshot},
};
use tokio_stream::{wrappers::TcpListenerStream, Stream, StreamExt};
use tonic::{
    body::Body,
    codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder},
    server::Grpc,
    Status, Streaming,
};
use tower::service_fn;

pub(super) type Replies = Pin<Box<dyn Stream<Item = Result<Vec<u8>, Status>> + Send>>;

struct Endpoint {
    authorization: String,
    methods: HashSet<String>,
    account: i64,
    instance: String,
    database: String,
    gate: execution::Gate,
    quota: QuotaStream,
    bridge: Bridge,
}

impl Endpoint {
    async fn handle(self: Arc<Self>, req: Request<Body>) -> Result<Response<Body>, Infallible> {
        let token = req
            .headers()
            .get("authorization")
            .map_or(&[][..], |v| v.as_bytes());
        if !bool::from(token.ct_eq(self.authorization.as_bytes())) {
            return Ok(Status::unauthenticated("账户凭证无效").into_http());
        }
        let web = req
            .headers()
            .get("x-axile-transport")
            .is_some_and(|v| v == "websocket");
        let path = req.uri().path();
        if web && !self.methods.contains(path) {
            return Ok(Status::permission_denied("该操作仅限内部调用").into_http());
        }
        let method = path
            .strip_prefix("/axile.account.v1.AccountService/")
            .unwrap_or(path)
            .to_owned();
        let mut grpc = Grpc::new(Payload)
            .max_decoding_message_size(64 << 20)
            .max_encoding_message_size(64 << 20);
        if matches!(method.as_str(), "Watch" | "MirrorQuota" | "ShareCatalog") {
            let service = service_fn(move |request: tonic::Request<Streaming<Vec<u8>>>| {
                let input = request.into_inner();
                let result: Result<Replies, Status> = match method.as_str() {
                    "Watch" => Ok(watch::serve(self.bridge.clone(), web, input)),
                    "MirrorQuota" => self.quota.serve(self.account, self.instance.clone(), input),
                    _ => self
                        .bridge
                        .start("ShareCatalog", web, vec![], Some(input), None)
                        .map(|r| Box::pin(r) as Replies),
                };
                std::future::ready(result.map(tonic::Response::new))
            });
            Ok(grpc.streaming(service, req).await)
        } else {
            let service = service_fn(move |request: tonic::Request<Vec<u8>>| {
                let endpoint = self.clone();
                let method = method.clone();
                async move {
                    endpoint
                        .unary(&method, web, request.into_inner())
                        .await
                        .map(tonic::Response::new)
                }
            });
            Ok(grpc.unary(service, req).await)
        }
    }

    async fn unary(&self, method: &str, web: bool, data: Vec<u8>) -> Result<Vec<u8>, Status> {
        if method == "GetExecution" {
            let query = pb::ExecutionQuery::decode(data.as_slice())
                .map_err(|_| Status::invalid_argument("无效执行查询"))?;
            let (path, account) = (self.database.clone(), self.account);
            let row = tokio::task::spawn_blocking(move || {
                execution::lookup(&path, account, &query.execution_id)
            })
            .await
            .map_err(|_| Status::internal("读取执行失败"))?
            .map_err(|e| match e.code.as_str() {
                "ACCOUNT_CONFLICT" => Status::not_found("未找到对应账户记录"),
                "INVALID_REQUEST" => Status::invalid_argument("请求参数或账户身份无效"),
                _ => Status::internal("读取执行失败"),
            })?
            .ok_or_else(|| Status::not_found("未找到对应账户记录"))?;
            return Ok(row.encode_to_vec());
        }
        let (payload, command) = if method == "Execute" {
            let request = pb::ExecuteRequest::decode(data.as_slice())
                .map_err(|_| Status::invalid_argument("执行请求无效"))?;
            let command =
                execution::Command::new(request, web, self.account, &self.instance, &self.gate)
                    .map_err(Status::invalid_argument)?;
            if command.permit.is_none() {
                let path = self.database.clone();
                let receipt = tokio::task::spawn_blocking(move || command.retry(&path))
                    .await
                    .map_err(|_| Status::internal("读取执行失败"))??;
                return Ok(receipt.encode_to_vec());
            }
            (vec![], Some(command))
        } else {
            (data, None)
        };
        self.bridge
            .start(method, web, payload, None, command)?
            .next()
            .await
            .ok_or_else(|| Status::unavailable("账户已关闭"))?
    }
}

#[pyclass]
pub(super) struct Server {
    #[pyo3(get)]
    port: u16,
    events: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Event>>>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<Result<(), tonic::transport::Error>>>,
}

#[pymethods]
impl Server {
    fn receive<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let events = self.events.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            events
                .lock()
                .await
                .recv()
                .await
                .ok_or_else(|| PyRuntimeError::new_err("账户服务已退出"))
        })
    }

    fn stop(&mut self, py: Python<'_>) -> PyResult<()> {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(thread) = self.thread.take() {
            py.detach(|| thread.join())
                .map_err(|_| PyRuntimeError::new_err("账户服务异常退出"))?
                .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        }
        Ok(())
    }
}

pub(super) fn start(
    runtime: &AccountRuntime,
    database: String,
    token: String,
    methods: HashSet<String>,
    socket: Option<String>,
) -> PyResult<Server> {
    let (events, rx) = mpsc::unbounded_channel();
    let (stop, shutdown) = oneshot::channel();
    let endpoint = Arc::new(Endpoint {
        account: runtime.account_id,
        instance: runtime.instance.clone(),
        database,
        authorization: format!("Bearer {token}"),
        methods,
        gate: runtime.gate.clone(),
        quota: runtime.quota.clone(),
        bridge: Bridge::new(events),
    });
    let svc = service_fn(move |request| endpoint.clone().handle(request));
    // Python Future 完成通知可能等待 GIL，不能占用额度确认所在的 I/O 线程。
    let mut callbacks = Builder::new_multi_thread();
    callbacks.worker_threads(1).enable_all();
    pyo3_async_runtimes::tokio::init(callbacks);
    let io = Builder::new_current_thread().enable_all().build()?;
    let _entered = io.enter();
    let transport = tonic::transport::Server::builder()
        .http2_max_header_list_size(1 << 20)
        .max_connection_age_grace(Duration::from_millis(200));
    let signal = async {
        let _ = shutdown.await;
    };
    let serve: Pin<Box<dyn Future<Output = _> + Send>>;
    let port;
    #[cfg(unix)]
    let path = socket
        .as_deref()
        .and_then(|addr| addr.strip_prefix("unix:"))
        .map(str::to_owned);
    #[cfg(not(unix))]
    let path: Option<String> = None;
    if let Some(ref name) = path {
        #[cfg(unix)]
        {
            let listener = tokio::net::UnixListener::bind(name)?;
            let incoming = tokio_stream::wrappers::UnixListenerStream::new(listener);
            serve = Box::pin(transport.serve_with_incoming_shutdown(svc, incoming, signal));
            port = 1;
        }
        #[cfg(not(unix))]
        unreachable!();
    } else {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let incoming = TcpListenerStream::new(tokio::net::TcpListener::from_std(listener)?);
        serve = Box::pin(transport.serve_with_incoming_shutdown(svc, incoming, signal));
    }
    drop(_entered);
    let thread = thread::Builder::new()
        .name("account-grpc".into())
        .spawn(move || {
            let result = io.block_on(serve);
            if let Some(path) = path {
                let _ = std::fs::remove_file(path);
            }
            result
        })?;
    Ok(Server {
        port,
        events: Arc::new(tokio::sync::Mutex::new(rx)),
        stop: Some(stop),
        thread: Some(thread),
    })
}

struct Payload;

impl Codec for Payload {
    type Encode = Vec<u8>;
    type Decode = Vec<u8>;
    type Encoder = Self;
    type Decoder = Self;
    fn encoder(&mut self) -> Self {
        Self
    }
    fn decoder(&mut self) -> Self {
        Self
    }
}

impl Encoder for Payload {
    type Item = Vec<u8>;
    type Error = Status;
    fn encode(&mut self, data: Vec<u8>, output: &mut EncodeBuf<'_>) -> Result<(), Status> {
        output.put_slice(&data);
        Ok(())
    }
}

impl Decoder for Payload {
    type Item = Vec<u8>;
    type Error = Status;
    fn decode(&mut self, input: &mut DecodeBuf<'_>) -> Result<Option<Vec<u8>>, Status> {
        Ok(Some(input.copy_to_bytes(input.remaining()).to_vec()))
    }
}
