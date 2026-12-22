use super::super::proxy::RuntimeSocket;
use super::{App, Error, Result};
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket},
        State, WebSocketUpgrade,
    },
    http::{header, HeaderMap, Uri},
    response::Response,
};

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
                    let Some(code) = channel.receive(&data) else {continue};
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
