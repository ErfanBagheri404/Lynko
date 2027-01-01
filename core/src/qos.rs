//! Three-lane QoS policy shared by desktop, phone and simulator.
//!
//! The control lane carries input, clipboard and protocol commands; it must
//! never sit behind bulk traffic. The media lane carries realtime screen and
//! audio frames and keeps only the newest frames (drop-oldest) instead of
//! building latency. The bulk lane carries file chunks and large photo
//! payloads and is bounded, so producers are backpressured.

use std::collections::VecDeque;

/// Suggested queue depths. Desktop and Android size their lanes with these.
pub const CONTROL_QUEUE_CAPACITY: usize = 128;
pub const MEDIA_QUEUE_CAPACITY: usize = 8;
pub const BULK_QUEUE_CAPACITY: usize = 16;

/// Binary frame magic for realtime screen/video frames.
pub const FRAME_MAGIC: &[u8] = b"LV1";
/// Binary frame magic for realtime audio packets.
pub const AUDIO_MAGIC: &[u8] = b"LA1";
/// Binary frame magic for bulk file chunks.
pub const CHUNK_MAGIC: &[u8] = b"LF1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QosLane {
    Control,
    Media,
    Bulk,
}

/// Pick the lane for an outbound WebSocket frame.
///
/// Binary `LV1`/`LA1` frames are realtime media; `LF1` chunks are bulk.
/// JSON frames default to control, except `photo_data` and the file
/// begin/end markers which can be large and belong to the bulk lane.
/// Keeping `file_end` in the same lane as chunks preserves ordering.
pub fn classify_frame(data: &[u8]) -> QosLane {
    if data.starts_with(FRAME_MAGIC) || data.starts_with(AUDIO_MAGIC) {
        return QosLane::Media;
    }
    if data.starts_with(CHUNK_MAGIC) {
        return QosLane::Bulk;
    }
    match json_type_tag(data) {
        Some("photo_data" | "file_begin" | "file_end") => QosLane::Bulk,
        _ => QosLane::Control,
    }
}

/// Extract the leading JSON `"t"` tag without parsing the whole payload.
/// Only scans the first 96 bytes, where every Lynko event carries its tag.
fn json_type_tag(data: &[u8]) -> Option<&str> {
    let head = &data[..data.len().min(96)];
    let text = std::str::from_utf8(head).ok()?;
    let key = text.find("\"t\"")?;
    let rest = text[key + 3..].trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(&rest[..end])
}

/// Bounded queue that drops the oldest item when full. Used for the media
/// lane so a slow socket never accumulates stale frames.
#[derive(Debug, Clone)]
pub struct DropOldestQueue<T> {
    cap: usize,
    items: VecDeque<T>,
    dropped: u64,
}

impl<T> DropOldestQueue<T> {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            items: VecDeque::with_capacity(cap.max(1)),
            dropped: 0,
        }
    }

    /// Push an item. Returns the evicted oldest item when the queue was full.
    pub fn push(&mut self, item: T) -> Option<T> {
        let evicted = if self.items.len() >= self.cap {
            self.dropped += 1;
            self.items.pop_front()
        } else {
            None
        };
        self.items.push_back(item);
        evicted
    }

    pub fn pop(&mut self) -> Option<T> {
        self.items.pop_front()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_binary_and_json_frames() {
        let mut screen = FRAME_MAGIC.to_vec();
        screen.extend_from_slice(&[0; 16]);
        assert_eq!(classify_frame(&screen), QosLane::Media);
        let mut audio = AUDIO_MAGIC.to_vec();
        audio.extend_from_slice(&[1; 8]);
        assert_eq!(classify_frame(&audio), QosLane::Media);
        let mut chunk = CHUNK_MAGIC.to_vec();
        chunk.extend_from_slice(b"f1:data");
        assert_eq!(classify_frame(&chunk), QosLane::Bulk);

        assert_eq!(
            classify_frame(br#"{"t":"hello","d":{"name":"PC"}}"#),
            QosLane::Control
        );
        assert_eq!(
            classify_frame(br#"{"t":"photo_data","d":{"id":"1","jpeg":"AAAA"}}"#),
            QosLane::Bulk
        );
        assert_eq!(
            classify_frame(br#"{"t":"file_end","d":{"id":"1"}}"#),
            QosLane::Bulk
        );
        assert_eq!(classify_frame(b"not json"), QosLane::Control);
    }

    #[test]
    fn drop_oldest_bounds_queue() {
        let mut q = DropOldestQueue::new(3);
        for i in 0..5 {
            q.push(i);
        }
        assert_eq!(q.len(), 3);
        assert_eq!(q.dropped(), 2);
        assert_eq!(q.pop(), Some(2));
        assert_eq!(q.pop(), Some(3));
        assert_eq!(q.pop(), Some(4));
        assert_eq!(q.pop(), None);
    }
}
