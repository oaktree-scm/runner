use crate::link::{Place, Stream};
use oaktree_guest::{
    CONTROL_PORT, FromGuest, LARGEST_PIECE, LinkError, PROXY_ADDRESS, PROXY_PORT, WORK_DIR, Work,
    receive, send,
};
use rustix::process::{Pid, Signal, kill_process_group};
use std::fs::File;
use std::io::{self, PipeWriter, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

const LAST_WORDS: Duration = Duration::from_secs(2);

struct Host(Mutex<Stream>);

impl Host {
    fn lock(&self) -> MutexGuard<'_, Stream> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn tell(&self, message: &FromGuest) -> Result<(), LinkError> {
        send(&mut *self.lock(), message)
    }
}

fn pass_along(mut from: impl Read, mut to: impl Write) {
    let mut piece = vec![0u8; 64 * 1024];
    while let Ok(read @ 1..) = from.read(&mut piece) {
        if to.write_all(&piece[..read]).is_err() {
            break;
        }
    }
}

fn connect_through(place: Place, inside: TcpStream) -> io::Result<()> {
    let outside = place.connect(PROXY_PORT)?;
    let (inside_too, outside_too) = (inside.try_clone()?, outside.try_clone()?);
    thread::spawn(move || {
        pass_along(&inside_too, &mut { outside_too.try_clone()? });
        outside_too.shutdown(Shutdown::Write)
    });
    pass_along(outside, &inside);
    inside.shutdown(Shutdown::Both)
}

fn open_proxy(place: Place) -> io::Result<()> {
    let listener = TcpListener::bind(PROXY_ADDRESS)?;
    thread::spawn(move || {
        for inside in listener.incoming().flatten() {
            thread::spawn(move || connect_through(place, inside));
        }
    });
    Ok(())
}

fn shell(line: &str, work: &Work, print: &PipeWriter, owner: Option<(u32, u32)>) -> io::Result<Command> {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-e", "-c", line])
        .env_clear()
        .envs(&work.env)
        .current_dir(WORK_DIR)
        .stdin(Stdio::null())
        .stdout(print.try_clone()?)
        .stderr(print.try_clone()?)
        .process_group(0);
    if let Some((uid, gid)) = owner {
        command.uid(uid).gid(gid);
    }
    Ok(command)
}

fn run_lines(work: &Work, mut print: PipeWriter, owner: Option<(u32, u32)>) -> (i32, Option<String>) {
    let mut groups = Vec::new();
    let mut ended = (0, None);
    for line in &work.run {
        let _ = writeln!(print, "$ {line}");
        let started = shell(line, work, &print, owner).and_then(|mut command| command.spawn());
        let outcome = started.and_then(|mut child| {
            groups.extend(i32::try_from(child.id()).ok().and_then(Pid::from_raw));
            child.wait()
        });
        match outcome {
            Ok(status) if status.success() => {}
            Ok(status) => {
                let signal = status.signal().map(|signal| 128 + signal);
                ended = (status.code().or(signal).unwrap_or(1), None);
                break;
            }
            Err(error) => {
                ended = (127, Some(format!("the image's /bin/sh could not start: {error}")));
                break;
            }
        }
    }
    for group in groups {
        let _ = kill_process_group(group, Signal::KILL);
    }
    ended
}

struct Outputs<'a> {
    host: &'a Host,
    bytes_left: u64,
    files_left: u32,
}

impl Outputs<'_> {
    fn send_file(&mut self, path: &str, on_disk: &Path) -> Result<(), String> {
        let explain = |error: io::Error| format!("the output '{path}' could not be read: {error}");
        let mut file = File::open(on_disk).map_err(explain)?;
        let about = file.metadata().map_err(explain)?;
        self.files_left = self
            .files_left
            .checked_sub(1)
            .ok_or("it kept too many output files")?;
        self.bytes_left = self
            .bytes_left
            .checked_sub(about.len())
            .ok_or("its output files are too large")?;
        let lost = |error: LinkError| error.to_string();
        self.host
            .tell(&FromGuest::File {
                path: path.to_string(),
                size: about.len(),
                executable: about.permissions().mode() & 0o111 != 0,
            })
            .map_err(lost)?;
        let mut left = about.len();
        while left > 0 {
            let mut piece = vec![0u8; usize::try_from(left).unwrap_or(LARGEST_PIECE).min(LARGEST_PIECE)];
            file.read_exact(&mut piece).map_err(explain)?;
            left -= piece.len() as u64;
            self.host.tell(&FromGuest::Piece(piece)).map_err(lost)?;
        }
        Ok(())
    }

    fn send_all(&mut self, path: &str) -> Result<(), String> {
        let on_disk = Path::new(WORK_DIR).join(path);
        let explain = |error: io::Error| match error.kind() {
            io::ErrorKind::NotFound => format!("it did not make its output '{path}'"),
            _ => format!("the output '{path}' could not be read: {error}"),
        };
        let about = on_disk.symlink_metadata().map_err(explain)?;
        if about.is_file() {
            return self.send_file(path, &on_disk);
        }
        if about.is_dir() {
            let mut names = Vec::new();
            for entry in std::fs::read_dir(&on_disk).map_err(explain)? {
                let name = entry.map_err(explain)?.file_name();
                names.push(name.into_string().map_err(|_| {
                    format!("the output '{path}' holds a file whose name is not text")
                })?);
            }
            names.sort();
            for name in names {
                self.send_all(&format!("{path}/{name}"))?;
            }
        }
        Ok(())
    }
}

pub fn serve(place: Place) -> Result<(), Box<dyn std::error::Error>> {
    let mut stream = place.connect(CONTROL_PORT)?;
    let work: Work = receive(&mut stream)?;
    if work.proxied {
        open_proxy(place)?;
    }
    let host = Arc::new(Host(Mutex::new(stream)));
    let (mut printed, print) = io::pipe()?;
    let (finished, all_printed) = mpsc::channel::<()>();
    let to = Arc::clone(&host);
    thread::spawn(move || {
        let _finished = finished;
        let mut piece = vec![0u8; LARGEST_PIECE];
        while let Ok(read @ 1..) = printed.read(&mut piece) {
            if to.tell(&FromGuest::Printed(piece[..read].to_vec())).is_err() {
                break;
            }
        }
    });
    let owner = match place {
        Place::Sandbox => None,
        Place::Machine => {
            let about = std::fs::metadata(WORK_DIR)?;
            Some((about.uid(), about.gid()))
        }
    };
    let (code, mut failure) = run_lines(&work, print, owner);
    let _ = all_printed.recv_timeout(LAST_WORDS);
    let mut outputs = Outputs {
        host: &host,
        bytes_left: work.largest_outputs,
        files_left: work.most_outputs,
    };
    for path in &work.outputs {
        if let Err(reason) = outputs.send_all(path)
            && code == 0
            && failure.is_none()
        {
            failure = Some(reason);
        }
    }
    Ok(host.tell(&FromGuest::Ended { code, failure })?)
}
