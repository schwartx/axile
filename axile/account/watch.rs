//! 每个读者保留上一份业务快照，比较时排除推送时间与序号。取消订阅直接丢弃该编号的旧读者和迟到帧。
mod estimate;
mod frames;
use super::{
    orders,
    pb::{AccountUpdate, Position, PositionDelta, RuntimeFrame, WatchRequest},
    server::Replies,
    Account, Error, Topic,
};
pub(super) use frames::display_fields;
use prost::Message;
use std::{
    collections::BTreeSet,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};
use tokio::sync::{watch, Notify};
use tokio_stream::{StreamExt, StreamMap, StreamNotifyClose};
use tonic::{Status, Streaming};

pub(super) struct Topics {
    channels: [watch::Sender<()>; Topic::Target as usize + 1],
    revision: AtomicU64,
    pending: Mutex<BTreeSet<&'static str>>,
    committed: Notify,
    equity_revision: Mutex<Option<u64>>,
}

impl Default for Topics {
    fn default() -> Self {
        Self {
            channels: std::array::from_fn(|_| watch::channel(()).0),
            revision: AtomicU64::new(0),
            pending: Mutex::default(),
            committed: Notify::new(),
            equity_revision: Mutex::default(),
        }
    }
}

impl Topics {
    fn estimating(&self) -> bool {
        self.channels[Topic::Estimate as usize].receiver_count() != 0
    }

    pub fn notify(&self, topic: Topic) {
        let channel = &self.channels[topic as usize];
        if channel.receiver_count() != 0 {
            channel.send_replace(());
        }
    }
    pub fn close(&self) {
        for channel in &self.channels {
            channel.send_replace(());
        }
        self.committed.notify_waiters();
    }
    fn invalidate(&self, source: &str) {
        use Topic::*;
        let topics: &[_] = match source {
            "account_analysis" => &[Performance],
            "account_cash_flow" => &[Performance, Flows],
            "execution_event" => &[Journal],
            "account_asset_snapshot" => &[Observation, Performance],
            "target_weight_snapshot" => &[Target],
            "executerecord" => &[Result, Activity, Orders, Target],
            _ => &[],
        };
        for topic in topics {
            self.notify(*topic);
        }
    }
    pub fn changed(&self, local: bool, source: &'static str) {
        if local {
            self.invalidate(source);
        }
        if matches!(
            source,
            "account_analysis"
                | "feed"
                | "notification_event"
                | "execution_event"
                | "system_notification_state"
        ) {
            self.pending.lock().unwrap().insert(source);
            self.committed.notify_one();
        }
    }
}

struct Reader {
    account: Arc<Account>,
    changed: Option<watch::Receiver<()>>,
    topic: Topic,
}
impl Drop for Reader {
    fn drop(&mut self) {
        self.changed.take();
        if self.topic == Topic::Estimate
            && self.account.plugin.manifest["select_equity"] == true
            && self.account.active()
            && !self.account.watch.estimating()
        {
            let account = self.account.clone();
            tokio::task::spawn_blocking(move || {
                let _ = account.estimate();
            });
        }
    }
}

fn committed(account: Arc<Account>) -> Replies {
    Box::pin(async_stream::try_stream! {
        yield RuntimeFrame{method:"ready".into(),..Default::default()}.encode_to_vec();
        while account.active(){
            account.watch.committed.notified().await;
            let sources=std::mem::take(&mut *account.watch.pending.lock().unwrap());
            for source in sources {
                yield RuntimeFrame{method:source.into(),..Default::default()}.encode_to_vec();
            }
        }
    })
}

fn stamp(
    frame: &mut super::pb::AccountUpdate,
    time: i64,
    seq: u64,
    revision: u64,
    reset: bool,
    activity_time: String,
) {
    frame.revision = revision;
    frame.reset = reset;
    if let Some(data) = &mut frame.connection {
        data.sampled_at_ms = time;
        data.sequence = seq;
        if let Some(market) = &mut data.market {
            market.sampled_at_ms = time;
        }
    }
    if let Some(data) = &mut frame.execution {
        data.sampled_at_ms = time;
    }
    if let Some(data) = &mut frame.equity {
        data.sampled_at_ms = time;
    }
    if let Some(data) = &mut frame.activity {
        data.sampled_at = activity_time;
    }
}

// AccountUpdate 和 RuntimeFrame.payload 共用输出缓冲区，直接写入字段 3 的长度前缀。
fn packet(request_id: u32, frame: &AccountUpdate) -> Vec<u8> {
    use prost::encoding::{encode_key, encode_varint, encoded_len_varint, WireType};
    let header = RuntimeFrame {
        request_id,
        ..Default::default()
    };
    let len = frame.encoded_len();
    let mut data =
        Vec::with_capacity(header.encoded_len() + 1 + encoded_len_varint(len as u64) + len);
    header.encode_raw(&mut data);
    encode_key(3, WireType::LengthDelimited, &mut data);
    encode_varint(len as u64, &mut data);
    frame.encode_raw(&mut data);
    data
}

fn positions(frame: &mut AccountUpdate) -> Option<&mut Vec<Position>> {
    if let Some(assets) = &mut frame.assets {
        return Some(&mut assets.positions);
    }
    Some(&mut frame.equity.as_mut()?.estimate.as_mut()?.positions)
}

