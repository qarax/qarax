//! The control plane's stream of VM status changes (`/v1/events`).

use chrono::{DateTime, Utc};
use serde::Deserialize;
use uuid::Uuid;

/// A VM's status change (`VmStatusEvent` in qarax/src/model/events.rs).
#[derive(Debug, Clone, Deserialize)]
pub struct VmStatusEvent {
    pub timestamp: DateTime<Utc>,
    pub vm_id: Uuid,
    pub vm_name: String,
    pub previous_status: String,
    pub new_status: String,
    pub host_id: Option<Uuid>,
}

/// Splits a server-sent event stream into the data of its events.
#[derive(Default)]
pub struct EventStream {
    buffer: Vec<u8>,
}

impl EventStream {
    /// Takes bytes read from the stream; returns the data of each event they
    /// complete. Lines other than `data:` (comments, keep-alives) are dropped.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(end) = self.buffer.windows(2).position(|pair| pair == b"\n\n") {
            let block: Vec<u8> = self.buffer.drain(..end + 2).collect();
            let block = String::from_utf8_lossy(&block[..end]);
            let data: Vec<&str> = block
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(|data| data.strip_prefix(' ').unwrap_or(data))
                .collect();
            if !data.is_empty() {
                events.push(data.join("\n"));
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_split_across_reads_comes_out_once_whole() {
        let mut stream = EventStream::default();
        assert!(stream.feed(b"data: {\"a\":").is_empty());
        assert!(stream.feed(b" 1}\n").is_empty());
        assert_eq!(stream.feed(b"\ndata: 2\n\n"), vec!["{\"a\": 1}", "2"]);
    }

    #[test]
    fn keep_alives_and_multi_line_data() {
        let mut stream = EventStream::default();
        assert_eq!(
            stream.feed(b": keep-alive\n\nevent: x\ndata: one\ndata: two\n\n"),
            vec!["one\ntwo"]
        );
    }
}
