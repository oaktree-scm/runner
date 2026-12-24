use oaktree_guest::layout::{Piece, own_settings, pieces};
use oaktree_guest::{HOME_DIR, WORK_DIR};
use rustix::mount::{MountFlags, mount, mount_bind_recursive, mount_remount};
use rustix::net::netlink::SocketAddrNetlink;
use rustix::net::{
    AddressFamily, RecvFlags, SendFlags, SocketFlags, SocketType, recv, sendto, socket_with,
};
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::Path;

const IMAGE: &str = "/image";
const SCRATCH: &str = "/scratch";
const ROOT: &str = "/job";
const NEW_LINK: u16 = 16;
const REQUEST_AND_CONFIRM: u16 = 1 | 4;
const LOOPBACK: i32 = 1;
const UP: u32 = 1;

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

fn start_loopback() -> io::Result<()> {
    let socket = socket_with(
        AddressFamily::NETLINK,
        SocketType::RAW,
        SocketFlags::CLOEXEC,
        None,
    )?;
    let mut message = Vec::with_capacity(32);
    message.extend_from_slice(&32u32.to_ne_bytes());
    message.extend_from_slice(&NEW_LINK.to_ne_bytes());
    message.extend_from_slice(&REQUEST_AND_CONFIRM.to_ne_bytes());
    message.extend_from_slice(&[0; 8]);
    message.extend_from_slice(&[0; 4]);
    message.extend_from_slice(&LOOPBACK.to_ne_bytes());
    message.extend_from_slice(&UP.to_ne_bytes());
    message.extend_from_slice(&UP.to_ne_bytes());
    sendto(&socket, &message, SendFlags::empty(), &SocketAddrNetlink::new(0, 0))?;
    let mut answer = [0u8; 256];
    let (read, _) = recv(&socket, &mut answer, RecvFlags::empty())?;
    match answer.get(16..20).filter(|_| read >= 20) {
        Some([0, 0, 0, 0]) => Ok(()),
        _ => Err(io::Error::other("the loopback network did not start")),
    }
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
