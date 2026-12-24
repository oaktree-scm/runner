use crate::RunnerError;
use oaktree_client::{Client, Identity, Transport};
use oaktree_crypto::{HybridKeypair, TrustedRoots};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const USUAL_IMAGE: &str = "default";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: String,
    pub id: String,
    pub key_file: PathBuf,
    pub data_dir: PathBuf,
    #[serde(default)]
    pub trust: Option<PathBuf>,
    #[serde(default)]
    pub cache: Option<String>,
    #[serde(default = "all_cpus")]
    pub cpus: u16,
    #[serde(default = "most_memory")]
    pub memory_mb: u32,
    #[serde(default = "twenty_gigabytes")]
    pub disk_mb_per_job: u64,
    #[serde(default = "one_gigabyte")]
    pub output_mb_per_job: u64,
    #[serde(default)]
    pub cgroup: Option<PathBuf>,
    #[serde(default)]
    pub guest: Option<PathBuf>,
    #[serde(default)]
    pub allow_private_networks: bool,
    #[serde(default)]
    pub images: BTreeMap<String, Image>,
    #[serde(default)]
    pub machines: Option<Machines>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Image {
    pub directory: Option<PathBuf>,
    pub disk: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Machines {
    #[serde(default = "usual_firecracker")]
    pub firecracker: PathBuf,
    pub kernel: PathBuf,
    pub kernel_sha256: String,
}

fn all_cpus() -> u16 {
    std::thread::available_parallelism()
        .ok()
        .and_then(|cpus| u16::try_from(cpus.get()).ok())
        .unwrap_or(1)
}

fn most_memory() -> u32 {
    let about = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let total_kb: u64 = about
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:")?.trim().strip_suffix("kB")?.trim().parse().ok())
        .unwrap_or(0);
    u32::try_from(total_kb / 1024 * 3 / 4).unwrap_or(u32::MAX)
}

fn twenty_gigabytes() -> u64 {
    20 * 1024
}

fn one_gigabyte() -> u64 {
    1024
}

fn usual_firecracker() -> PathBuf {
    "/usr/bin/firecracker".into()
}

impl Config {
    pub fn read(path: &Path) -> Result<Self, RunnerError> {
        let text = fs::read_to_string(path).map_err(|e| RunnerError::File(path.to_path_buf(), e))?;
        toml::from_str(&text).map_err(|e| RunnerError::Setup(format!("{}: {e}", path.display())))
    }

    pub fn key(&self) -> Result<Arc<HybridKeypair>, RunnerError> {
        let text = fs::read_to_string(&self.key_file)
            .map_err(|e| RunnerError::File(self.key_file.clone(), e))?;
        Ok(Arc::new(HybridKeypair::from_hex(&text)?))
    }

    pub fn client(&self, identity: Identity) -> Result<Client, RunnerError> {
        let roots = match &self.trust {
            Some(path) => TrustedRoots::from_pem(
                &fs::read(path).map_err(|e| RunnerError::File(path.clone(), e))?,
            )?,
            None => TrustedRoots::System,
        };
        let client = Client::new(&self.server, &roots, Transport::Http2, identity)?;
        Ok(match &self.cache {
            Some(address) => client.through_cache(address, &roots)?,
            None => client,
        })
    }

    pub fn image(&self, name: Option<&str>) -> Option<Image> {
        let name = name.unwrap_or(USUAL_IMAGE);
        self.images.get(name).cloned().or_else(|| {
            (name == USUAL_IMAGE).then(|| Image {
                directory: Some("/".into()),
                disk: None,
            })
        })
    }

    pub fn guest(&self) -> Result<PathBuf, RunnerError> {
        let path = match &self.guest {
            Some(path) => path.clone(),
            None => std::env::current_exe()
                .map(|own| own.with_file_name("oak-guest"))
                .map_err(|e| RunnerError::Setup(e.to_string()))?,
        };
        path.canonicalize().map_err(|e| RunnerError::File(path, e))
    }
}
