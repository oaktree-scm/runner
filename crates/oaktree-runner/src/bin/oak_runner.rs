use clap::{Parser, Subcommand};
use oaktree_crypto::HybridKeypair;
use oaktree_runner::{Config, Runner, RunnerError, make_disk};
use std::path::PathBuf;
use std::process::ExitCode;
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "oak-runner", version, about = "Runs the jobs of Oak pipelines, each in a sandbox")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = "Take jobs and run them")]
    Run {
        #[arg(long, env = "OAK_RUNNER_CONFIG", help = "Settings file (TOML)")]
        config: PathBuf,
        #[arg(long, help = "Write logs as JSON")]
        json_logs: bool,
    },
    #[command(about = "Make this runner's key and print the public half, to add with 'oak runner set'")]
    NewKey {
        #[arg(help = "Where to keep the key")]
        file: PathBuf,
    },
    #[command(about = "Turn a directory with a file system into a disk for virtual machines")]
    MakeDisk {
        directory: PathBuf,
        disk: PathBuf,
        #[arg(long, default_value_t = 4096, help = "How large to make the disk")]
        size_mb: u64,
    },
}

fn new_key(file: PathBuf) -> Result<(), RunnerError> {
    if file.exists() {
        return Err(RunnerError::Setup(format!("{} already exists", file.display())));
    }
    let key = HybridKeypair::generate()?;
    oaktree_storage::write_private_file(&file, key.to_hex().as_bytes())?;
    println!("{}", serde_json::to_string(&key.public_key())?);
    Ok(())
}

async fn run(config: PathBuf) -> Result<(), RunnerError> {
    let runner = Runner::start(Config::read(&config)?).await?;
    let listen = |kind| signal(kind).map_err(|e| RunnerError::Setup(e.to_string()));
    let (mut end, mut stop) = (listen(SignalKind::terminate())?, listen(SignalKind::interrupt())?);
    tracing::info!("waiting for jobs");
    tokio::select! {
        _ = end.recv() => {}
        _ = stop.recv() => {}
    }
    tracing::info!(jobs = runner.working(), "finishing the jobs already started; ask again to stop now");
    tokio::select! {
        () = runner.finish_up() => {}
        _ = end.recv() => {}
        _ = stop.recv() => {}
    }
    runner.stop().await;
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let done = match Cli::parse().command {
        Command::Run { config, json_logs } => {
            let filter = EnvFilter::try_from_env("OAK_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
            let logs = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr);
            if json_logs {
                logs.json().init();
            } else {
                logs.init();
            }
            run(config).await
        }
        Command::NewKey { file } => new_key(file),
        Command::MakeDisk {
            directory,
            disk,
            size_mb,
        } => make_disk(&directory, &disk, size_mb),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("oak-runner: {error}");
            ExitCode::FAILURE
        }
    }
}
