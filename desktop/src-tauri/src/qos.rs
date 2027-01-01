//! Desktop side of the 3-lane QoS writer.
//!
//! Control frames (input, clipboard, commands, pings) wait in a bounded
//! channel. Realtime media frames wait in a drop-oldest queue so stale screen
//! frames never add latency. Bulk frames (file chunks, `photo_data`) wait in a
//! bounded channel; producers block via [`QosSender::send_bulk`] instead of
//! growing memory forever. The writer is biased: control > media > bulk.

use futures_util::SinkExt;
use lynko_core::{
    classify_frame, DropOldestQueue, QosLane, BULK_QUEUE_CAPACITY, CONTROL_QUEUE_CAPACITY,
    MEDIA_QUEUE_CAPACITY,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};
use tokio_tungstenite::tungstenite::Message;

struct MediaLane {
    queue: Mutex<DropOldestQueue<Message>>,
    notify: Notify,
    dropped: AtomicU64,
}

impl MediaLane {
    fn new() -> Self {
        Self {
            queue: Mutex::new(DropOldestQueue::new(MEDIA_QUEUE_CAPACITY)),
            notify: Notify::new(),
            dropped: AtomicU64::new(0),
        }
    }

    fn push(&self, msg: Message) {
        let evicted = self.queue.lock().unwrap().push(msg);
        if evicted.is_some() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.notify.notify_one();
    }

    async fn recv(&self) -> Option<Message> {
        loop {
            let notified = self.notify.notified();
            if let Some(msg) = self.queue.lock().unwrap().pop() {
                return Some(msg);
            }
            notified.await;
        }
    }

    fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

#[derive(Clone)]
pub struct QosSender {
    control: mpsc::Sender<Message>,
    media: Arc<MediaLane>,
    bulk: mpsc::Sender<Message>,
}

pub struct QosReceivers {
    pub control: mpsc::Receiver<Message>,
    pub media: Arc<MediaLane>,
    pub bulk: mpsc::Receiver<Message>,
}

/// Build the linked sender/receiver pair. Sizes come from `lynko-core` so the
/// desktop and the simulator share the same policy numbers.
pub fn channel() -> (QosSender, QosReceivers) {
    let (control_tx, control_rx) = mpsc::channel(CONTROL_QUEUE_CAPACITY);
    let (bulk_tx, bulk_rx) = mpsc::channel(BULK_QUEUE_CAPACITY);
    let media = Arc::new(MediaLane::new());
    (
        QosSender {
            control: control_tx,
            media: media.clone(),
            bulk: bulk_tx,
        },
        QosReceivers {
            control: control_rx,
            media,
            bulk: bulk_rx,
        },
    )
}

/// Lane for a websocket message. Non-data frames (ping/pong/close) are
/// control so keepalives overtake bulk traffic.
pub fn lane_for(msg: &Message) -> QosLane {
    match msg {
        Message::Text(text) => classify_frame(text.as_bytes()),
        Message::Binary(data) => classify_frame(data),
        _ => QosLane::Control,
    }
}

impl QosSender {
    /// Clone of the control channel for direct control-lane sends (share
    /// replies, keepalive pings).
    pub fn control_tx(&self) -> mpsc::Sender<Message> {
        self.control.clone()
    }

    pub fn dropped_media(&self) -> u64 {
        self.media.dropped()
    }

    /// Non-blocking send. Media is always accepted (dropping the oldest frame
    /// when full). Control and bulk report Full when their queue is saturated.
    pub fn try_send(&self, msg: Message) -> Result<(), String> {
        match lane_for(&msg) {
            QosLane::Control => self
                .control
                .try_send(msg)
                .map_err(|e| format!("control queue busy or closed: {e}")),
            QosLane::Media => {
                self.media.push(msg);
                Ok(())
            }
            QosLane::Bulk => self
                .bulk
                .try_send(msg)
                .map_err(|e| format!("bulk queue busy or closed: {e}")),
        }
    }

    /// Wait up to `timeout` for control queue space (drag moves use this so a
    /// transient burst of input is not silently dropped).
    pub async fn send_control_timeout(
        &self,
        msg: Message,
        timeout: Duration,
    ) -> Result<(), String> {
        match tokio::time::timeout(timeout, self.control.send(msg)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(format!("send closed: {e}")),
            Err(_) => Err("send backpressure timeout".into()),
        }
    }

