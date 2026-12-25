use crate::config::Image;
use crate::limits::{Cage, Limits};
use crate::log::JobLog;
use crate::machine::{MachineRoom, OVERHEAD_MB, Shape};
use crate::proxy::{Gate, Proxy};
use crate::sandbox::{JobDir, Running, start_plain};
use crate::watch::{Duty, Stopped, Watch};
use crate::{Config, RunnerError};
use oaktree_client::remote::Remote;
use oaktree_client::{Client, ClientError, Identity};
use oaktree_core::RepoPath;
use oaktree_crypto::{HybridKemKeypair, HybridKeypair, ObjectId};
use oaktree_guest::{
    CONTROL_PORT, FromGuest, HOME_DIR, PROXY_ADDRESS, PROXY_PORT, Work, link_name, receive, send,
};
use oaktree_mount::{Seen, TreeMount, make_room, write_tree};
use oaktree_platform::egress::EgressRules;
use oaktree_platform::job_cache::{MOST_OBSERVED, Observed};
use oaktree_platform::pipeline_spec::HostRule;
use oaktree_platform::redact::Redactor;
use oaktree_platform::runners::{
    JOB_RECEIPT, JobReceipt, JobReport, LeasePlace, LeasedJob, MOST_OUTPUTS, OutputFile,
};
use oaktree_platform::secrets::job_secret_context;
use oaktree_storage::{SegmentCas, SegmentCasConfig};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use url::Url;

const LONGEST_FAILURE: usize = 4096;
const TIME_TO_BOOT: Duration = Duration::from_secs(60);
const LOOK_EVERY: Duration = Duration::from_millis(5);
const TRY_AGAIN: Duration = Duration::from_secs(2);
const USUAL_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

pub struct Workshop {
    pub config: Config,
    pub client: Arc<Client>,
    pub key: Arc<HybridKeypair>,
    pub limits: Limits,
    pub guest: PathBuf,
    pub machines: Option<MachineRoom>,
    pub runtime: Handle,
    pub shutting_down: Arc<AtomicBool>,
}

struct Printed {
    code: i32,
    failure: Option<String>,
    outputs: Vec<OutputFile>,
}

enum Verdict {
    Ended(JobReport),
    GiveBack(String),
    Lost,
}

struct Setting<'a> {
    shop: &'a Workshop,
    leased: &'a LeasedJob,
    dir: JobDir,
    cage: Arc<Cage>,
    cas: Arc<SegmentCas>,
    remote: Arc<Remote>,
}

fn place_of(leased: &LeasedJob) -> LeasePlace {
    LeasePlace {
        repo_id: leased.repo_id.clone(),
        run: leased.job.run,
        job: leased.job.name.clone(),
        lease: leased.lease.clone(),
    }
}

fn setup(error: impl std::fmt::Display) -> RunnerError {
    RunnerError::Setup(error.to_string())
}

impl Workshop {
    fn needs_a_machine(leased: &LeasedJob) -> bool {
        !leased.job.trusted || leased.job.lease.as_ref().is_none_or(|lease| lease.hosted)
    }

    fn own_server(&self) -> Option<(String, u16)> {
        let url = Url::parse(&self.config.server).ok()?;
        Some((url.host_str()?.to_string(), url.port_or_known_default()?))
    }

    fn secrets(&self, leased: &LeasedJob, seal: &HybridKemKeypair) -> Result<Vec<(String, Vec<u8>)>, RunnerError> {
        leased
            .secrets
            .iter()
            .map(|secret| {
                let context = job_secret_context(&leased.repo_id, &leased.lease, &secret.name);
                Ok((secret.name.clone(), seal.open(&context, &secret.envelope)?))
            })
            .collect()
    }

