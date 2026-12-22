use super::super::proxy::RuntimeSocket;
use super::{App, Error, Result, Service};
use crate::pb::ConfigUpdate;
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket},
        State, WebSocketUpgrade,
    },
    http::{header, HeaderMap, Uri},
    response::Response,
};
use prost::Message as _;
use serde_json::{json, Value};
use tonic::Code;

// 这些字段没有依赖 Broker、旧配置或用户代码的规范化规则。
// 混合提交要交给同一个模型整体校验，不能拆开保存。
fn plain_patch(value: &Value) -> bool {
    value.as_object().is_some_and(|patch| {
        patch.iter().all(|(key, v)| match key.as_str() {
            "is_started" | "replay_recording_enabled" => v.is_boolean(),
            "name" | "brokerage" => v.is_string(),
            "remark" => v.is_null() || v.is_string(),
            "portfolio_id" => v.is_null() || v.as_i64().is_some_and(|id| id > 0),
            "execution_timeout" | "clear_timeout" => v.as_i64().is_some_and(|n| n > 0),
            _ => false,
        })
    })
}

impl Service {
    pub(in crate::supervisor) async fn validate_update(
        &self,
        id: i64,
        data: Vec<u8>,
    ) -> std::result::Result<Vec<u8>, Code> {
        let mut request =
            ConfigUpdate::decode(data.as_slice()).map_err(|_| Code::InvalidArgument)?;
        let current = self
            .account(id)
            .await
            .map_err(|error| match error.0.as_u16() {
                404 => Code::NotFound,
                _ => Code::Internal,
            })?;
        if !current["archived_at"].is_null() {
            return Err(Code::NotFound);
        }
        request.patch_json = match serde_json::from_slice::<Value>(&request.patch_json) {
            Ok(patch) if plain_patch(&patch) => return Ok(data),
            Ok(patch) => {
                let mut prepared = self
                    .python
                    .bytes(
                        "account_lifecycle.prepare_update",
                        json!({"source":current,"values":patch}),
                    )
                    .await
                    .map_err(|_| Code::InvalidArgument)?;
                if patch.get("execution_notification_code").is_some() {
                    let mut values: Value =
                        serde_json::from_slice(&prepared).map_err(|_| Code::Internal)?;
                    self.requirements.register(&mut values);
                    prepared = values.to_string().into_bytes();
                }
                prepared
            }
            Err(error) => json!({"_error":error.to_string()}).to_string().into_bytes(),
        };
        Ok(request.encode_to_vec())
    }
}

pub(super) fn check_origin(headers: &HeaderMap) -> Result<()> {
    if let Some(origin) = headers.get(header::ORIGIN) {
        let uri = origin.to_str().ok().and_then(|s| s.parse::<Uri>().ok());
        let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
        let authority = uri.as_ref().and_then(Uri::authority).map(|a| a.as_str());
        if authority.is_none() || authority != host {
            return Err(Error::new(403, "禁止跨站 WebSocket 连接"));
        }
    }
    Ok(())
}

pub(super) async fn runtime(
    State(app): State<App>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response> {
    check_origin(&headers)?;
    let socket = RuntimeSocket::new(app.manager()?.clone());
    Ok(ws
        .max_message_size((4 << 20) + 128)
        .on_upgrade(move |ws| relay(app, socket, ws)))
}

async fn relay(app: App, channel: RuntimeSocket, mut ws: WebSocket) {
    loop {
        let outgoing = tokio::select! {
            _ = app.stop.cancelled() => break,
            response = channel.next() => Message::Binary(response.into()),
            incoming = ws.recv() => match incoming {
                Some(Ok(Message::Binary(data))) if data.is_empty() => Message::Binary(data),
                Some(Ok(Message::Binary(data))) => {
                    let Some(code) = channel.receive(&data, app.clone()) else {continue};
                    Message::Close(Some(CloseFrame{code,reason:Default::default()}))
                }
                Some(Ok(Message::Text(_))) => Message::Close(Some(CloseFrame{code:1003,reason:Default::default()})),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                _ => break,
            },
        };
        let closing = matches!(outgoing, Message::Close(_));
        tokio::select! {
            _ = app.stop.cancelled() => break,
            result = ws.send(outgoing) => if closing || result.is_err() { break; },
        }
    }
}
