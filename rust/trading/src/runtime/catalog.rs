//! 目录只有一个上行流。每次只允许一个请求在途，取消后整流作废，迟到响应不能复用。
use super::{
    pb::{CatalogDemand, CatalogReply},
    server::Replies,
    Error, Result,
};
use prost::Message;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tonic::{Status, Streaming};

struct Request {
    demand: CatalogDemand,
    reply: oneshot::Sender<CatalogReply>,
}

pub(crate) struct Catalog {
    identity: Mutex<CatalogDemand>,
    link: watch::Sender<Option<mpsc::Sender<Request>>>,
    priority: Notify,
}

impl Default for Catalog {
    fn default() -> Self {
        Self {
            identity: Mutex::default(),
            link: watch::channel(None).0,
            priority: Notify::new(),
        }
    }
}

struct Connection(Arc<super::Account>);
impl Drop for Connection {
    fn drop(&mut self) {
        self.0.catalog.link.send_replace(None);
    }
}

impl Catalog {
    pub fn enabled(&self, value: bool) {
        let mut source = self.identity.lock().unwrap();
        if source.enabled != value {
            source.enabled = value;
            self.refresh();
        }
    }
    pub fn last_execution(&self, at: String) {
        self.identity.lock().unwrap().last_execution = at;
        self.refresh();
    }
    pub fn preheat(&self, session: String) {
        self.identity.lock().unwrap().preheat_session = session;
        self.refresh();
    }
    pub fn refresh(&self) {
        self.priority.notify_one();
    }
    pub fn bind(&self, epoch: String, broker: String) {
        let mut source = self.identity.lock().unwrap();
        source.source_epoch = epoch;
        source.broker_type = broker;
    }
    pub fn connected(&self) -> bool {
        self.link.borrow().is_some()
    }

    fn identify(&self, demand: &mut CatalogDemand) {
        let mut source = self.identity.lock().unwrap();
        if demand.symbols.is_empty() { demand.preheat_session = std::mem::take(&mut source.preheat_session); }
        demand.enabled = source.enabled;
        demand.last_execution.clone_from(&source.last_execution);
        demand.source_epoch.clone_from(&source.source_epoch);
        demand.broker_type.clone_from(&source.broker_type);
    }

    pub async fn request(&self, demand: CatalogDemand) -> Result<CatalogReply> {
        let unavailable = || Error::unavailable("合约目录连接已结束");
        let mut stream = self.link.subscribe();
        let sender = tokio::time::timeout(Duration::from_secs(5), stream.wait_for(Option::is_some))
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| unavailable())?
            .as_ref()
            .unwrap()
            .clone();
        let (reply, rx) = oneshot::channel();
        sender
            .send(Request { demand, reply })
            .await
            .map_err(|_| unavailable())?;
        rx.await.map_err(|_| unavailable())
    }

    pub(super) fn serve(
        account: Arc<super::Account>,
        mut input: Streaming<Vec<u8>>,
    ) -> std::result::Result<Replies, Status> {
        let (sender, mut pending) = mpsc::channel(1);
        if !account.catalog.link.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(sender);
            true
        }) {
            return Err(Status::already_exists("目录已有订阅"));
        }
        let connection = Connection(account);
        Ok(Box::pin(async_stream::try_stream! {
            let catalog=&connection.0.catalog;
            let mut initial=true;
            loop {
                let request=if initial {initial=false;None} else {
                    tokio::select!{
                        Some(request)=pending.recv()=>Some(request),
                        _=catalog.priority.notified()=>{
                            if catalog.identity.lock().unwrap().source_epoch.is_empty(){continue;}
                            None
                        }
                        _=input.message()=>break,
                    }
                };
                let (mut demand,mut response)=match request {
                    Some(r) if r.reply.is_closed()=>continue,
                    Some(r)=>(r.demand,Some(r.reply)),
                    None=>(CatalogDemand::default(),None),
                };
                catalog.identify(&mut demand);
                demand.as_of=super::clock::local(connection.0.clock.time_us()).format("%Y%m%d").to_string();
                yield demand.encode_to_vec();
                let data=if let Some(tx)=&mut response {
                    tokio::select!{r=input.message()=>r,_=tx.closed()=>break}
                }else{
                    tokio::time::timeout(Duration::from_secs(5),input.message()).await
                        .map_err(|_|Status::deadline_exceeded("目录注册超时"))?
                };
                let Some(data)=data? else{break};
                let reply=CatalogReply::decode(data.as_slice()).map_err(|_|Status::invalid_argument("无效目录回执"))?;
                if let Some(tx)=response{let _=tx.send(reply);}
            }
            drop(connection);
        }))
    }
}