// 只在同一连接代次、行数不变时按下标替换。行内容包括方向和品种，不依赖品种唯一。
fn encode_positions(
    request_id: u32,
    frame: &mut AccountUpdate,
    previous: Option<&mut AccountUpdate>,
    base_revision: u64,
) -> Vec<u8> {
    let prior =
        previous.filter(|p| p.generation == frame.generation && p.instance_id == frame.instance_id);
    let (Some(rows), Some(old)) = (positions(frame), prior.and_then(positions)) else {
        return packet(request_id, frame);
    };
    if rows.len() != old.len() || rows.is_empty() {
        return packet(request_id, frame);
    }
    let mut delta = PositionDelta {
        base_revision,
        indices: Vec::new(),
    };
    let mut saved = 0;
    for (i, (row, before)) in rows.iter().zip(old.iter()).enumerate() {
        if row == before {
            // 只计可确定省下的字节，避免为比较大小遍历每行的嵌套字段。
            saved += 2 + row.symbol.len() + row.direction.len();
        } else {
            delta.indices.push(i as u32);
        }
    }
    if saved <= prost::encoding::message::encoded_len(36, &delta) {
        return packet(request_id, frame);
    }
    // 移动变更行，编码后原位还原供下一帧比较，避免克隆字符串和扩展字段。
    let mut complete = std::mem::take(rows);
    *rows = delta
        .indices
        .iter()
        .map(|&i| std::mem::take(&mut complete[i as usize]))
        .collect();
    frame.position_delta = Some(delta);
    let bytes = packet(request_id, frame);
    let delta = frame.position_delta.take().unwrap();
    let rows = positions(frame).unwrap();
    for (i, row) in delta.indices.into_iter().zip(rows.drain(..)) {
        complete[i as usize] = row;
    }
    *rows = complete;
    bytes
}

fn subscribe(account: Arc<Account>, request_id: u32, payload: prost::bytes::Bytes) -> Replies {
    Box::pin(async_stream::try_stream! {
        let invalid=||Status::invalid_argument("无效的订阅主题或筛选范围");
        let request=WatchRequest::decode(payload).map_err(|_|invalid())?;
        let topic=request.topic();
        if topic==Topic::Unspecified || if topic==Topic::Activity {
            !orders::valid_symbol(&request.activity_symbol) || request.activity_limit>500
        }else{request.activity_limit!=0 || !request.activity_symbol.is_empty()} {
            Err(invalid())?;
        }
        let mut reader=Reader{changed:Some(account.watch.channels[topic as usize].subscribe()),topic,account:account.clone()};
        let mut previous: Option<AccountUpdate> = None;
        let mut base_revision = 0;
        while account.active() {
            let changed=reader.changed.as_mut().unwrap();
            changed.borrow_and_update();
            let args=request.clone();
            let (mut frame,sequence,expiry)=account.blocking(move|a|a.frame(args)).await.map_err(Error::status)?;
            if matches!(topic,Topic::Orders|Topic::Activity|Topic::Assets|Topic::Estimate)
                && frame.generation!=account.generation.load(Ordering::Acquire) {continue;}
            if previous.as_ref() != Some(&frame) {
                let sampled = account.clock.ms();
                let activity_time = frame.activity.as_ref().map(|_| account.clock.now()).unwrap_or_default();
                stamp(&mut frame,sampled,sequence,account.watch.revision.fetch_add(1,Ordering::Relaxed)+1,previous.is_none(),activity_time);
                let bytes = if request.position_deltas {
                    encode_positions(request_id, &mut frame, previous.as_mut(), base_revision)
                } else {
                    packet(request_id, &frame)
                };
                base_revision = frame.revision;
                stamp(&mut frame,0,0,0,false,String::new());
                previous = Some(frame);
                yield bytes;
            }
            if !account.active(){break;}
            tokio::select!{
                _=changed.changed()=>(),
                _=account.clock.wait_until(expiry.unwrap_or_default()),if expiry.is_some()=>(),
            }
        }
    })
}

enum Event {
    Input(Result<Option<prost::bytes::Bytes>, Status>),
    Update(u32, Option<Result<Vec<u8>, Status>>),
}
pub(super) fn serve(
    account: Arc<Account>,
    web: bool,
    mut input: Streaming<prost::bytes::Bytes>,
) -> Replies {
    Box::pin(async_stream::try_stream! {
        if web {account.blocking(|a|a.current()).await.map_err(Error::status)?;}
        let mut readers=StreamMap::new();
        while account.active(){
            let event=tokio::select!{
                request=input.message()=>Event::Input(request),
                Some((key,item))=readers.next(),if !readers.is_empty()=>Event::Update(key,item),
            };
            match event {
                Event::Input(request)=>{
                    let Some(data)=request? else {break;};
                    let frame=RuntimeFrame::decode(data).map_err(|_|Status::invalid_argument("无效订阅帧"))?;
                    let key=frame.request_id;
                    let stream=if key==0 {
                        if frame.method!="ready" {account.watch.invalidate(&frame.method);continue;}
                        if readers.contains_key(&key){continue;}
                        committed(account.clone())
                    }else{
                        readers.remove(&key);
                        let Some(payload)=frame.payload else{continue;};
                        subscribe(account.clone(),key,payload)
                    };
                    readers.insert(key,StreamNotifyClose::new(stream));
                }
                Event::Update(key,item)=>{
                    let Some(item)=item else{break;};
                    match item {
                        Ok(data) => yield data,
                        Err(status) => {
                            readers.remove(&key);
                            yield RuntimeFrame { request_id:key, status:status.code() as u32, ..Default::default() }.encode_to_vec();
                        }
                    }
                }
            }
        }
    })
}
