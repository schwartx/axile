//! 账户的阻塞工作线程推进引擎。插件只接收命令和完成通知，不参与定时和额度调度。
use super::{assets::PyAssets,algorithm::Algorithm,executor::Executor,planning::{Inputs,PreparedExecution},Control};
use crate::runtime::{Account,Error,Result,quota::{counters::Counters,session::Session}};
use axile_accounting::engine::{Action,Command,Failure,Reply};
use serde_json::Value;
use std::sync::{Arc,Mutex};
use tokio::task::JoinSet;

pub(crate) enum Response {
    Success(Reply),
    Failed(Error,Failure),
    Fatal(Error),
}
pub(crate) struct Run {
    pub key:String,
    pub engine:Arc<Executor>,
    pub inputs:Inputs,
    pub control:Arc<Control>,
    pub session:Session,
    completed: Mutex<Vec<(Arc<Command>,Response)>>,
}
impl Run {
    pub fn complete(&self,cmd:Arc<Command>,reply:Response){
        self.completed.lock().unwrap().push((cmd,reply));
        self.control.wake.notify_one();
    }
    pub fn checkpoint(&self)->Result<()>{
        self.engine.ledger.read(|book|self.control.checkpoint(book.interruption()))
    }
    fn respond(&self,cmd:&Command,response:Response)->Result<()>{
        let mut driver=self.engine.driver.lock().unwrap();
        let mut book=self.engine.ledger.lock();
        let mut risk=self.engine.risk.lock().unwrap();
        let launch=matches!(cmd.action,Action::Launch);
        let reply=match response{
            Response::Success(reply)=>reply,
            Response::Fatal(e)=>return Err(e),
            Response::Failed(error,failure)=>{
                if let Some(stop)=error.details.get("termination"){
                    if matches!(cmd.action,Action::Stop(..)|Action::Cleanup(_))||book.execution()!=Some(&self.key){return Err(error);}
                    driver.stop_engine(&self.key,stop["mode"]=="cancel_pending")?;
                    if launch{return Ok(());}
                }else if matches!(cmd.action,Action::Plan(_)|Action::CheckOrders|Action::QueryOrders|Action::Subscribe(_)|Action::Stop(..)){
                    return Err(error);
                }
                Reply{failure:Some(failure),..Default::default()}
            }
        };
        if launch{driver.strategy_finished(&self.key,cmd.leg,reply.failure)?;}
        else {
            if book.execution()!=Some(&self.key){self.control.checkpoint(book.interruption())?;}
            driver.respond(&mut book,&mut risk.0,&self.key,cmd,reply,self.control.clock.monotonic())?;
        }
        Ok(())
    }
    fn advance(&self)->Result<axile_accounting::engine::Batch>{
        let mut driver=self.engine.driver.lock().unwrap();
        let mut book=self.engine.ledger.lock();
        if book.execution()!=Some(&self.key){
            self.control.checkpoint(book.interruption())?;
            return Err(Error::unavailable("执行账本已切换"));
        }
        let mut risk=self.engine.risk.lock().unwrap();
        if let Some(cancel)=self.control.stop_requested(book.interruption()){
            driver.stop_engine(&self.key,cancel)?;
            risk.wake();
        }
        let clock=&self.control.clock;
        let ms=clock.ms();
        let batch=driver.advance(&mut book,&mut risk.0,&self.key,clock.monotonic(),ms)?;
        if let Some(event)=risk.0.quota.next(ms).and_then(|id|risk.2.get(&id)){event.notify_one();}
        Ok(batch)
    }
    fn discard(&self,ticket:u64){
        let mut driver=self.engine.driver.lock().unwrap();
        let mut risk=self.engine.risk.lock().unwrap();
        let next=driver.discard_operation(&mut risk.0,ticket,self.control.clock.ms());
        risk.signal(next);
    }
    async fn process(&self,account:&Account,algorithm:&Arc<Algorithm>,workers:&mut JoinSet<(Arc<Command>,Response)>)->Result<()>{
        loop{
            let replies=std::mem::take(&mut *self.completed.lock().unwrap());
            for (cmd,reply) in replies{self.respond(&cmd,reply)?;}
            while let Some(done)=workers.try_join_next(){
                let (cmd,reply)=done?;
                self.discard(cmd.ticket);
                self.respond(&cmd,reply)?;
            }
            let batch=self.advance()?;
            if !batch.completed.is_empty(){algorithm.deliver(batch.completed)?;}
            for cmd in batch.commands{
                let cmd=Arc::new(cmd);
                if matches!(cmd.action,Action::Launch){algorithm.launch(cmd)?;}
                else{
                    if matches!(cmd.action,Action::Subscribe(_)){account.progress(&self.key,"executing");}
                    let algorithm=algorithm.clone();
                    workers.spawn_blocking(move||{let reply=algorithm.perform(cmd.clone());(cmd,reply)});
                }
            }
            if batch.finished{return Ok(());}
            tokio::select!{
                done=workers.join_next(),if !workers.is_empty()=>{
                    let (cmd,reply)=done.unwrap()?;
                    self.discard(cmd.ticket);
                    self.respond(&cmd,reply)?;
                }
                _=Counters::wait(&self.control.wake,&self.control.clock,batch.wake)=>()
            }
        }
    }
}

pub(crate) fn drive(account:&Account,key:&str,control:Arc<Control>,mut plan:PreparedExecution,facts:&Value,trigger:&str,snapshot:pyo3::Py<PyAssets>)->Result<Value>{
    let session=account.risk.primary().ok_or_else(||Error::internal("缺少账户额度"))?;
    let limit = account.descriptor()["max_parallel_symbols"].as_u64().map(|n| n as usize);
    let n=(std::thread::available_parallelism().map_or(1,usize::from)*4).clamp(8,32);
    let engine = Executor::start(
        account.ledger.clone(), session.risk.clone(), key, control.deadline(),
        (account.descriptor()["check_orders"]==true,true),
        limit.map_or(n,|v|v.min(n)), plan.start.take().unwrap(),session.identity.instance_id.clone(),
    )?;
    let run=Arc::new(Run{
        key:key.into(),engine,
        inputs:Inputs{facts:facts.clone(),trigger:trigger.into(),account_id:account.account_id,deadlines:plan.deadlines},
        session,control,completed:Default::default()
    });
    let algorithm = Algorithm::start(&account.sdk, run.clone(), snapshot)?;
    let engine=&run.engine;
    engine.risk.lock().unwrap().3=Some(run.control.wake.clone());
    let outcome=tokio::runtime::Handle::current().block_on(async{
        let mut workers=JoinSet::new();
        let result=run.process(account,&algorithm,&mut workers).await;
        if result.is_err(){
            let _=engine.driver.lock().unwrap().stop_engine(key,false);
            engine.risk.lock().unwrap().wake();
        }
        // 等待所有已发往柜台的请求退出，才能清理预留额度和订阅。
        while let Some(done)=workers.join_next().await{
            if let Ok((cmd,_))=done{run.discard(cmd.ticket);}
        }
        result
    });
    let closed=algorithm.close();
    let summary={
        let mut driver=engine.driver.lock().unwrap();
        {
            let mut risk=engine.risk.lock().unwrap();
            risk.3=None;
            driver.release_queued(&mut risk.0);
        }
        outcome?;
        closed?;
        driver.engine_results(&engine.ledger.lock(),key)?
    };
    algorithm.output(summary)
}
