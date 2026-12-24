use crate::job::{Workshop, remove_all};
use crate::limits::Limits;
use crate::machine::MachineRoom;
use crate::sandbox::own_ids;
use crate::{Config, RunnerError};
use oaktree_client::{ClientError, Identity};
use oaktree_crypto::{HybridKemKeypair, fill_random};
use oaktree_platform::runners::LeasedJob;
use serde_json::json;
use std::fs::{self, File, TryLockError};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

const FIRST_PAUSE: Duration = Duration::from_millis(500);
const LONGEST_PAUSE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
struct Room {
    cpus: u16,
    memory_mb: u32,
}

struct Shared {
    shop: Workshop,
    room: Mutex<Room>,
    working: AtomicU32,
    leaving: AtomicBool,
    changed: Notify,
}

pub struct Runner {
    shared: Arc<Shared>,
    looking: JoinHandle<()>,
    _lock: File,
}

fn lock(config: &Config) -> Result<File, RunnerError> {
    let failed = |e| RunnerError::File(config.data_dir.clone(), e);
    fs::create_dir_all(config.data_dir.join("jobs")).map_err(failed)?;
    let lock = File::create(config.data_dir.join("lock")).map_err(failed)?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => Err(RunnerError::Setup(format!(
            "another runner is using {}",
            config.data_dir.display()
        ))),
        Err(TryLockError::Error(error)) => Err(failed(error)),
    }
}

impl Shared {
    fn take(self: &Arc<Self>, leased: &LeasedJob) -> Taken {
        let spec = &leased.job.spec;
        let taken = Room {
            cpus: spec.cpus,
            memory_mb: spec.memory_mb,
        };
        self.working.fetch_add(1, Ordering::AcqRel);
        let mut room = self.room.lock().unwrap_or_else(PoisonError::into_inner);
        room.cpus = room.cpus.saturating_sub(taken.cpus);
        room.memory_mb = room.memory_mb.saturating_sub(taken.memory_mb);
        Taken {
            shared: Arc::clone(self),
            taken,
        }
    }

    fn free(&self) -> Room {
        *self.room.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn ask_for_work(&self) -> Result<Option<(LeasedJob, HybridKemKeypair)>, ClientError> {
        let room = self.free();
        if room.cpus == 0 || room.memory_mb == 0 {
            return Ok(None);
        }
        let seal = HybridKemKeypair::generate()?;
        let offer = json!({
            "cpus": room.cpus, "memory_mb": room.memory_mb,
            "isolates": self.shop.machines.is_some(), "seal_to": seal.public_key(),
        });
        let leased: Option<LeasedJob> = self.shop.client.ask("runner.lease", offer).await?;
        Ok(leased.map(|leased| (leased, seal)))
    }

    async fn look_for_work(self: Arc<Self>) {
        let mut pause = FIRST_PAUSE;
        while !self.leaving.load(Ordering::Acquire) {
            match self.ask_for_work().await {
                Ok(Some((leased, seal))) => {
                    pause = FIRST_PAUSE;
                    tracing::info!(
                        repo = format!("{}/{}", leased.org, leased.repo),
                        run = leased.job.run,
                        job = leased.job.name,
                        "took a job"
                    );
                    let place = self.take(&leased);
                    std::thread::spawn(move || place.shared.shop.do_job(&leased, &seal));
                    continue;
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "could not ask for work"),
            }
            let mut byte = [0u8; 1];
            let _ = fill_random(&mut byte);
            let spread = pause.mul_f32(0.75 + f32::from(byte[0]) / 512.0);
            tokio::select! {
                () = tokio::time::sleep(spread) => pause = (pause * 2).min(LONGEST_PAUSE),
                () = self.changed.notified() => {}
            }
        }
    }
}

struct Taken {
    shared: Arc<Shared>,
    taken: Room,
}

impl Drop for Taken {
    fn drop(&mut self) {
        let mut room = self.shared.room.lock().unwrap_or_else(PoisonError::into_inner);
        room.cpus += self.taken.cpus;
        room.memory_mb += self.taken.memory_mb;
        drop(room);
        self.shared.working.fetch_sub(1, Ordering::AcqRel);
        self.shared.changed.notify_one();
    }
}

impl Runner {
    pub async fn start(config: Config) -> Result<Self, RunnerError> {
        if own_ids().0 == 0 {
            return Err(RunnerError::Setup(
                "don't run this as root; give it an account of its own".to_string(),
            ));
        }
        let held = lock(&config)?;
        let limits = Limits::open(config.cgroup.as_deref())?;
        limits.sweep()?;
        let jobs = config.data_dir.join("jobs");
        for left_over in fs::read_dir(&jobs).map_err(|e| RunnerError::File(jobs, e))?.flatten() {
            remove_all(&left_over.path()).map_err(|e| RunnerError::File(left_over.path(), e))?;
        }
        let guest = config.guest()?;
        let machines = match &config.machines {
            Some(machines) => Some(MachineRoom::open(machines, &guest, &config.data_dir)?),
            None => None,
        };
        let key = config.key()?;
        let identity = Identity::Runner {
            id: config.id.clone(),
            key: Arc::clone(&key),
        };
        let shared = Arc::new(Shared {
            room: Mutex::new(Room {
                cpus: config.cpus,
                memory_mb: config.memory_mb,
            }),
            shop: Workshop {
                client: Arc::new(config.client(identity)?),
                key,
                limits,
                guest,
                machines,
                runtime: Handle::current(),
                shutting_down: Arc::new(AtomicBool::new(false)),
                config,
            },
            working: AtomicU32::new(0),
            leaving: AtomicBool::new(false),
            changed: Notify::new(),
        });
        Ok(Self {
            looking: tokio::spawn(Arc::clone(&shared).look_for_work()),
            shared,
            _lock: held,
        })
    }

    pub fn working(&self) -> u32 {
        self.shared.working.load(Ordering::Acquire)
    }

    pub async fn finish_up(&self) {
        self.shared.leaving.store(true, Ordering::Release);
        self.shared.changed.notify_one();
        while self.working() > 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub async fn stop(self) {
        self.shared.shop.shutting_down.store(true, Ordering::Release);
        self.finish_up().await;
        self.looking.abort();
    }
}
