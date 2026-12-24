use oaktree_guest::loopback::start_loopback;
use oaktree_guest::layout::{Piece, own_settings, pieces};
use oaktree_guest::{HOME_DIR, WORK_DIR};
use rustix::mount::{MountFlags, mount, mount_bind_recursive, mount_remount};
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::Path;

const IMAGE: &str = "/image";
const SCRATCH: &str = "/scratch";
const ROOT: &str = "/job";

fn mount_at(what: &str, at: &str, kind: &str, flags: MountFlags) -> io::Result<()> {
    fs::create_dir_all(at)?;
    mount(what, at, kind, flags, None)
        .map_err(|error| io::Error::other(format!("could not mount {what} at {at}: {error}")))
}

fn bind(from: &Path, to: &Path) -> io::Result<()> {
    if from.is_dir() {
        fs::create_dir_all(to)?;
    } else {
        if let Some(above) = to.parent() {
            fs::create_dir_all(above)?;
        }
        fs::write(to, "")?;
    }
    Ok(mount_bind_recursive(from, to)?)
}

pub fn prepare() -> io::Result<()> {
    let plain = MountFlags::NOSUID | MountFlags::NODEV;
    mount_at("dev", "/dev", "devtmpfs", MountFlags::NOSUID)?;
    mount_at("/dev/vda", IMAGE, "ext4", plain | MountFlags::RDONLY)?;
    mount_at("/dev/vdb", SCRATCH, "ext4", plain | MountFlags::NOATIME)?;
    mount_at("root", ROOT, "tmpfs", plain)?;
    let root = Path::new(ROOT);
    let inside = |path: &str| root.join(path.trim_start_matches('/'));
    for piece in pieces(Path::new(IMAGE))? {
        match piece {
            Piece::Tree { from, to } => bind(&from, &inside(&to))?,
            Piece::Link { target, to } => {
                let place = inside(&to);
                if let Some(above) = place.parent() {
                    fs::create_dir_all(above)?;
                }
                symlink(target, place)?;
            }
        }
    }
    let scratch = Path::new(SCRATCH);
    let owner = fs::metadata(scratch.join("work"))?;
    fs::create_dir_all(inside("/etc"))?;
    for (name, content) in own_settings(owner.uid(), owner.gid()) {
        fs::write(inside("/etc").join(name), content)?;
    }
    for (from, to) in [("work", WORK_DIR), ("home", HOME_DIR), ("tmp", "/tmp")] {
        bind(&scratch.join(from), &inside(to))?;
    }
    let dev = format!("{ROOT}/dev");
    mount_at("proc", &format!("{ROOT}/proc"), "proc", plain | MountFlags::NOEXEC)?;
    mount_at("dev", &dev, "devtmpfs", MountFlags::NOSUID)?;
    mount_at("pts", &format!("{dev}/pts"), "devpts", MountFlags::NOSUID)?;
    mount_at("shm", &format!("{dev}/shm"), "tmpfs", plain)?;
    for (target, name) in [
        ("/proc/self/fd", "fd"),
        ("/proc/self/fd/0", "stdin"),
        ("/proc/self/fd/1", "stdout"),
        ("/proc/self/fd/2", "stderr"),
    ] {
        match symlink(target, format!("{dev}/{name}")) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
    }
    mount_remount(ROOT, plain | MountFlags::RDONLY, c"")?;
    rustix::system::sethostname(b"job")?;
    start_loopback()?;
    rustix::process::chroot(ROOT)?;
    std::env::set_current_dir("/")
}
