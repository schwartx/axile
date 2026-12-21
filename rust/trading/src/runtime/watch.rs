//! 编号仅在流内生效。替换或移除读者时直接丢弃旧接收端，迟到帧不会发给新订阅。
use super::{bridge::Bridge, pb::RuntimeFrame, server::Replies};
use prost::Message;
use tokio_stream::{StreamExt, StreamMap, StreamNotifyClose};
use tonic::{Status, Streaming};

enum Event {
    Input(Result<Option<Vec<u8>>, Status>),
    Update(u32, Option<Result<Vec<u8>, Status>>),
}

pub(super) fn serve(bridge: Bridge, web: bool, mut input: Streaming<Vec<u8>>) -> Replies {
    Box::pin(async_stream::try_stream! {
        if web {
            bridge.start("Watch", true, vec![], None, None)?.next().await
                .ok_or_else(|| Status::unavailable("账户已关闭"))??;
        }
        let mut readers = StreamMap::new();
        loop {
            let event = tokio::select! {
                request = input.message() => Event::Input(request),
                Some((key, item)) = readers.next(), if !readers.is_empty() => Event::Update(key, item),
            };
            match event {
                Event::Input(request) => {
                    let Some(data) = request? else { break };
                    let frame = RuntimeFrame::decode(data.as_slice())
                        .map_err(|_| Status::invalid_argument("无效订阅帧"))?;
                    let key = frame.request_id;
                    if key == 0 {
                        if frame.method != "ready" {
                            bridge.start("Watch", false, data, None, None)?.next().await;
                            continue;
                        }
                        if readers.contains_key(&key) { continue; }
                    } else {
                        readers.remove(&key);
                        if frame.payload.is_none() { continue; }
                    }
                    let replies = bridge.start("Watch", false, data, None, None)?;
                    readers.insert(key, StreamNotifyClose::new(replies));
                }
                Event::Update(key, item) => {
                    let Some(item) = item else { break };
                    let mut frame = RuntimeFrame { request_id: key, ..Default::default() };
                    match item {
                        Ok(data) if key == 0 => {
                            yield data;
                            continue;
                        }
                        Ok(data) => frame.payload = Some(data),
                        Err(status) => {
                            readers.remove(&key);
                            frame.status = status.code() as u32;
                        }
                    }
                    yield frame.encode_to_vec();
                }
            }
        }
    })
}
