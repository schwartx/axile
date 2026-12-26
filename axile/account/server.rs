//! gRPC I/O 线程不持有 GIL，独立处理本机请求和订阅。
use super::Error;
use super::{service, watch, Account};
use http::{Request, Response};
use prost::bytes::{Buf, BufMut, Bytes};
use std::{convert::Infallible, future::Future, pin::Pin, sync::Arc, thread, time::Duration};
use subtle::ConstantTimeEq;
use tokio::{runtime::Builder, sync::oneshot};
use tokio_stream::{wrappers::TcpListenerStream, Stream};
use tonic::{
    body::Body,
    codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder},
    server::Grpc,
    Status, Streaming,
};
use tower::service_fn;

pub(super) type Replies = Pin<Box<dyn Stream<Item = Result<Vec<u8>, Status>> + Send>>;

const WEB: &[&str] = include!(concat!(env!("OUT_DIR"), "/web.rs"));

struct Endpoint {
    authorization: String,
    account: Arc<Account>,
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
        let Some(method) = req
            .uri()
            .path()
            .strip_prefix("/axile.account.v1.AccountService/")
        else {
            return Ok(Status::unimplemented("未知账户方法").into_http());
        };
        if web && !WEB.contains(&method) {
            return Ok(Status::permission_denied("该操作仅限内部调用").into_http());
        }
        let method = method.to_owned();
        let account = self.account.clone();
        let mut grpc = Grpc::new(Payload)
            .max_decoding_message_size(64 << 20)
            .max_encoding_message_size(64 << 20);
        if method == "MirrorQuota" {
            let service = service_fn(move |_: tonic::Request<Bytes>| {
                let stream = account.quota.serve();
                std::future::ready(Ok::<_, Status>(tonic::Response::new(stream)))
            });
            Ok(grpc.server_streaming(service, req).await)
        } else if matches!(method.as_str(), "Watch" | "QuerySignalParameters") {
            let service = service_fn(move |request: tonic::Request<Streaming<Bytes>>| {
                let input = request.into_inner();
                let result: Result<Replies, Status> = match method.as_str() {
                    "Watch" => Ok(watch::serve(account.clone(), web, input)),
                    _ => super::signal::serve(account.clone(), input),
                };
                std::future::ready(result.map(tonic::Response::new))
            });
            Ok(grpc.streaming(service, req).await)
        } else {
            let identify = method == "Identify";
            let service = service_fn(move |request: tonic::Request<Bytes>| {
                let account = account.clone();
                let method = method.clone();
                async move {
                    use super::trace::Operation;
                    let op = Operation::method(&method).map(|kind| {
                        let run = request
                            .metadata()
                            .get("x-axile-run")
                            .and_then(|s| s.to_str().ok())
                            .filter(|run| uuid::Uuid::parse_str(run).is_ok())
                            .map(str::to_owned)
                            .unwrap_or_else(super::id);
                        Operation::new(account.account_id, run, kind)
                    });
                    let call = async move {
                        if Operation::method(&method).is_some() {
                            // @trace $账户操作
                            trace!(method);
                        }
                        let result =
                            service::unary(account, method, web, request.into_inner()).await;
                        if Operation::current().is_some() {
                            trace!(code = result.as_ref().err().map(tonic::Status::code));
                        }
                        result.map(tonic::Response::new)
                    };
                    if let Some(op) = op {
                        let mut result = op.scope(call).await;
                        if op.incomplete() {
                            let metadata = match &mut result {
                                Ok(reply) => reply.metadata_mut(),
                                Err(status) => status.metadata_mut(),
                            };
                            metadata.insert(
                                Operation::GAP_HEADER,
                                tonic::metadata::MetadataValue::from_static("true"),
                            );
                        }
                        result
                    } else {
                        call.await
                    }
                }
            });
            let mut response = grpc.unary(service, req).await;
            if identify {
                for (name, value) in super::trace::stats() {
                    let key = format!("x-axile-trace-{}", name.replace('_', "-"));
                    if let Ok(header) = http::HeaderName::try_from(key) {
                        response.headers_mut().insert(header, value.into());
                    }
                }
            }
            Ok(response)
        }
    }
}

pub(super) struct Server {
    pub port: u16,
    stop: oneshot::Sender<()>,
    thread: thread::JoinHandle<Result<(), tonic::transport::Error>>,
}

impl Server {
    pub async fn stop(self) -> super::Result<()> {
        let _ = self.stop.send(());
        tokio::task::spawn_blocking(move || self.thread.join())
            .await
            .map_err(|e| Error::internal(e.to_string()))?
            .map_err(|_| Error::internal("账户服务异常退出"))?
            .map_err(|e| Error::internal(e.to_string()))
    }
}

pub(super) fn start(
    account: Arc<Account>,
    token: String,
    socket: Option<String>,
) -> super::Result<Server> {
    let (stop, shutdown) = oneshot::channel();
    let endpoint = Arc::new(Endpoint {
        account: account.clone(),
        authorization: format!("Bearer {token}"),
    });
    let svc = service_fn(move |request| endpoint.clone().handle(request));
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
            account.stop(true);
            if let Some(path) = path {
                let _ = std::fs::remove_file(path);
            }
            result
        })?;
    Ok(Server { port, stop, thread })
}

struct Payload;

impl Codec for Payload {
    type Encode = Vec<u8>;
    type Decode = Bytes;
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
    type Item = Bytes;
    type Error = Status;
    fn decode(&mut self, input: &mut DecodeBuf<'_>) -> Result<Option<Bytes>, Status> {
        Ok(Some(input.copy_to_bytes(input.remaining())))
    }
}
