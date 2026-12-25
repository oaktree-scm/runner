use crate::RunnerError;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

const TREE: &str = "/sys/fs/cgroup";
const CONTROLLERS: &str = "+cpu +memory +pids";
const PERIOD_US: u64 = 100_000;
const MOST_PROCESSES: u32 = 8192;
const TIME_TO_DIE: Duration = Duration::from_secs(5);

pub struct Limits {
    root: PathBuf,
}

pub struct Cage {
    dir: PathBuf,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub cpu_ms: u64,
    pub highest_memory_mb: u32,
    pub ran_out_of_memory: bool,
}

fn tell(path: &Path, text: &str) -> io::Result<()> {
    File::options().write(true).open(path)?.write_all(text.as_bytes())
}

fn write(path: &Path, text: &str) -> Result<(), RunnerError> {
    tell(path, text).map_err(|e| RunnerError::File(path.to_path_buf(), e))
}

fn own_group() -> Result<PathBuf, RunnerError> {
    let about = Path::new("/proc/self/cgroup");
    let text = fs::read_to_string(about).map_err(|e| RunnerError::File(about.to_path_buf(), e))?;
    text.lines()
        .find_map(|line| line.strip_prefix("0::/"))
        .map(|place| Path::new(TREE).join(place))
        .ok_or_else(|| RunnerError::Setup("this machine does not use cgroup version 2".to_string()))
}

impl Limits {
    pub fn open(configured: Option<&Path>) -> Result<Self, RunnerError> {
        let root = match configured {
            Some(root) => {
                fs::create_dir_all(root).map_err(|e| RunnerError::File(root.to_path_buf(), e))?;
                root.to_path_buf()
            }
            None => {
                let root = own_group()?;
                let aside = root.join("runner");
                fs::create_dir_all(&aside).map_err(|e| RunnerError::File(aside.clone(), e))?;
                write(&aside.join("cgroup.procs"), "0")?;
                root
            }
        };
        write(&root.join("cgroup.subtree_control"), CONTROLLERS).map_err(|error| {
            RunnerError::Setup(format!(
                "jobs can't be limited, because this process may not divide its cgroup: {error}; \
                 start it as a systemd service with 'Delegate=yes', or set 'cgroup'"
            ))
        })?;
        Ok(Self { root })
    }

    pub fn cage(&self, name: &str, cpus: u16, memory_mb: u32) -> Result<Cage, RunnerError> {
        let dir = self.root.join(format!("job-{name}"));
        fs::create_dir(&dir).map_err(|e| RunnerError::File(dir.clone(), e))?;
        let cage = Cage { dir };
        let limit = |file: &str, value: String| write(&cage.dir.join(file), &value);
        limit("cpu.max", format!("{} {PERIOD_US}", PERIOD_US * u64::from(cpus)))?;
        limit("memory.max", (u64::from(memory_mb) << 20).to_string())?;
        limit("memory.oom.group", "1".to_string())?;
        limit("pids.max", MOST_PROCESSES.to_string())?;
        if cage.dir.join("memory.swap.max").exists() {
            limit("memory.swap.max", "0".to_string())?;
        }
        Ok(cage)
    }

    pub fn sweep(&self) -> Result<(), RunnerError> {
        let found = fs::read_dir(&self.root).map_err(|e| RunnerError::File(self.root.clone(), e))?;
        for entry in found.flatten() {
            if entry.file_name().to_string_lossy().starts_with("job-") {
                drop(Cage { dir: entry.path() });
            }
        }
        Ok(())
    }
}

impl Cage {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn number(&self, file: &str, name: &str) -> u64 {
        let text = fs::read_to_string(self.dir.join(file)).unwrap_or_default();
        let found = match name {
            "" => text.trim().parse().ok(),
            _ => text.lines().find_map(|line| line.strip_prefix(name)?.trim().parse().ok()),
        };
        found.unwrap_or(0)
    }

    pub fn usage(&self) -> Usage {
        Usage {
            cpu_ms: self.number("cpu.stat", "usage_usec") / 1000,
            highest_memory_mb: u32::try_from(self.number("memory.peak", "") >> 20)
                .unwrap_or(u32::MAX),
            ran_out_of_memory: self.number("memory.events", "oom_kill") > 0,
        }
    }

    pub fn kill(&self) {
        if let Err(error) = tell(&self.dir.join("cgroup.kill"), "1")
            && error.kind() != ErrorKind::NotFound
        {
            tracing::warn!(%error, cage = %self.dir.display(), "could not stop a job");
        }
    }
}

impl Drop for Cage {
    fn drop(&mut self) {
        self.kill();
        let give_up = Instant::now() + TIME_TO_DIE;
        while let Err(error) = fs::remove_dir(&self.dir) {
            if error.kind() == ErrorKind::NotFound {
                return;
            }
            if Instant::now() > give_up {
                tracing::warn!(%error, cage = %self.dir.display(), "a job's processes are still there");
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}
