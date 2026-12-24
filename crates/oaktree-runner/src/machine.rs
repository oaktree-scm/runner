use crate::RunnerError;
use crate::config::Machines;
use crate::limits::Cage;
use crate::sandbox::{Jail, JobDir, Running};
use oaktree_crypto::sha256_hex;
use oaktree_guest::LINK_DIR;
use serde_json::json;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

const FIRECRACKER: &str = "/run/firecracker";
const KERNEL: &str = "/run/kernel";
const FIRST_FILES: &str = "/run/first-files";
const IMAGE: &str = "/run/image";
const SCRATCH: &str = "/run/scratch";
const SETTINGS: &str = "/run/machine.json";
const BOOT: &str = "console=ttyS0 reboot=k panic=1 quiet loglevel=3";
const MOST_CPUS: u16 = 32;
pub const OVERHEAD_MB: u32 = 256;

pub struct MachineRoom {
    firecracker: PathBuf,
    kernel: PathBuf,
    first_files: PathBuf,
}

pub struct Shape {
    pub cpus: u16,
    pub memory_mb: u32,
    pub disk_mb: u64,
}

fn file(path: &Path) -> impl Fn(std::io::Error) -> RunnerError {
    move |error| RunnerError::File(path.to_path_buf(), error)
}

fn archive_entry(archive: &mut Vec<u8>, name: &str, mode: u32, device: (u32, u32), content: &[u8]) {
    let fields = [
        0,
        mode,
        0,
        0,
        1,
        0,
        u32::try_from(content.len()).unwrap_or(u32::MAX),
        0,
        0,
        device.0,
        device.1,
        u32::try_from(name.len() + 1).unwrap_or(u32::MAX),
        0,
    ];
    archive.extend_from_slice(b"070701");
    for field in fields {
        archive.extend_from_slice(format!("{field:08x}").as_bytes());
    }
    archive.extend_from_slice(name.as_bytes());
    archive.push(0);
    archive.resize(archive.len().next_multiple_of(4), 0);
    archive.extend_from_slice(content);
    archive.resize(archive.len().next_multiple_of(4), 0);
}

fn first_files(guest: &[u8]) -> Vec<u8> {
    let mut archive = Vec::with_capacity(guest.len() + 1024);
    archive_entry(&mut archive, "dev", 0o040_755, (0, 0), &[]);
    archive_entry(&mut archive, "dev/console", 0o020_600, (5, 1), &[]);
    archive_entry(&mut archive, "dev/null", 0o020_666, (1, 3), &[]);
    archive_entry(&mut archive, "init", 0o100_755, (0, 0), guest);
    archive_entry(&mut archive, "TRAILER!!!", 0, (0, 0), &[]);
    archive
}

pub fn make_disk(from: &Path, to: &Path, size_mb: u64) -> Result<(), RunnerError> {
    let disk = File::options().write(true).create_new(true).open(to).map_err(file(to))?;
    disk.set_len(size_mb << 20).map_err(file(to))?;
    drop(disk);
    let made = Command::new("mkfs.ext4")
        .args(["-q", "-F", "-m", "0", "-E", "lazy_itable_init=1,nodiscard", "-O", "^has_journal", "-d"])
        .arg(from)
        .arg(to)
        .output()
        .map_err(|e| RunnerError::Setup(format!("mkfs.ext4 could not start: {e}")))?;
    if made.status.success() {
        return Ok(());
    }
    let _ = fs::remove_file(to);
    Err(RunnerError::Setup(format!(
        "could not make a disk from {}: {}",
        from.display(),
        String::from_utf8_lossy(&made.stderr).trim()
    )))
}

impl MachineRoom {
    pub fn open(machines: &Machines, guest: &Path, data_dir: &Path) -> Result<Self, RunnerError> {
        let kernel = fs::read(&machines.kernel).map_err(file(&machines.kernel))?;
        let found = sha256_hex(&kernel);
        if !found.eq_ignore_ascii_case(machines.kernel_sha256.trim()) {
            return Err(RunnerError::Setup(format!(
                "{} is not the expected kernel: its SHA-256 is {found}",
                machines.kernel.display()
            )));
        }
        let trusted_kernel = data_dir.join("kernel");
        let files = data_dir.join("first-files");
        for (path, content) in [
            (&trusted_kernel, kernel),
            (&files, first_files(&fs::read(guest).map_err(file(guest))?)),
        ] {
            oaktree_storage::write_file_atomic(path, &content)?;
        }
        File::options()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .map_err(file(Path::new("/dev/kvm")))?;
        Ok(Self {
            firecracker: machines
                .firecracker
                .canonicalize()
                .map_err(file(&machines.firecracker))?,
            kernel: trusted_kernel,
            first_files: files,
        })
    }

    pub fn start(
        &self,
        dir: &JobDir,
        image: &Path,
        shape: &Shape,
        cage: &Cage,
    ) -> Result<Running, RunnerError> {
        let scratch = dir.path("scratch");
        let contents = dir.path("contents");
        fs::create_dir(&contents).map_err(file(&contents))?;
        for name in ["work", "home", "tmp"] {
            let to = contents.join(name);
            fs::rename(dir.path(name), &to).map_err(file(&to))?;
        }
        make_disk(&contents, &scratch, shape.disk_mb)?;
        let _ = fs::remove_dir_all(&contents);
        let drive = |id: &str, path: &str, read_only: bool| {
            json!({ "drive_id": id, "path_on_host": path, "is_root_device": false, "is_read_only": read_only })
        };
        let settings = json!({
            "boot-source": {
                "kernel_image_path": KERNEL, "initrd_path": FIRST_FILES, "boot_args": BOOT,
            },
            "drives": [drive("image", IMAGE, true), drive("scratch", SCRATCH, false)],
            "machine-config": {
                "vcpu_count": shape.cpus.min(MOST_CPUS), "mem_size_mib": shape.memory_mb,
            },
            "vsock": { "guest_cid": 3, "uds_path": format!("{LINK_DIR}/vsock") },
            "entropy": {},
        });
        let settings_file = dir.path("machine.json");
        File::create_new(&settings_file)
            .and_then(|mut to| to.write_all(settings.to_string().as_bytes()))
            .map_err(file(&settings_file))?;
        let mut jail = Jail::new(Path::new("/"))?;
        jail.device("/dev/kvm");
        jail.see(&self.firecracker, FIRECRACKER);
        jail.see(&self.kernel, KERNEL);
        jail.see(&self.first_files, FIRST_FILES);
        jail.see(image, IMAGE);
        jail.see(&settings_file, SETTINGS);
        jail.change(&scratch, SCRATCH);
        jail.change(&dir.path("link"), LINK_DIR);
        jail.start(
            cage,
            &[FIRECRACKER, "--no-api", "--level", "Error", "--config-file", SETTINGS],
        )
    }
}
