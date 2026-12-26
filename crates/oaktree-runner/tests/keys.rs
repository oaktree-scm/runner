use oaktree_crypto::{HybridKeypair, HybridPublicKey};
use std::error::Error;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

fn new_key(file: &Path) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_oak-runner")).arg("new-key").arg(file).output()
}

#[test]
fn a_runner_s_key_is_made_once_and_only_its_owner_may_read_it() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("runner.key");
    let made = new_key(&file)?;
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    let kept = fs::read_to_string(&file)?;
    let shown: HybridPublicKey = serde_json::from_slice(&made.stdout)?;
    assert_eq!(shown, HybridKeypair::from_hex(&kept)?.public_key());
    assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o600);
    let again = new_key(&file)?;
    assert_eq!((again.status.code(), again.stdout.len()), (Some(1), 0));
    assert!(String::from_utf8(again.stderr)?.contains("already exists"));
    assert_eq!(fs::read_to_string(&file)?, kept);
    Ok(())
}
