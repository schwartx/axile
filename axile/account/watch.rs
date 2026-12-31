//! 增量订阅只保留账户头和自己的读取进度，断订时一起释放。
mod assets;
mod estimate;
mod frames;
use super::{
    orders,
    pb::{AccountUpdate, Position, PositionDelta, RuntimeFrame, WatchRequest},
    server::Replies,
    Account, Error, Topic,
};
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
    channels: [watch::Sender<()>; Topic::ConditionalDetail as usize + 1],
    revision: AtomicU64,
    pending: Mutex<BTreeSet<&'static str>>,
    committed: Notify,
    selection: Mutex<estimate::Selection>,
}

impl Default for Topics {
    fn default() -> Self {
        Self {
            channels: std::array::from_fn(|_| watch::channel(()).0),
            revision: AtomicU64::new(0),
            pending: Mutex::default(),
            committed: Notify::new(),
            selection: Mutex::default(),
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
                let _ = account.estimate(&mut Rows::default());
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

// 每个读者只推进自己的游标。估值行使用账本版本，资产观测共享不可变的原始明细。
#[derive(Default)]
struct Rows {
    mark: axile_accounting::MarkCursor,
    assets: assets::Source,
    reset: bool,
    indices: Option<Vec<u32>>,
    generation: Option<u64>,
}

impl Rows {
    fn begin(&mut self, previous: axile_accounting::MarkCursor) {
        self.reset = !self.mark.continues(previous);
        self.indices = (!self.reset).then(Vec::new);
    }

    fn index(&mut self, i: usize) {
        if let Some(indices) = &mut self.indices {
            indices.push(i as u32);
        }
    }

    fn finish(&mut self, frame: &mut AccountUpdate, base_revision: u64) {
        if positions(frame).is_none()
            || frame
                .equity
                .as_ref()
                .and_then(|e| e.estimate.as_ref())
                .is_some_and(|e| e.status != "ok")
        {
            *self = Self::default();
        } else if let Some(indices) = self.indices.take() {
            // 所有行都变了时直接发全量，省下整列下标。
            let count = if frame.assets.is_some() {
                self.assets.len()
            } else {
                self.mark.visible()
            };
            if indices.len() < count {
                frame.position_delta = Some(PositionDelta {
                    base_revision,
                    indices,
                });
            }
        }
    }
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
        let mut rows=Rows::default();
        let incremental=request.position_deltas && matches!(topic,Topic::Assets|Topic::Estimate);
        while account.active() {
            let changed=reader.changed.as_mut().unwrap();
            changed.borrow_and_update();
            let args=request.clone();
            let ((mut frame,sequence,expiry),next)=account.blocking(move|a|{
                let frame=a.frame(args,&mut rows)?;
                Ok((frame,rows))
            }).await.map_err(Error::status)?;
            rows=next;
            if matches!(topic,Topic::Orders|Topic::Activity|Topic::Assets|Topic::Estimate)
                && frame.generation!=account.generation.load(Ordering::Acquire) {rows=Rows::default();continue;}
            // 上一帧只存账户头。非空变化行自然不相等，清仓到空行也要发布重置。
            // 导入附件或补入旧事件时，最大事件 ID 不变，仍需发布新的日志版本。
            if topic == Topic::Journal || previous.as_ref() != Some(&frame) || (incremental && rows.reset) {
                let sampled = account.clock.ms();
                let activity_time = frame.activity.as_ref().map(|_| account.clock.now()).unwrap_or_default();
                stamp(&mut frame,sampled,sequence,account.watch.revision.fetch_add(1,Ordering::Relaxed)+1,previous.is_none(),activity_time);
                if incremental {rows.finish(&mut frame,base_revision);}
                let bytes=packet(request_id,&frame);
                if incremental {
                    frame.position_delta=None;
                    if let Some(p)=positions(&mut frame){*p=Vec::new();}
                }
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