    fn environment(
        &self,
        leased: &LeasedJob,
        rules: &[HostRule],
        secrets: &[(String, Vec<u8>)],
    ) -> Result<BTreeMap<String, String>, RunnerError> {
        let mut env: BTreeMap<String, String> = [
            ("PATH", USUAL_PATH),
            ("HOME", HOME_DIR),
            ("USER", "job"),
            ("LANG", "C.UTF-8"),
            ("TMPDIR", "/tmp"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .into();
        env.extend(leased.env.clone());
        if !rules.is_empty() {
            for name in ["http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
                env.insert(name.to_string(), format!("http://{PROXY_ADDRESS}"));
            }
            for name in ["no_proxy", "NO_PROXY"] {
                env.insert(name.to_string(), "localhost,127.0.0.1,::1".to_string());
            }
        }
        let may_call_home = leased.job.trusted
            && self
                .own_server()
                .is_some_and(|(host, port)| rules.iter().any(|rule| rule.covers(&host, port)));
        if may_call_home {
            env.insert("OAK_TOKEN".to_string(), leased.token.token.clone());
        }
        for (name, value) in secrets {
            let value = String::from_utf8(value.clone())
                .map_err(|_| setup(format!("the secret '{name}' is not text")))?;
            env.insert(name.clone(), value);
        }
        Ok(env)
    }

    pub fn do_job(&self, leased: &LeasedJob, seal: &HybridKemKeypair) {
        let started = Instant::now();
        let verdict = self.try_job(leased, seal).unwrap_or_else(|error| {
            Verdict::GiveBack(error.to_string())
        });
        let told = match &verdict {
            Verdict::Ended(report) => self.report(leased, report),
            Verdict::GiveBack(reason) => {
                tracing::warn!(run = leased.job.run, job = leased.job.name, reason, "gave a job back");
                let input = json!({ "place": place_of(leased), "reason": reason });
                self.runtime.block_on(self.client.ask::<Value>("runner.give_back", input)).map(|_| ())
            }
            Verdict::Lost => Ok(()),
        };
        match told {
            Ok(()) => tracing::info!(
                run = leased.job.run,
                job = leased.job.name,
                took_ms = started.elapsed().as_millis() as u64,
                "a job is done"
            ),
            Err(error) => {
                tracing::error!(run = leased.job.run, job = leased.job.name, %error, "could not report a job");
            }
        }
    }

    fn report(&self, leased: &LeasedJob, report: &JobReport) -> Result<(), ClientError> {
        let receipt = JobReceipt {
            repo_id: &leased.repo_id,
            run: leased.job.run,
            job: &leased.job.name,
            attempt: leased.job.attempt,
            lease: &leased.lease,
            change: leased.job.change,
            tree: leased.job.tree,
            report,
        };
        let signature = self.key.sign(JOB_RECEIPT, &receipt.signing_bytes()?);
        let give_up = Instant::now() + Duration::from_secs(80);
        loop {
            let input = json!({
                "place": place_of(leased), "report": report, "signature": signature,
            });
            match self.runtime.block_on(self.client.ask::<Value>("runner.finish", input)) {
                Err(error) if error.status().is_none() && Instant::now() < give_up => {
                    thread::sleep(TRY_AGAIN);
                }
                outcome => return outcome.map(|_| ()),
            }
        }
    }

    fn try_job(&self, leased: &LeasedJob, seal: &HybridKemKeypair) -> Result<Verdict, RunnerError> {
        let spec = &leased.job.spec;
        let in_a_machine = Self::needs_a_machine(leased);
        let overhead = if in_a_machine { OVERHEAD_MB } else { 0 };
        let dir = JobDir::create(self.config.data_dir.join("jobs").join(&leased.lease))?;
        let cage = Arc::new(self.limits.cage(&leased.lease, spec.cpus, spec.memory_mb + overhead)?);
        let watch = Watch::start(
            Arc::clone(&cage),
            Duty {
                client: Arc::clone(&self.client),
                runtime: self.runtime.clone(),
                place: place_of(leased),
                expires_at_ns: leased.expires_at_ns,
                dir: dir.root().to_path_buf(),
                disk_mb: self.config.disk_mb_per_job,
                shutting_down: Arc::clone(&self.shutting_down),
            },
        );
        let identity = Identity::Token {
            token: leased.token.token.clone(),
            key: None,
        };
        let client = self.config.client(identity)?;
        let cas = Arc::new(SegmentCas::open(dir.path("cas"), SegmentCasConfig::default())?);
        let remote = Arc::new(Remote::new(client, self.runtime.clone(), &leased.org, &leased.repo));
        remote.serve(&cas);
        let setting = Setting {
            shop: self,
            leased,
            dir,
            cage,
            cas,
            remote,
        };
        let outcome = setting.run(&watch, in_a_machine, seal);
        drop(watch);
        setting.clean_up();
        outcome
    }
}

impl Setting<'_> {
    fn clean_up(self) {
        let root = self.dir.root().to_path_buf();
        drop(self);
        if let Err(error) = remove_all(&root) {
            tracing::warn!(%error, dir = %root.display(), "could not remove a job's files");
        }
    }

    fn put_inputs(&self) -> Result<(), RunnerError> {
        let blobs: Vec<ObjectId> = self.leased.inputs.iter().map(|input| input.blob).collect();
        self.cas.bring_blobs(&blobs)?;
        for input in &self.leased.inputs {
            let work = self.dir.path("work");
            let place = make_room(&work, &input.path).map_err(|e| RunnerError::File(work, e))?;
            let failed = |e| RunnerError::File(place.clone(), e);
            let mut file = fs::File::create_new(&place).map_err(failed)?;
            self.cas.copy_blob(&input.blob, &mut file)?;
            let mode = if input.executable { 0o755 } else { 0o644 };
            fs::set_permissions(&place, fs::Permissions::from_mode(mode)).map_err(failed)?;
        }
        Ok(())
    }

    fn hidden_paths(&self) -> Result<Vec<RepoPath>, RunnerError> {
        let job = &self.leased.job;
        let history = self
            .remote
            .history(&job.change.to_hex(), &[], 1)?
            .ok_or_else(|| setup("the server no longer has this change"))?;
        if history.tree != job.tree {
            return Err(setup("the server named a different tree for this change"));
        }
        Ok(history.hidden)
    }

    fn open_gate(&self, rules: Vec<HostRule>, log: &JobLog) -> Result<Option<Proxy>, RunnerError> {
        if rules.is_empty() {
            return Ok(None);
        }
        let at = self.dir.path("link").join(link_name(PROXY_PORT));
        let gate = Gate {
            rules,
            egress: EgressRules {
                allow_private_networks: self.shop.config.allow_private_networks,
            },
            own_server: self.shop.own_server(),
            notes: log.sender(),
        };
        let opened = gate.open(&at, &self.shop.runtime);
        opened.map(Some).map_err(|e| RunnerError::File(at, e))
    }

    fn start(&self, image: &Path, in_a_machine: bool) -> Result<Running, RunnerError> {
        let spec = &self.leased.job.spec;
        match &self.shop.machines {
            Some(room) if in_a_machine => {
                let shape = Shape {
                    cpus: spec.cpus,
                    memory_mb: spec.memory_mb,
                    disk_mb: self.shop.config.disk_mb_per_job,
                };
                room.start(&self.dir, image, &shape, &self.cage)
            }
            None if in_a_machine => Err(setup("this runner has no virtual machines")),
            _ => start_plain(&self.dir, image, &self.shop.guest, &self.cage),
        }
    }

    fn wait_for_guest(&self, listener: &UnixListener, running: &mut Running) -> Option<UnixStream> {
        let give_up = Instant::now() + TIME_TO_BOOT;
        while Instant::now() < give_up {
            if let Ok((stream, _)) = listener.accept() {
                return stream.set_nonblocking(false).ok().map(|()| stream);
            }
            if running.has_ended() {
                return None;
            }
            thread::sleep(LOOK_EVERY);
        }
        None
    }

    fn listen(&self, mut stream: UnixStream, work: &Work, log: &JobLog) -> Result<Printed, RunnerError> {
        send(&mut stream, work)?;
        let mut outputs = Vec::new();
        let mut file: Option<(OutputFile, Vec<u8>)> = None;
        let mut left = work.largest_outputs;
        loop {
            let message = receive(&mut stream)?;
            if let Some((mut whole, bytes)) = file.take_if(|_| !matches!(message, FromGuest::Piece(_))) {
                if bytes.len() as u64 != whole.size {
                    return Err(setup("an output file was cut short"));
                }
                whole.blob = self.cas.put_blob_bytes(&bytes)?;
                outputs.push(whole);
            }
            match message {
                FromGuest::Printed(bytes) => log.print(bytes),
                FromGuest::File {
                    path,
                    size,
                    executable,
                } => {
                    let path = RepoPath::new(path).map_err(setup)?;
                    let wanted = self.leased.job.spec.outputs.iter();
                    if !wanted.into_iter().any(|asked| path.matches_prefix(asked)) {
                        return Err(setup(format!("'{path}' is not one of the job's outputs")));
                    }
                    left = left
                        .checked_sub(size)
                        .filter(|_| outputs.len() < MOST_OUTPUTS)
                        .ok_or_else(|| setup("the job sent too many output files"))?;
                    let kept = OutputFile {
                        path,
                        blob: ObjectId::default(),
                        size,
                        executable,
                    };
                    file = Some((kept, Vec::new()));
                }
                FromGuest::Piece(piece) => match &mut file {
                    Some((whole, bytes)) if (bytes.len() + piece.len()) as u64 <= whole.size => {
                        bytes.extend_from_slice(&piece);
                    }
                    _ => return Err(setup("an output file is longer than it said")),
                },
                FromGuest::Ended { code, failure } => {
                    return Ok(Printed {
                        code,
                        failure,
                        outputs,
                    });
                }
            }
        }
    }

    fn upload(&self, outputs: &[OutputFile]) -> Result<(), RunnerError> {
        let mut ids: Vec<ObjectId> = outputs.iter().map(|output| output.blob).collect();
        for output in outputs {
            ids.extend(self.cas.blob_descriptor(&output.blob)?.chunk_ids());
        }
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return Ok(());
        }
        let missing = self.remote.missing(&ids)?;
        let frames = missing.iter().map(|id| {
            let frame = self.cas.get_raw_wire_frame(id);
            frame.map_err(|error| ClientError::Platform(error.into()))
        });
        self.remote.upload(frames)?;
        Ok(())
    }

