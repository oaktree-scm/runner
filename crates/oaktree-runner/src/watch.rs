use crate::limits::Cage;
use oaktree_client::{Client, now_ns};
use oaktree_platform::runners::{LeaseAnswer, LeasePlace};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;

const LOOK_EVERY: Duration = Duration::from_millis(200);
const RENEW_EVERY: Duration = Duration::from_secs(20);
const TRY_AGAIN: Duration = Duration::from_secs(3);
const MEASURE_EVERY: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    OutOfTime,
    TooMuchDisk,
    LeaseLost,
    ShuttingDown,
}

struct Shared {
    cage: Arc<Cage>,
    stopped: Mutex<Option<Stopped>>,
    deadline: OnceLock<Instant>,
    is_over: AtomicBool,
}

pub struct Watch {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

pub struct Duty {
    pub client: Arc<Client>,
    pub runtime: Handle,
    pub place: LeasePlace,
    pub expires_at_ns: i64,
    pub dir: PathBuf,
    pub disk_mb: u64,
    pub shutting_down: Arc<AtomicBool>,
}

impl Shared {
    fn verdict(&self) -> MutexGuard<'_, Option<Stopped>> {
        self.stopped.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stop(&self, why: Stopped) {
        self.verdict().get_or_insert(why);
        self.cage.kill();
    }
}

fn disk_use(at: &std::path::Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(at) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.metadata() {
            Ok(about) if about.is_dir() => disk_use(&entry.path()),
            Ok(about) => std::os::unix::fs::MetadataExt::blocks(&about) * 512,
            Err(_) => 0,
        })
        .sum()
}

impl Duty {
    fn renew(&mut self) -> Result<Duration, Stopped> {
        let input = json!({ "place": self.place });
        match self.runtime.block_on(self.client.ask::<LeaseAnswer>("runner.renew", input)) {
            Ok(answer) if answer.keep_going => {
                self.expires_at_ns = answer.expires_at_ns;
                Ok(RENEW_EVERY)
            }
            Ok(_) => Err(Stopped::LeaseLost),
            Err(error) => {
                tracing::warn!(%error, "could not renew a job's lease");
                if now_ns() > self.expires_at_ns { Err(Stopped::LeaseLost) } else { Ok(TRY_AGAIN) }
            }
        }
    }

    fn is_over_its_disk(&self) -> bool {
        let used: u64 =
            ["work", "home", "tmp"].iter().map(|name| disk_use(&self.dir.join(name))).sum();
        used >> 20 > self.disk_mb
    }

    fn keep_watch(mut self, shared: &Shared) {
        let mut renew_at = Instant::now() + RENEW_EVERY;
        let mut measure_at = Instant::now() + MEASURE_EVERY;
        while !shared.is_over.load(Ordering::Acquire) {
            thread::sleep(LOOK_EVERY);
            if self.shutting_down.load(Ordering::Acquire) {
                return shared.stop(Stopped::ShuttingDown);
            }
            if shared.deadline.get().is_some_and(|deadline| Instant::now() > *deadline) {
                shared.stop(Stopped::OutOfTime);
            }
            if Instant::now() > measure_at {
                if self.is_over_its_disk() {
                    shared.stop(Stopped::TooMuchDisk);
                }
                measure_at = Instant::now() + MEASURE_EVERY;
            }
            if Instant::now() > renew_at {
                match self.renew() {
                    Ok(wait) => renew_at = Instant::now() + wait,
                    Err(why) => return shared.stop(why),
                }
            }
        }
    }
}

impl Watch {
    pub fn start(cage: Arc<Cage>, duty: Duty) -> Self {
        let shared = Arc::new(Shared {
            cage,
            stopped: Mutex::default(),
            deadline: OnceLock::new(),
            is_over: AtomicBool::new(false),
        });
        let watched = Arc::clone(&shared);
        Self {
            shared,
            thread: Some(thread::spawn(move || duty.keep_watch(&watched))),
        }
    }

    pub fn allow(&self, time: Duration) {
        self.shared.deadline.get_or_init(|| Instant::now() + time);
    }

    pub fn stopped(&self) -> Option<Stopped> {
        *self.shared.verdict()
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.shared.is_over.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
