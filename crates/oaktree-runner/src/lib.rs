use oaktree_client::ClientError;
use std::path::PathBuf;

pub mod config;
mod job;
mod limits;
mod log;
mod machine;
pub mod program;
mod proxy;
mod runner;
mod sandbox;
mod watch;

pub use config::Config;
pub use machine::make_disk;
pub use runner::Runner;

#[derive(Debug, thiserror::Error)]
pub enum RunnerError {
    #[error("{0}")]
    Setup(String),
    #[error("{0}: {1}")]
    File(PathBuf, std::io::Error),
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error(transparent)]
    Crypto(#[from] oaktree_crypto::CryptoError),
    #[error(transparent)]
    Storage(#[from] oaktree_storage::StorageError),
    #[error(transparent)]
    Mount(#[from] oaktree_mount::MountError),
    #[error(transparent)]
    Api(#[from] oaktree_api::ApiError),
    #[error(transparent)]
    Link(#[from] oaktree_guest::LinkError),
    #[error("could not read JSON: {0}")]
    Json(#[from] serde_json::Error),
}