    fn observed(&self, seen: Seen) -> Option<Observed> {
        let small = seen.files.len() + seen.directories.len() <= MOST_OBSERVED;
        (small && self.leased.job.spec.is_repeatable()).then_some(Observed {
            files: seen.files,
            directories: seen.directories,
        })
    }

    fn run(
        &self,
        watch: &Watch,
        in_a_machine: bool,
        seal: &HybridKemKeypair,
    ) -> Result<Verdict, RunnerError> {
        let spec = &self.leased.job.spec;
        let Image { directory, disk } = self.shop.config.image(spec.image.as_deref()).unwrap_or_default();
        let Some(image) = (if in_a_machine { disk } else { directory }) else {
            let kind = if in_a_machine { "disk" } else { "directory" };
            return Ok(Verdict::Ended(refused(format!(
                "this runner has no {kind} for the image '{}'",
                spec.image.as_deref().unwrap_or("default")
            ))));
        };
        let secrets = self.shop.secrets(self.leased, seal)?;
        let rules =
            spec.hosts.iter().map(|host| HostRule::parse(host)).collect::<Result<Vec<_>, _>>()?;
        let work = Work {
            run: spec.run.clone(),
            env: self.shop.environment(self.leased, &rules, &secrets)?,
            outputs: spec.outputs.iter().map(ToString::to_string).collect(),
            largest_outputs: self.shop.config.output_mb_per_job << 20,
            most_outputs: MOST_OUTPUTS as u32,
            proxied: !rules.is_empty(),
        };
        let token = self.leased.token.token.as_bytes();
        let hide = secrets.iter().map(|(_, value)| value.as_slice()).chain([token]);
        let log = JobLog::start(
            Arc::clone(&self.shop.client),
            self.shop.runtime.clone(),
            place_of(self.leased),
            Redactor::new(hide),
        );
        let hidden = self.hidden_paths()?;
        let tree = &self.leased.job.tree;
        let mount = if in_a_machine {
            write_tree(&self.cas, tree, &hidden, &self.dir.path("work"))?;
            None
        } else {
            let at = self.dir.path("tree");
            let mount = TreeMount::start(Arc::clone(&self.cas), *tree, hidden, &at);
            Some(mount.map_err(|e| RunnerError::File(at, e))?)
        };
        self.put_inputs()?;
        let control = self.dir.path("link").join(link_name(CONTROL_PORT));
        let listener = UnixListener::bind(&control)
            .and_then(|listener| listener.set_nonblocking(true).map(|()| listener))
            .map_err(|e| RunnerError::File(control, e))?;
        let gate = self.open_gate(rules, &log)?;

        let began = Instant::now();
        watch.allow(Duration::from_secs(u64::from(spec.timeout_seconds.as_seconds())));
        let mut running = self.start(&image, in_a_machine)?;
        let guest = self.wait_for_guest(&listener, &mut running);
        let started = guest.is_some();
        let printed = match guest {
            Some(stream) => self.listen(stream, &work, &log),
            None => Err(setup("the sandbox did not start")),
        };
        let stopped = watch.stopped();
        let usage = self.cage.usage();
        let duration = began.elapsed();
        let last_words = running.end(&self.cage);
        drop(gate);
        let seen = mount.map(|mount| {
            let seen = mount.seen();
            if let Err(error) = mount.stop() {
                tracing::warn!(%error, "a job's files are still mounted");
            }
            seen
        });

        let failure = match stopped {
            Some(Stopped::LeaseLost) => return Ok(Verdict::Lost),
            Some(Stopped::ShuttingDown) => {
                return Ok(Verdict::GiveBack("the runner is shutting down".to_string()));
            }
            Some(Stopped::OutOfTime) => {
                Some(format!("it ran out of time after {} seconds", spec.timeout_seconds.as_seconds()))
            }
            Some(Stopped::TooMuchDisk) => {
                Some(format!("it used more than {} MB of disk", self.shop.config.disk_mb_per_job))
            }
            None if usage.ran_out_of_memory => {
                Some(format!("it used more than {} MB of memory", spec.memory_mb))
            }
            None => None,
        };
        if let Some(trouble) = seen.as_ref().and_then(|seen| seen.trouble.clone()) {
            return Ok(Verdict::GiveBack(format!("could not read the files: {trouble}")));
        }
        let mut printed = match printed {
            Ok(printed) => printed,
            Err(_) if failure.is_some() => Printed {
                code: 137,
                failure: None,
                outputs: Vec::new(),
            },
            Err(error) if !started => {
                return Ok(Verdict::GiveBack(format!("{error}: {last_words}")));
            }
            Err(error) => Printed {
                code: 1,
                failure: Some(format!("the job's sandbox stopped: {error}")),
                outputs: Vec::new(),
            },
        };
        printed.failure = failure
            .or(printed.failure)
            .map(|reason| reason.chars().take(LONGEST_FAILURE).collect());
        if let Some(reason) = &printed.failure {
            log.print(format!("[failed] {reason}\n").into_bytes());
        }
        log.finish()?;
        self.upload(&printed.outputs)?;
        Ok(Verdict::Ended(JobReport {
            exit_code: printed.code,
            failure: printed.failure,
            duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
            cpu_ms: usage.cpu_ms,
            highest_memory_mb: usage.highest_memory_mb,
            outputs: printed.outputs,
            observed: seen.and_then(|seen| self.observed(seen)),
        }))
    }
}

fn refused(reason: String) -> JobReport {
    JobReport {
        exit_code: 1,
        failure: Some(reason),
        duration_ms: 0,
        cpu_ms: 0,
        highest_memory_mb: 0,
        outputs: Vec::new(),
        observed: None,
    }
}

pub fn remove_all(dir: &Path) -> std::io::Result<()> {
    let _ = std::process::Command::new("fusermount3")
        .args(["-u", "-z", "-q"])
        .arg(dir.join("tree"))
        .stderr(std::process::Stdio::null())
        .status();
    make_removable(dir);
    fs::remove_dir_all(dir)
}

fn make_removable(dir: &Path) {
    let Ok(about) = dir.symlink_metadata() else {
        return;
    };
    if !about.is_dir() {
        return;
    }
    if about.permissions().mode() & 0o700 != 0o700 {
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        make_removable(&entry.path());
    }
}
