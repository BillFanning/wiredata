//! A public-trait fixture shared by recorder implementations. Every operation
//! waits at a oneshot barrier: tests choose the actual I/O completion order.

use listener::core::RecordError;
use listener::record::{
    GapMark, OpenError, OpenRequest, RecordItem, RecorderWriter, SegmentSource,
};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

#[derive(Clone)]
pub struct Item(pub Vec<u8>);
impl RecordItem for Item {
    fn byte_len(&self) -> usize {
        self.0.len()
    }
}

pub enum WriteResult {
    Success,
    Partial(usize),
    IndexFailure,
}

pub enum Operation {
    Open(OpenRequest, oneshot::Sender<Result<(), OpenError>>),
    Mark(GapMark, oneshot::Sender<Result<(), RecordError>>),
    Write(Vec<u8>, oneshot::Sender<WriteResult>),
    Flush(oneshot::Sender<Result<(), RecordError>>),
    Close(oneshot::Sender<Result<(), RecordError>>),
}

pub struct Source {
    tx: mpsc::UnboundedSender<Operation>,
    pub disk: Arc<Mutex<Vec<u8>>>,
    pub cap: Option<u64>,
    pub period: Arc<Mutex<Option<String>>>,
}

pub fn fixture() -> (Source, mpsc::UnboundedReceiver<Operation>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (
        Source {
            tx,
            disk: Arc::default(),
            cap: None,
            period: Arc::default(),
        },
        rx,
    )
}

pub fn fault() -> RecordError {
    RecordError::Io(std::io::Error::other("scripted I/O failure"))
}

#[async_trait::async_trait]
impl SegmentSource<Item> for Source {
    fn period_of(&self, _: std::time::SystemTime) -> Option<String> {
        self.period.lock().unwrap().clone()
    }
    fn size_cap(&self) -> Option<u64> {
        self.cap
    }
    async fn open(
        &mut self,
        request: OpenRequest,
    ) -> Result<Box<dyn RecorderWriter<Item>>, OpenError> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Operation::Open(request, tx)).unwrap();
        rx.await.unwrap()?;
        Ok(Box::new(Writer {
            tx: self.tx.clone(),
            disk: self.disk.clone(),
            len: 0,
        }))
    }
}

struct Writer {
    tx: mpsc::UnboundedSender<Operation>,
    disk: Arc<Mutex<Vec<u8>>>,
    len: u64,
}

#[async_trait::async_trait]
impl RecorderWriter<Item> for Writer {
    async fn write(&mut self, item: &Item) -> Result<(), RecordError> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Operation::Write(item.0.clone(), tx)).unwrap();
        match rx.await.unwrap() {
            WriteResult::Success => {
                self.disk.lock().unwrap().extend_from_slice(&item.0);
                self.len += item.0.len() as u64;
                Ok(())
            }
            WriteResult::Partial(count) => {
                self.disk
                    .lock()
                    .unwrap()
                    .extend_from_slice(&item.0[..count]);
                Err(fault())
            }
            WriteResult::IndexFailure => {
                self.disk.lock().unwrap().extend_from_slice(&item.0);
                Err(fault())
            }
        }
    }
    async fn mark_gap(&mut self, gap: &GapMark) -> Result<(), RecordError> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Operation::Mark(*gap, tx)).unwrap();
        rx.await.unwrap()
    }
    async fn flush(&mut self) -> Result<(), RecordError> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Operation::Flush(tx)).unwrap();
        rx.await.unwrap()
    }
    async fn finalize(&mut self) -> Result<(), RecordError> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Operation::Close(tx)).unwrap();
        rx.await.unwrap()
    }
    fn bytes_written(&self) -> u64 {
        self.len
    }
}
