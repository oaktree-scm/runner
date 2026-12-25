use oaktree_client::ClientError;
use oaktree_crypto::{HybridKeypair, ObjectId};
use oaktree_runner::{Config, Runner};
use oaktree_testing::{Any, Bench, Made, Person, Server};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const CONTROLLERS: [&str; 3] = ["cpu", "memory", "pids"];
const PATIENCE: Duration = Duration::from_secs(60);

pub struct Yard {
    pub server: Server,
    pub ana: Person,
    pub bench: Bench,
    pub runner: Option<Runner>,
    pub config: Config,
    pub last: Option<ObjectId>,
    _cgroup: Cgroup,
    _dir: tempfile::TempDir,
}

pub fn target() -> Any<PathBuf> {
    let own = std::env::current_exe()?;
    let target = own.ancestors().find(|dir| dir.file_name().is_some_and(|name| name == "target"));
    Ok(target.ok_or("the tests are not in a target directory")?.to_path_buf())
}

pub fn guest() -> Any<PathBuf> {
    let place = target()?.join("guest");
    let triple = format!("{}-unknown-linux-musl", std::env::consts::ARCH);
    let built = Command::new(env!("CARGO"))
        .args(["build", "--quiet", "--release", "--package", "oaktree-guest", "--target", &triple])
        .arg("--target-dir")
        .arg(&place)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .status()?;
    if !built.success() {
        return Err(format!("could not build the guest; is the {triple} target installed?").into());
    }
    Ok(place.join(triple).join("release/oak-guest"))
}

fn own_cgroup() -> Any<PathBuf> {
    let text = fs::read_to_string("/proc/self/cgroup")?;
    let place = text.lines().find_map(|line| line.strip_prefix("0::/")).ok_or("no cgroup v2")?;
    let own = Path::new("/sys/fs/cgroup").join(place);
    for dir in own.ancestors().take_while(|dir| dir.starts_with("/sys/fs/cgroup")) {
        let given = fs::read_to_string(dir.join("cgroup.subtree_control")).unwrap_or_default();
        if CONTROLLERS.iter().all(|name| given.split_whitespace().any(|held| held == *name)) {
            let ours = dir.join(format!("oak-test-{}", std::process::id()));
            if fs::create_dir(&ours).is_ok() {
                return Ok(ours);
            }
        }
    }
    Err("no cgroup here can be divided; run the tests in a systemd user session".into())
}

impl Yard {
    pub async fn open(adjust: impl FnOnce(&mut Config)) -> Any<Self> {
        let server = Server::start().await?;
        let ana = server.person("ana").await?;
        ana.ask("repo.create", json!({ "org": "ana", "name": "app", "visibility": "public" })).await?;
        let dir = tempfile::tempdir()?;
        let key = HybridKeypair::generate()?;
        let key_file = dir.path().join("key");
        oaktree_storage::write_private_file(&key_file, key.to_hex().as_bytes())?;
        let cgroup = Cgroup(own_cgroup()?);
        let mut config = Config {
            server: server.url.clone(),
            id: String::new(),
            key_file,
            data_dir: dir.path().join("runner"),
            trust: Some(server.data_dir().join("development-tls/certificate.pem")),
            cache: None,
            cpus: 4,
            memory_mb: 4096,
            disk_mb_per_job: 1024,
            output_mb_per_job: 16,
            cgroup: Some(cgroup.0.clone()),
            guest: Some(guest()?),
            allow_private_networks: true,
            images: Default::default(),
            machines: None,
        };
        adjust(&mut config);
        let input = json!({
            "org": "ana", "name": "one", "public_key": key.public_key(),
            "accepts_untrusted": config.machines.is_some(),
        });
        let added = ana.ask("runner.set", input).await?;
        config.id = added["id"].as_str().ok_or("no id")?.to_string();
        let runner = Runner::start(config.clone()).await?;
        Ok(Self {
            server,
            ana,
            bench: Bench::default(),
            runner: Some(runner),
            config,
            last: None,
            _cgroup: cgroup,
            _dir: dir,
        })
    }

    pub fn change(&self, files: &[(&str, &str)]) -> Any<Made> {
        let files: Vec<(&str, Option<&[u8]>)> =
            files.iter().map(|(path, text)| (*path, Some(text.as_bytes()))).collect();
        self.bench.change("ana", &self.ana.key, self.last, &files, "a change")
    }

    pub async fn land(&mut self, files: &[(&str, &str)]) -> Any<Value> {
        let made = self.change(files)?;
        let id = self.ana.land("ana", "app", made).await?;
        if self.last.is_some_and(|last| last == id) {
            return Err("nothing landed".into());
        }
        self.last = Some(id);
        self.finished(&id).await
    }

    pub async fn run_of(&self, change: &ObjectId) -> Result<Value, ClientError> {
        let place = json!({ "org": "ana", "repo": "app", "change": change });
        Ok(self.ana.ask("run.list", place).await?["items"][0].clone())
    }

