use crate::support::{Yard, job};
use oaktree_crypto::{HybridKeypair, HybridPublicKey};
use oaktree_runner::{Config, Runner};
use oaktree_server::config::Tls;
use oaktree_server::{CacheConfig, CacheNode};
use oaktree_testing::scrape::measures;
use oaktree_testing::{Any, free_address};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

struct Service(String);

impl Service {
    fn start(settings: &Path) -> Any<Self> {
        let name = format!("oak-test-runner-{}", std::process::id());
        let started = Command::new("systemd-run")
            .args(["--user", "--quiet", "--collect", "--property=Delegate=yes"])
            .arg(format!("--unit={name}"))
            .arg(env!("CARGO_BIN_EXE_oak-runner"))
            .args(["run", "--config"])
            .arg(settings)
            .output()?;
        if !started.status.success() {
            return Err(String::from_utf8_lossy(&started.stderr).into_owned().into());
        }
        Ok(Self(name))
    }

    fn tell(&self, words: &[&str]) -> Any<bool> {
        Ok(Command::new("systemctl").arg("--user").args(words).arg(&self.0).output()?.status.success())
    }

    async fn gone(&self) -> Any<()> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.tell(&["is-active", "--quiet"])? {
            if Instant::now() > deadline {
                return Err("the service is still there".into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        drop(self.tell(&["kill", "--signal=KILL"]));
    }
}

fn settings_for(config: &Config) -> String {
    let mut text = format!(
        "server = \"{}\"\nid = \"{}\"\nkey_file = \"{}\"\ndata_dir = \"{}\"\ncpus = {}\n\
         memory_mb = {}\ndisk_mb_per_job = {}\nallow_private_networks = {}\n",
        config.server,
        config.id,
        config.key_file.display(),
        config.data_dir.display(),
        config.cpus,
        config.memory_mb,
        config.disk_mb_per_job,
        config.allow_private_networks,
    );
    if let Some(cache) = &config.cache {
        text.push_str(&format!("cache = \"{cache}\"\n"));
    }
    let places = [("trust", &config.trust), ("guest", &config.guest), ("cgroup", &config.cgroup)];
    for (name, place) in places {
        if let Some(place) = place {
            text.push_str(&format!("{name} = \"{}\"\n", place.display()));
        }
    }
    text
}

fn program(words: &[&str], file: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_oak-runner"));
    command.args(words).arg(file);
    command
}

#[test]
fn a_runner_s_key_is_made_once_and_only_its_owner_may_read_it() -> Any<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("runner.key");
    let made = program(&["new-key"], &file).output()?;
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    let kept = fs::read_to_string(&file)?;
    let shown: HybridPublicKey = serde_json::from_slice(&made.stdout)?;
    assert_eq!(shown, HybridKeypair::from_hex(&kept)?.public_key());
    assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o600);
    let again = program(&["new-key"], &file).output()?;
    assert_eq!((again.status.code(), again.stdout.len()), (Some(1), 0));
    assert!(String::from_utf8(again.stderr)?.contains("already exists"));
    assert_eq!(fs::read_to_string(&file)?, kept);
    Ok(())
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
    let mut yard = Yard::open(|_| {}).await?;
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("runner.toml");
    let absent = dir.path().join("absent");
    let (folder, empty) = (dir.path().join("folder"), dir.path().join("empty"));
    fs::write(&empty, "")?;
    let refused = async |text: &str| -> Any<String> {
        fs::write(&file, text)?;
        let mut child = program(&["run", "--config"], &file).stderr(Stdio::piped()).spawn()?;
        let ended = stops(&mut child, Duration::from_secs(20)).await?;
        child.kill()?;
        let said = String::from_utf8(child.wait_with_output()?.stderr)?;
        assert_eq!(ended.and_then(|status| status.code()), Some(1), "{said}");
        Ok(said.lines().rfind(|line| !line.trim().is_empty()).unwrap_or_default().to_string())
    };
    let good = yard.config.clone();
    let said = refused(&settings_for(&good)).await?;
    assert!(said.contains("another runner is using"), "{said}");
    if let Some(runner) = yard.runner.take() {
        runner.stop().await;
    }
    let misspelled = format!("{}memory = 5\n", settings_for(&good));
    let said = refused(&misspelled).await?;
    let wrong = [
        (Config { cgroup: Some(folder.clone()), ..good.clone() }, "jobs can't be limited"),
        (Config { cgroup: Some("/sys/fs/cgroup/oak-test".into()), ..good.clone() }, "/sys/fs/cgroup/oak-test"),
        (Config { guest: Some(absent.clone()), ..good.clone() }, "absent: No such file"),
        (Config { key_file: absent.clone(), ..good.clone() }, "absent: No such file"),
        (Config { key_file: empty.clone(), ..good.clone() }, "key"),
        (Config { trust: Some(absent), ..good.clone() }, "absent: No such file"),
        (Config { trust: Some(empty), ..good.clone() }, "holds no certificate"),
    ];
    let mut unclear = Vec::new();
    if !said.contains("memory") {
        unclear.push(said);
    }
    for (config, reason) in wrong {
        let said = refused(&settings_for(&config)).await?;
        if !said.contains(reason) {
            unclear.push(format!("'{reason}' is not in: {said}"));
        }
    }
    assert_eq!(unclear, [""; 0]);
    yard.close().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_runner_told_to_stop_finishes_its_job_unless_it_is_told_twice() -> Any<()> {
    let mut yard = Yard::open(|_| {}).await?;
    if let Some(runner) = yard.runner.take() {
        runner.stop().await;
    }
    let dir = tempfile::tempdir()?;
    let settings = dir.path().join("runner.toml");
    fs::write(&settings, settings_for(&yard.config))?;
    let jobs = config_jobs(&yard.config.data_dir);
    let start = || program(&["run", "--config"], &settings).spawn();
    let tell = |child: &Child| kill_process(Pid::from_child(child), Signal::TERM);

    let short = "[pipelines.test.jobs.one]\nrun = ['echo start', 'sleep 4', 'echo end']\n";
    let made = yard.change(&[("oak.toml", short)])?;
    let first = yard.ana.land("ana", "app", made).await?;
    yard.last = Some(first);
    let mut child = start()?;
    yard.until(|| async { Ok((jobs()? > 0).then_some(())) }).await?;
    tell(&child)?;
    let made = yard.change(&[("later", "")])?;
    let second = yard.ana.land("ana", "app", made).await?;
    yard.last = Some(second);
    let ended = stops(&mut child, Duration::from_secs(30)).await?;
    assert!(ended.is_some_and(|status| status.success()), "{ended:?}");
    let run = yard.finished(&first).await?;
    assert_eq!((&run["state"], &job(&run, "one")["attempt"]), (&json!("passed"), &json!(1)), "{run:#}");
    let run = yard.details(&yard.run_of(&second).await?["number"]).await?;
    assert_eq!(job(&run, "one")["attempt"], 0, "it took a job after it was told to stop: {run:#}");

    let mut child = start()?;
    yard.finished(&second).await?;
    let long = "[pipelines.test.jobs.one]\nrun = ['if [ -e /tmp/x ]; then exit 1; fi', 'sleep 60']\n";
    let made = yard.change(&[("oak.toml", long)])?;
    let third = yard.ana.land("ana", "app", made).await?;
    yard.until(|| async { Ok((jobs()? > 0).then_some(())) }).await?;
    tell(&child)?;
    assert_eq!(stops(&mut child, Duration::from_secs(2)).await?, None, "it left its job behind");
    tell(&child)?;
    let ended = stops(&mut child, Duration::from_secs(20)).await?;
    assert!(ended.is_some_and(|status| status.success()), "{ended:?}");
    assert_eq!(jobs()?, 0);
    let run = yard.run_of(&third).await?;
    assert!(run["state"] != "failed" && run["state"] != "passed", "the next runner gets it: {run:#}");
    yard.close().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_runner_ends_what_a_crashed_one_left_running() -> Any<()> {
    let mut yard = Yard::open(|_| {}).await?;
    if let Some(runner) = yard.runner.take() {
        runner.stop().await;
    }
    let root = yard.config.cgroup.clone().ok_or("no cgroup")?;
    let (left, other) = (root.join("job-left"), root.join("other"));
    let mut running = Vec::new();
    for place in [&left, &other] {
        fs::create_dir(place)?;
        let child = Command::new("sleep").arg("60").spawn()?;
        fs::write(place.join("cgroup.procs"), child.id().to_string())?;
        running.push(child);
    }
    yard.runner = Some(Runner::start(yard.config.clone()).await?);
    let ended = running[0].try_wait()?;
    let is_other_running = running[1].try_wait()?.is_none();
    for mut child in running {
        child.kill()?;
        child.wait()?;
    }
    assert_eq!(ended.and_then(|status| status.signal()), Some(9));
    assert!(!left.exists() && is_other_running);
    yard.close().await
}

#[tokio::test(flavor = "multi_thread")]
async fn the_runner_program_works_as_a_service_through_a_cache_and_after_a_crash() -> Any<()> {
    let mut yard = Yard::open(|_| {}).await?;
    if let Some(runner) = yard.runner.take() {
        runner.stop().await;
    }
    let dir = tempfile::tempdir()?;
    let trust = yard.config.trust.clone().ok_or("no certificate")?;
    let (address, metrics) = (free_address()?, free_address()?);
    let cache = CacheNode::start(CacheConfig {
        upstream_certificates: Some(trust.clone()),
        listen: vec![address],
        tls: Some(Tls::Development),
        metrics_listen: Some(metrics),
        ..CacheConfig::new(&yard.server.url, dir.path().join("cache"))
    })
    .await?;
    let mut trusted = fs::read_to_string(&trust)?;
    trusted.push_str(&fs::read_to_string(dir.path().join("cache/development-tls/certificate.pem"))?);
    let both = dir.path().join("trusted.pem");
    fs::write(&both, trusted)?;
    let settings = dir.path().join("runner.toml");
    let config = Config {
        cache: Some(format!("https://127.0.0.1:{}", address.port())),
        trust: Some(both),
        cgroup: None,
        cpus: 2,
        memory_mb: 2048,
        ..yard.config.clone()
    };
    fs::write(&settings, settings_for(&config))?;

    let service = Service::start(&settings)?;
    let project = "[pipelines.test.jobs.slow]\nrun = ['cat big', 'sleep 5', 'echo end']\n";
    let run = yard.land(&[("oak.toml", project), ("big", "contents\n")]).await?;
    assert_eq!(run["state"], "passed", "{run:#}");
    assert!(yard.log(&run, "slow").await?.contains("contents"));
    let seen = measures(metrics).await?;
    let served: f64 = seen.iter().filter(|(name, _)| name.contains("objects")).map(|(_, value)| value).sum();
    assert!(served > 0.0, "nothing went through the cache: {seen:?}");

    let made = yard.change(&[("big", "other contents\n")])?;
    let id = yard.ana.land("ana", "app", made).await?;
    yard.last = Some(id);
    let jobs = config_jobs(&yard.config.data_dir);
    yard.until(|| async { Ok((jobs()? > 0).then_some(())) }).await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(service.tell(&["kill", "--signal=KILL"])?);
    service.gone().await?;
    assert!(jobs()? > 0, "a crash leaves the files of its job");
    let service = Service::start(&settings)?;
    yard.until(|| async { Ok((jobs()? == 0).then_some(())) }).await?;
    let deadline = Instant::now() + Duration::from_secs(150);
    let run = loop {
        let run = yard.run_of(&id).await?;
        if run["state"] == "passed" {
            break yard.details(&run["number"]).await?;
        }
        assert!(run["state"] != "failed" && Instant::now() < deadline, "{run:#}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(job(&run, "slow")["attempt"], 2, "{run:#}");
    assert!(yard.log(&run, "slow").await?.ends_with("$ echo end\nend\n"));
    assert!(service.tell(&["stop"])?);
    service.gone().await?;
    cache.stop().await;
    yard.close().await
}

fn config_jobs(data_dir: &Path) -> impl Fn() -> Any<usize> + use<> {
    let jobs = data_dir.join("jobs");
    move || Ok(if jobs.exists() { fs::read_dir(&jobs)?.count() } else { 0 })
}
