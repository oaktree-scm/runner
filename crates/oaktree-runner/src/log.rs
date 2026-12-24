use oaktree_client::{Client, ClientError};
use oaktree_platform::redact::Redactor;
use oaktree_platform::runners::LeasePlace;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;

const SEND_AT: usize = 256 * 1024;
const SEND_EVERY: Duration = Duration::from_secs(1);
const LONGEST_OUTAGE: Duration = Duration::from_secs(90);
const LARGEST_LOG: usize = 64 * 1024 * 1024;
const WAITING_PIECES: usize = 16;
const CUT_OFF: &str = "\n[the log is too long; the rest was left out]\n";

pub struct JobLog {
    pieces: SyncSender<Vec<u8>>,
    writer: JoinHandle<Result<(), ClientError>>,
}

struct Writer {
    client: Arc<Client>,
    runtime: Handle,
    place: LeasePlace,
    part: u32,
    written: usize,
    waiting: Vec<u8>,
}

fn whole_characters(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Ok(_) => bytes.len(),
        Err(error) if error.error_len().is_none() => error.valid_up_to(),
        Err(_) => bytes.len(),
    }
}

impl Writer {
    fn send(&mut self, everything: bool) -> Result<(), ClientError> {
        while !self.waiting.is_empty() {
            let some = &self.waiting[..self.waiting.len().min(SEND_AT)];
            let end = if everything && some.len() == self.waiting.len() {
                some.len()
            } else {
                whole_characters(some)
            };
            if end == 0 {
                break;
            }
            let text = String::from_utf8_lossy(&some[..end]).into_owned();
            self.write(&text)?;
            self.part += 1;
            self.waiting.drain(..end);
        }
        Ok(())
    }

    fn write(&self, text: &str) -> Result<(), ClientError> {
        let give_up = Instant::now() + LONGEST_OUTAGE;
        let mut may_be_there = false;
        loop {
            let input = json!({ "place": self.place, "part": self.part, "text": text });
            match self.runtime.block_on(self.client.ask::<Value>("runner.write_log", input)) {
                Err(error) if error.status() == Some(409) && may_be_there => return Ok(()),
                Err(error) if error.status().is_none() && Instant::now() < give_up => {
                    may_be_there = true;
                    thread::sleep(SEND_EVERY);
                }
                outcome => return outcome.map(|_| ()),
            }
        }
    }

    fn add(&mut self, bytes: &[u8]) {
        if self.written >= LARGEST_LOG {
            return;
        }
        self.written += bytes.len();
        self.waiting.extend_from_slice(bytes);
        if self.written >= LARGEST_LOG {
            self.waiting.extend_from_slice(CUT_OFF.as_bytes());
        }
    }

    fn run(mut self, mut redactor: Redactor, pieces: &Receiver<Vec<u8>>) -> Result<(), ClientError> {
        let mut send_by = Instant::now() + SEND_EVERY;
        loop {
            let left = send_by.saturating_duration_since(Instant::now());
            match pieces.recv_timeout(left) {
                Ok(piece) => self.add(&redactor.push(&piece)),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.add(&redactor.finish());
                    return self.send(true);
                }
            }
            if self.waiting.len() >= SEND_AT || Instant::now() >= send_by {
                self.send(false)?;
                send_by = Instant::now() + SEND_EVERY;
            }
        }
    }
}

impl JobLog {
    pub fn start(client: Arc<Client>, runtime: Handle, place: LeasePlace, redactor: Redactor) -> Self {
        let (pieces, received) = sync_channel(WAITING_PIECES);
        let writer = Writer {
            client,
            runtime,
            place,
            part: 0,
            written: 0,
            waiting: Vec::new(),
        };
        Self {
            pieces,
            writer: thread::spawn(move || writer.run(redactor, &received)),
        }
    }

    pub fn sender(&self) -> SyncSender<Vec<u8>> {
        self.pieces.clone()
    }

    pub fn print(&self, bytes: Vec<u8>) {
        let _ = self.pieces.send(bytes);
    }

    pub fn finish(self) -> Result<(), ClientError> {
        drop(self.pieces);
        self.writer.join().unwrap_or_else(|_| {
            Err(ClientError::Unexpected("the log writer stopped".to_string()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_character_is_never_cut_in_half() {
        let text = "naïve 日本".as_bytes();
        for end in 0..=text.len() {
            let whole = whole_characters(&text[..end]);
            assert!(std::str::from_utf8(&text[..whole]).is_ok());
            assert!(end - whole < 4);
        }
        assert_eq!(whole_characters(b"a\xffb"), 3);
    }
}
