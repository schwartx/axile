//! 每个读者保留上一份业务快照，比较时排除推送时间与序号。取消订阅直接丢弃该编号的旧读者和迟到帧。
mod estimate;
mod frames;
use super::{
    orders,
    pb::{RuntimeFrame, WatchRequest},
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

fn subscribe(account: Arc<Account>, payload: prost::bytes::Bytes) -> Replies {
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
        let mut previous=None;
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
                let bytes = frame.encode_to_vec();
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
                        subscribe(account.clone(),payload)
                    };
                    readers.insert(key,StreamNotifyClose::new(stream));
                }
                Event::Update(key,item)=>{
                    let Some(item)=item else{break;};
                    let mut frame=RuntimeFrame{request_id:key,..Default::default()};
                    match item{
                        Ok(data) if key==0=>{yield data;continue;}
                        Ok(data)=>frame.payload=Some(data.into()),
                        Err(status)=>{readers.remove(&key);frame.status=status.code() as u32;}
                    }
                    yield frame.encode_to_vec();
                }
            }
        }
    })
}
