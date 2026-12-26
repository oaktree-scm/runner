use oaktree_crypto::HybridKeypair;
use oaktree_runner::{Config, Runner};
use std::error::Error;
use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use toml::{Table, Value};

type Any<T> = Result<T, Box<dyn Error>>;

const CONTROLLERS: [&str; 3] = ["cpu", "memory", "pids"];
const NO_SERVER: &str = "https://127.0.0.1:1";

struct Place {
    settings: Table,
    cgroup: Cgroup,
    dir: tempfile::TempDir,
}

struct Cgroup(PathBuf);

impl Cgroup {
    fn divide() -> Any<Self> {
        let text = fs::read_to_string("/proc/self/cgroup")?;
        let place = text.lines().find_map(|line| line.strip_prefix("0::/")).ok_or("no cgroup v2")?;
        let own = Path::new("/sys/fs/cgroup").join(place);
        for dir in own.ancestors().take_while(|dir| dir.starts_with("/sys/fs/cgroup")) {
            let given = fs::read_to_string(dir.join("cgroup.subtree_control")).unwrap_or_default();
            if CONTROLLERS.iter().all(|name| given.split_whitespace().any(|held| held == *name)) {
                let ours = dir.join(format!("oak-test-{}", std::process::id()));
                if fs::create_dir(&ours).is_ok() {
                    return Ok(Self(ours));
                }
            }
        }
        Err("no cgroup here can be divided; run the tests in a systemd user session".into())
    }
}

impl Drop for Cgroup {
    fn drop(&mut self) {
        for entry in fs::read_dir(&self.0).into_iter().flatten().flatten() {
            let _ = fs::write(entry.path().join("cgroup.kill"), "1");
            let _ = fs::remove_dir(entry.path());
        }
        let _ = fs::remove_dir(&self.0);
    }
}

fn text(path: &Path) -> Value {
    Value::String(path.display().to_string())
}

impl Place {
    fn open() -> Any<Self> {
        let dir = tempfile::tempdir()?;
        let key_file = dir.path().join("key");
        oaktree_storage::write_private_file(&key_file, HybridKeypair::generate()?.to_hex().as_bytes())?;
        let cgroup = Cgroup::divide()?;
        let settings = Table::from_iter([
            ("server".to_string(), NO_SERVER.into()),
            ("id".to_string(), "rn_alone".into()),
            ("key_file".to_string(), text(&key_file)),
            ("data_dir".to_string(), text(&dir.path().join("runner"))),
            ("cgroup".to_string(), text(&cgroup.0)),
            ("guest".to_string(), env!("CARGO_BIN_EXE_oak-runner").into()),
        ]);
        Ok(Self { settings, cgroup, dir })
    }

    async fn start(&self) -> Any<Runner> {
        let config: Config = toml::from_str(&self.settings.to_string())?;
        Ok(Runner::start(config).await?)
    }

    fn with(&self, name: &str, value: Value) -> Table {
        let mut settings = self.settings.clone();
        settings.insert(name.to_string(), value);
        settings
    }

    async fn refused(&self, settings: &Table) -> Any<String> {
        let file = self.dir.path().join("runner.toml");
        fs::write(&file, settings.to_string())?;
        let mut child = Command::new(env!("CARGO_BIN_EXE_oak-runner"))
            .args(["run", "--config"])
            .arg(&file)
            .stderr(Stdio::piped())
            .spawn()?;
        let ended = stops(&mut child, Duration::from_secs(20)).await?;
        child.kill()?;
        let said = String::from_utf8(child.wait_with_output()?.stderr)?;
        assert_eq!(ended.and_then(|status| status.code()), Some(1), "{said}");
        Ok(said.lines().rfind(|line| !line.trim().is_empty()).unwrap_or_default().to_string())
    }
}

async fn stops(child: &mut Child, patience: Duration) -> Any<Option<ExitStatus>> {
    let deadline = Instant::now() + patience;
    loop {
        match child.try_wait()? {
            None if Instant::now() < deadline => tokio::time::sleep(Duration::from_millis(20)).await,
            ended => return Ok(ended),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_runner_that_cannot_work_safely_says_why_and_stops() -> Any<()> {
    let place = Place::open()?;
    let absent = text(&place.dir.path().join("absent"));
    let folder = text(&place.dir.path().join("folder"));
    let empty = place.dir.path().join("empty");
    fs::write(&empty, "")?;
    let empty = text(&empty);

    let runner = place.start().await?;
    let said = place.refused(&place.settings).await?;
    assert!(said.contains("another runner is using"), "{said}");
    runner.stop().await;

    let wrong = [
        ("memory", 5.into(), "memory"),
        ("cgroup", folder, "jobs can't be limited"),
        ("cgroup", "/sys/fs/cgroup/oak-test".into(), "/sys/fs/cgroup/oak-test"),
        ("guest", absent.clone(), "absent: No such file"),
        ("key_file", absent.clone(), "absent: No such file"),
        ("key_file", empty.clone(), "key"),
        ("trust", absent, "absent: No such file"),
        ("trust", empty, "holds no certificate"),
    ];
    let mut unclear = Vec::new();
    for (name, value, reason) in wrong {
        let said = place.refused(&place.with(name, value)).await?;
        if !said.contains(reason) {
            unclear.push(format!("'{reason}' is not in: {said}"));
        }
    }
    assert_eq!(unclear, [""; 0]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_runner_ends_what_a_crashed_one_left_running() -> Any<()> {
    let place = Place::open()?;
    place.start().await?.stop().await;
    let (left, other) = (place.cgroup.0.join("job-left"), place.cgroup.0.join("other"));
    let mut running = Vec::new();
    for group in [&left, &other] {
        fs::create_dir(group)?;
        let child = Command::new("sleep").arg("60").spawn()?;
        fs::write(group.join("cgroup.procs"), child.id().to_string())?;
        running.push(child);
    }
    let runner = place.start().await?;
    let ended = running[0].try_wait()?;
    let is_other_running = running[1].try_wait()?.is_none();
    for mut child in running {
        child.kill()?;
        child.wait()?;
    }
    assert_eq!(ended.and_then(|status| status.signal()), Some(9));
    assert!(!left.exists() && is_other_running);
    runner.stop().await;
    let jobs = place.dir.path().join("runner/jobs");
    assert_eq!(fs::read_dir(jobs)?.count(), 0, "it left files behind");
    Ok(())
}