    /// Blocking bulk send: applies backpressure to file-transfer producers
    /// without ever delaying control or media traffic.
    pub async fn send_bulk(&self, msg: Message) -> Result<(), String> {
        self.bulk
            .send(msg)
            .await
            .map_err(|e| format!("bulk queue closed: {e}"))
    }
}

/// Pop the next frame with strict priority: control, then media, then bulk.
/// The caller (writer loop) awaits it inside a short timeout so a closed link
/// or idle socket can still be noticed.
pub async fn next_lane_message(rx: &mut QosReceivers) -> Option<Message> {
    tokio::select! {
        biased;
        m = rx.control.recv() => m,
        m = rx.media.recv() => m,
        m = rx.bulk.recv() => m,
    }
}

/// Drain the queues into a websocket sink until the link dies. `alive` lets
/// the reader tear the writer down even when the phone sends nothing.
pub async fn run_writer<S>(mut sink: S, mut rx: QosReceivers, alive: Arc<AtomicBool>)
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Debug,
{
    while alive.load(Ordering::SeqCst) {
        let next = tokio::time::timeout(Duration::from_millis(300), next_lane_message(&mut rx)).await;
        let msg = match next {
            Ok(Some(msg)) => msg,
            Ok(None) => break,
            Err(_) => continue,
        };
        if sink.send(msg).await.is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use std::time::Duration;

    fn media_frame(n: u8) -> Message {
        let mut bytes = b"LV1".to_vec();
        bytes.push(n);
        Message::Binary(Bytes::from(bytes))
    }

    fn bulk_frame(n: u8) -> Message {
        let mut bytes = b"LF1".to_vec();
        bytes.push(n);
        Message::Binary(Bytes::from(bytes))
    }

    #[tokio::test]
    async fn control_beats_media_and_media_beats_bulk() {
        let (tx, mut rx) = channel();
        tx.try_send(bulk_frame(1)).unwrap();
        for i in 0..12 {
            tx.try_send(media_frame(i)).unwrap();
        }
        tx.try_send(Message::Text("{\"t\":\"hello\"}".into())).unwrap();

        assert_eq!(tx.dropped_media(), 4);
        let first = next_lane_message(&mut rx).await.unwrap();
        assert!(matches!(&first, Message::Text(t) if t.contains("hello")));

        // Of the 12 media frames only the newest 8 survive; the first popped
        // is frame 4 (oldest of the retained window).
        let mut seen = Vec::new();
        for _ in 0..8 {
            let msg = next_lane_message(&mut rx).await.unwrap();
            match msg {
                Message::Binary(b) => seen.push(b[3]),
                other => panic!("expected media binary, got {other:?}"),
            }
        }
        assert_eq!(seen[0], 4);
        assert_eq!(*seen.last().unwrap(), 11);

        let last = next_lane_message(&mut rx).await.unwrap();
        assert!(matches!(last, Message::Binary(b) if &b[..3] == b"LF1"));
    }

    #[tokio::test]
    async fn bulk_is_bounded_and_backpressures() {
        let (tx, mut rx) = channel();
        for i in 0..BULK_QUEUE_CAPACITY {
            tx.try_send(bulk_frame(i as u8)).unwrap();
        }
        let err = tx.try_send(bulk_frame(99)).unwrap_err();
        assert!(err.contains("bulk queue busy"), "{err}");

        // Control still gets through while bulk is full.
        tx.try_send(Message::Text("{\"t\":\"tap\"}".into())).unwrap();
        let ctrl = next_lane_message(&mut rx).await.unwrap();
        assert!(matches!(ctrl, Message::Text(t) if t.contains("tap")));

        // A blocking bulk producer waits for capacity instead of dropping.
        let tx2 = tx.clone();
        let producer = tokio::spawn(async move { tx2.send_bulk(bulk_frame(99)).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!producer.is_finished());
        let _ = next_lane_message(&mut rx).await.unwrap(); // frees one bulk slot
        tokio::time::timeout(Duration::from_secs(1), producer)
            .await
            .expect("producer unblocked")
            .unwrap()
            .unwrap();
    }

    #[test]
    fn classifies_photo_data_as_bulk_and_ping_as_control() {
        let photo = Message::Text("{\"t\":\"photo_data\",\"d\":{\"jpeg\":\"AAAA\"}}".into());
        assert_eq!(lane_for(&photo), QosLane::Bulk);
        let ping = Message::Ping(Bytes::new());
        assert_eq!(lane_for(&ping), QosLane::Control);
        assert_eq!(lane_for(&media_frame(1)), QosLane::Media);
    }
}
