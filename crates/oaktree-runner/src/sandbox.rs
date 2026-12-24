use crate::RunnerError;
use crate::limits::Cage;
use oaktree_guest::layout::{Piece, own_settings, pieces};
use oaktree_guest::{HOME_DIR, LINK_DIR, WORK_DIR};
use std::ffi::OsString;
use std::fs;
use std::io::{self, PipeReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::{self, JoinHandle};

const GUEST: &str = "/run/oak-guest";
const ENTER_CAGE: &str = "echo 0 > \"$1/cgroup.procs\" && shift && exec \"$@\"";
const LAST_WORDS: usize = 16 * 1024;

pub fn own_ids() -> (u32, u32) {
    (rustix::process::geteuid().as_raw(), rustix::process::getegid().as_raw())
}

pub struct JobDir(PathBuf);

impl JobDir {
    pub fn create(path: PathBuf) -> Result<Self, RunnerError> {
        let dir = Self(path);
        for name in ["", "etc", "home", "link", "overlay", "tmp", "tree", "work"] {
            let path = dir.0.join(name);
            fs::create_dir(&path).map_err(|e| RunnerError::File(path, e))?;
        }
        let (uid, gid) = own_ids();
        for (name, content) in own_settings(uid, gid) {
            let path = dir.0.join("etc").join(name);
            fs::write(&path, content).map_err(|e| RunnerError::File(path, e))?;
        }
        Ok(dir)
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    pub fn root(&self) -> &Path {
        &self.0
    }
}

pub struct Jail(Vec<OsString>);

impl Jail {
    pub fn new(image: &Path) -> Result<Self, RunnerError> {
        let (uid, gid) = own_ids();
        let mut jail = Self(Vec::new());
        jail.set(&["--unshare-user", "--unshare-all", "--die-with-parent", "--new-session"]);
        jail.set(&["--disable-userns", "--cap-drop", "ALL", "--hostname", "job", "--clearenv"]);
        jail.set(&["--uid", &uid.to_string(), "--gid", &gid.to_string()]);
        let found = pieces(image).map_err(|e| RunnerError::File(image.to_path_buf(), e))?;
        for piece in found {
            match piece {
                Piece::Tree { from, to } => jail.see(&from, &to),
                Piece::Link { target, to } => {
                    jail.0.extend(["--symlink".into(), target.into(), to.into()]);
                }
            }
        }
        jail.set(&["--proc", "/proc", "--dev", "/dev"]);
        Ok(jail)
    }

    pub fn set(&mut self, arguments: &[&str]) {
        self.0.extend(arguments.iter().map(OsString::from));
    }

    fn place(&mut self, how: &str, from: &Path, to: &str) {
        self.0.extend([how.into(), from.into(), to.into()]);
    }

    pub fn see(&mut self, from: &Path, to: &str) {
        self.place("--ro-bind", from, to);
    }

    pub fn change(&mut self, from: &Path, to: &str) {
        self.place("--bind", from, to);
    }

    pub fn device(&mut self, path: &str) {
        self.place("--dev-bind", Path::new(path), path);
    }

    pub fn start(mut self, cage: &Cage, command: &[&str]) -> Result<Running, RunnerError> {
        self.set(&["--remount-ro", "/", "--"]);
        self.set(command);
        let (printed, print) = io::pipe().map_err(|e| RunnerError::Setup(e.to_string()))?;
        let failed = |e: io::Error| RunnerError::Setup(format!("could not start a sandbox: {e}"));
        let child = Command::new("/bin/sh")
            .args(["-c", ENTER_CAGE, "sh"])
            .arg(cage.dir())
            .arg("bwrap")
            .args(&self.0)
            .stdin(Stdio::null())
            .stdout(print.try_clone().map_err(failed)?)
            .stderr(print)
            .spawn()
            .map_err(failed)?;
        Ok(Running {
            child,
            last_words: thread::spawn(move || keep_the_end(printed)),
        })
    }
}

fn keep_the_end(mut printed: PipeReader) -> String {
    let mut kept = Vec::new();
    let mut piece = [0u8; 4096];
    while let Ok(read @ 1..) = printed.read(&mut piece) {
        kept.extend_from_slice(&piece[..read]);
        let extra = kept.len().saturating_sub(LAST_WORDS);
        kept.drain(..extra);
    }
    String::from_utf8_lossy(&kept).trim().to_string()
}

pub struct Running {
    child: Child,
    last_words: JoinHandle<String>,
}

impl Running {
    pub fn has_ended(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    pub fn end(mut self, cage: &Cage) -> String {
        cage.kill();
        let _ = self.child.wait();
        self.last_words.join().unwrap_or_default()
    }
}

pub fn start_plain(
    dir: &JobDir,
    image: &Path,
    guest: &Path,
    cage: &Cage,
) -> Result<Running, RunnerError> {
    let mut jail = Jail::new(image)?;
    let settings = own_settings(0, 0);
    for (name, _) in &settings {
        jail.see(&dir.path("etc").join(name), &format!("/etc/{name}"));
    }
    jail.see(guest, GUEST);
    jail.see(&dir.path("link"), LINK_DIR);
    jail.0.extend(["--overlay-src".into(), dir.path("tree").into()]);
    jail.0.extend(["--overlay".into(), dir.path("work").into(), dir.path("overlay").into()]);
    jail.set(&[WORK_DIR, "--chdir", WORK_DIR]);
    jail.change(&dir.path("home"), HOME_DIR);
    jail.change(&dir.path("tmp"), "/tmp");
    jail.start(cage, &[GUEST, "sandbox"])
}
