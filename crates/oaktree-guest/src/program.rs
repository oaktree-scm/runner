use crate::{filter, job, machine};
use crate::link::Place;
use rustix::system::{RebootCommand, reboot};
use std::process::ExitCode;

pub fn main() -> ExitCode {
    let first = std::process::id() == 1 && std::env::args().nth(1).as_deref() != Some("sandbox");
    let ended = if first {
        machine::prepare().map_err(Into::into).and_then(|()| job::serve(Place::Machine))
    } else {
        filter::refuse_what_no_job_needs().and_then(|()| job::serve(Place::Sandbox))
    };
    if let Err(error) = &ended {
        eprintln!("oak-guest: {error}");
    }
    if first {
        let _ = reboot(RebootCommand::Restart);
    }
    if ended.is_ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