    pub async fn details(&self, number: &Value) -> Result<Value, ClientError> {
        self.ana.ask("run.get", json!({ "org": "ana", "repo": "app", "number": number })).await
    }

    pub async fn until<T, F>(&self, mut look: impl FnMut() -> F) -> Any<T>
    where
        F: Future<Output = Any<Option<T>>>,
    {
        let give_up = Instant::now() + PATIENCE;
        loop {
            if let Some(found) = look().await? {
                return Ok(found);
            }
            if Instant::now() > give_up {
                return Err("it never happened".into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub async fn finished(&self, change: &ObjectId) -> Any<Value> {
        self.until(|| async {
            let run = self.run_of(change).await?;
            let over = ["passed", "failed", "cancelled"].iter().any(|state| run["state"] == *state);
            Ok(if over { Some(self.details(&run["number"]).await?) } else { None })
        })
        .await
    }

    pub async fn log(&self, run: &Value, job: &str) -> Any<String> {
        let place = json!({ "org": "ana", "repo": "app", "number": run["number"], "job": job });
        let read = self.ana.ask("job.log", place).await?;
        Ok(read["text"].as_str().ok_or("no log")?.to_string())
    }

    pub async fn close(mut self) -> Any<()> {
        if let Some(runner) = self.runner.take() {
            runner.stop().await;
        }
        let left: Vec<_> = fs::read_dir(self.config.data_dir.join("jobs"))?.collect();
        if !left.is_empty() {
            return Err(format!("a job left its files behind: {left:?}").into());
        }
        self.server.node.stop().await;
        Ok(())
    }
}

struct Cgroup(PathBuf);

impl Drop for Cgroup {
    fn drop(&mut self) {
        for entry in fs::read_dir(&self.0).into_iter().flatten().flatten() {
            let _ = fs::write(entry.path().join("cgroup.kill"), "1");
            let _ = fs::remove_dir(entry.path());
        }
        let _ = fs::remove_dir(&self.0);
    }
}

pub fn job<'a>(run: &'a Value, name: &str) -> &'a Value {
    let jobs = run["details"].as_array().map_or(&[][..], Vec::as_slice);
    jobs.iter().find(|job| job["name"] == name).unwrap_or(&Value::Null)
}

const KERNEL_SHA256: &str = "e20e46d0c36c55c0d1014eb20576171b3f3d922260d9f792017aeff53af3d4f2";
const TOOLS: [&str; 18] = [
    "bash", "cat", "chmod", "curl", "dd", "env", "grep", "head", "id", "ls", "mkdir", "nproc",
    "rm", "sleep", "stat", "tail", "uname", "wc",
];

fn copy_into(root: &Path, file: &Path) -> Any<()> {
    let to = root.join(file.strip_prefix("/")?);
    if !to.exists() {
        fs::create_dir_all(to.parent().ok_or("no directory")?)?;
        fs::copy(file.canonicalize()?, to)?;
    }
    Ok(())
}

fn small_image(at: &Path) -> Any<PathBuf> {
    let root = at.join("root");
    for tool in TOOLS {
        let program = Path::new("/usr/bin").join(tool);
        copy_into(&root, &program)?;
        let needs = Command::new("ldd").arg(&program).output()?;
        for word in String::from_utf8(needs.stdout)?.split_whitespace() {
            if word.starts_with('/') {
                copy_into(&root, &Path::new("/usr").join(word.trim_start_matches("/usr").trim_start_matches('/')))?;
            }
        }
    }
    for (target, link) in
        [("bash", "usr/bin/sh"), ("usr/bin", "bin"), ("usr/lib", "lib"), ("usr/lib64", "lib64")]
    {
        std::os::unix::fs::symlink(target, root.join(link))?;
    }
    fs::create_dir_all(root.join("etc"))?;
    fs::write(root.join("etc/made-by"), "the image\n")?;
    let disk = at.join("image.ext4");
    oaktree_runner::make_disk(&root, &disk, 128)?;
    Ok(disk)
}

pub fn with_machines(config: &mut Config, at: &Path) -> Any<()> {
    let kernel = match std::env::var_os("OAK_GUEST_KERNEL") {
        Some(path) => path.into(),
        None => target()?.join("guest/vmlinux"),
    };
    if !kernel.exists() {
        return Err(format!(
            "put a guest kernel with SHA-256 {KERNEL_SHA256} at {}, or name one in OAK_GUEST_KERNEL",
            kernel.display()
        )
        .into());
    }
    config.machines = Some(oaktree_runner::config::Machines {
        firecracker: "/usr/bin/firecracker".into(),
        kernel,
        kernel_sha256: KERNEL_SHA256.to_string(),
    });
    let image = oaktree_runner::config::Image {
        directory: Some("/".into()),
        disk: Some(small_image(at)?),
    };
    config.images.insert("default".to_string(), image);
    Ok(())
}
