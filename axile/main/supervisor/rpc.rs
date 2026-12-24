//! 仅连接握手给出的本机端点。普通请求原样传递 protobuf，只解析主管消费的消息。
use std::time::Duration;

use http::uri::PathAndQuery;
use prost::bytes::{Buf, BufMut, Bytes};
use pyo3::{exceptions::PyException, prelude::*};
use tokio::time::sleep;
use tokio_stream::Stream;
use tonic::client::Grpc;
use tonic::codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder};
use tonic::metadata::{Ascii, MetadataValue};
use tonic::transport::{Channel, Endpoint};
use tonic::{Request, Status, Streaming};

pyo3::create_exception!(_core, RpcError, PyException);

pub(super) fn error(status: Status) -> PyErr {
    let detail = crate::pb::error_details(&status);
    RpcError::new_err((
        status.code() as i32,
        status.message().to_owned(),
        detail.map(|v| serde_json::to_vec(&v).unwrap()),
    ))
}

struct Raw;
impl Codec for Raw {
    type Encode = Bytes;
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
impl Encoder for Raw {
    type Item = Bytes;
    type Error = Status;
    fn encode(&mut self, item: Bytes, dst: &mut EncodeBuf<'_>) -> Result<(), Status> {
        dst.put(item);
        Ok(())
    }
}
impl Decoder for Raw {
    type Item = Bytes;
    type Error = Status;
    fn decode(&mut self, src: &mut DecodeBuf<'_>) -> Result<Option<Bytes>, Status> {
        Ok(Some(src.copy_to_bytes(src.remaining())))
    }
}

#[derive(Clone)]
pub(super) struct Client {
    channel: Channel,
    token: MetadataValue<Ascii>,
}

impl Client {
    pub async fn connect(endpoint: String, token: &str) -> Result<Self, tonic::transport::Error> {
        let channel = Endpoint::from_shared(endpoint)?
            .http2_max_header_list_size(1 << 20)
            .connect()
            .await?;
        let mut token = MetadataValue::try_from(format!("Bearer {token}")).expect("urlsafe token");
        token.set_sensitive(true);
        Ok(Self { channel, token })
    }

    async fn ready(&self) -> Result<Grpc<Channel>, Status> {
        let mut client = Grpc::new(self.channel.clone())
            .max_decoding_message_size(64 << 20)
            .max_encoding_message_size(64 << 20);
        client
            .ready()
            .await
            .map_err(|_| Status::unavailable("账户通道已关闭"))?;
        Ok(client)
    }

    fn request<T>(&self, data: T, web: bool) -> Request<T> {
        let mut request = Request::new(data);
        request
            .metadata_mut()
            .insert("authorization", self.token.clone());
        if let Some(id) = crate::runtime::trace::Operation::current()
            .and_then(|op| MetadataValue::try_from(op.id()).ok())
        {
            request.metadata_mut().insert("x-axile-run", id);
        }
        if web {
            request
                .metadata_mut()
                .insert("x-axile-transport", MetadataValue::from_static("websocket"));
        }
        request
    }

    pub async fn unary(
        &self,
        path: &str,
        payload: Bytes,
        web: bool,
        limit: Option<Duration>,
    ) -> Result<Bytes, Status> {
        let path = path
            .parse()
            .map_err(|_| Status::invalid_argument("无效 RPC 路径"))?;
        let mut request = self.request(payload, web);
        if let Some(limit) = limit {
            request.set_timeout(limit);
        }
        let call = async { self.ready().await?.unary(request, path, Raw).await };
        let mut response = match limit {
            // tonic 的通道计时器会把本机超时报告成 CANCELLED，优先交付调用方的截止时间。
            Some(limit) => tokio::select! {
                biased;
                _ = sleep(limit) => return Err(Status::deadline_exceeded("账户请求超时")),
                result = call => result,
            },
            None => call.await,
        };
        use crate::runtime::trace::Operation;
        let metadata = match &mut response {
            Ok(reply) => reply.metadata_mut(),
            Err(status) => status.metadata_mut(),
        };
        if metadata.remove(Operation::GAP_HEADER).is_some() {
            Operation::child_lost();
        }
        Ok(response?.into_inner())
    }

    pub async fn mirror_quota(&self) -> Result<Streaming<Bytes>, Status> {
        self.ready()
            .await?
            .server_streaming(
                self.request(Bytes::new(), false),
                PathAndQuery::from_static("/axile.account.v1.AccountService/MirrorQuota"),
                Raw,
            )
            .await
            .map(|response| response.into_inner())
    }

    pub async fn stream(
        &self,
        path: &'static str,
        data: impl Stream<Item = Bytes> + Send + 'static,
        web: bool,
    ) -> Result<Streaming<Bytes>, Status> {
        self.ready()
            .await?
            .streaming(
                self.request(data, web),
                PathAndQuery::from_static(path),
                Raw,
            )
            .await
            .map(|response| response.into_inner())
    }
}
