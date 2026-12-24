use crate::support::{Yard, job};
use oaktree_server::config::Tls;
use oaktree_server::{CacheConfig, CacheNode};
use oaktree_testing::scrape::measures;
use oaktree_testing::{Any, free_address};
use std::fs;
use std::path::Path;
use std::process::Command;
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
    let config = &yard.config;
    let settings = dir.path().join("runner.toml");
    let text = format!(
        "server = \"{}\"\nid = \"{}\"\nkey_file = \"{}\"\ndata_dir = \"{}\"\ntrust = \"{}\"\n\
         cache = \"https://127.0.0.1:{}\"\nguest = \"{}\"\ncpus = 2\nmemory_mb = 2048\n\
         disk_mb_per_job = 1024\nallow_private_networks = true\n",
        config.server,
        config.id,
        config.key_file.display(),
        config.data_dir.display(),
        both.display(),
        address.port(),
        config.guest.as_ref().ok_or("no guest")?.display(),
    );
    fs::write(&settings, text)?;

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
