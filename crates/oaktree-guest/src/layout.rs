use std::io;
use std::path::{Path, PathBuf};

const FROM_IMAGE: [&str; 9] =
    ["bin", "lib", "lib32", "lib64", "libx32", "opt", "sbin", "usr", "var"];
const FROM_THIS_MACHINE: [&str; 7] = ["bin", "lib", "lib32", "lib64", "opt", "sbin", "usr"];
const SETTINGS_FROM_THIS_MACHINE: [&str; 9] = [
    "alternatives",
    "ca-certificates",
    "java-openjdk",
    "ld.so.cache",
    "ld.so.conf",
    "ld.so.conf.d",
    "localtime",
    "pki",
    "ssl",
];
const OWN_SETTINGS: [&str; 6] =
    ["group", "hostname", "hosts", "nsswitch.conf", "passwd", "resolv.conf"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    Tree { from: PathBuf, to: String },
    Link { target: PathBuf, to: String },
}

pub fn own_settings(uid: u32, gid: u32) -> [(&'static str, String); 6] {
    [
        ("group", format!("root:x:0:\njob:x:{gid}:\nnogroup:x:65534:\n")),
        ("hostname", "job\n".to_string()),
        ("hosts", "127.0.0.1 localhost job\n::1 localhost job\n".to_string()),
        ("nsswitch.conf", "passwd: files\ngroup: files\nhosts: files\n".to_string()),
        (
            "passwd",
            format!(
                "root:x:0:0::/root:/bin/sh\njob:x:{uid}:{gid}::{}:/bin/sh\n\
                 nobody:x:65534:65534::/:/bin/false\n",
                crate::HOME_DIR
            ),
        ),
        ("resolv.conf", String::new()),
    ]
}

fn piece(from: PathBuf, to: String) -> io::Result<Option<Piece>> {
    match from.symlink_metadata() {
        Ok(what) if what.is_symlink() => Ok(Some(Piece::Link {
            target: std::fs::read_link(&from)?,
            to,
        })),
        Ok(what) if what.is_dir() || what.is_file() => Ok(Some(Piece::Tree { from, to })),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn pieces(image: &Path) -> io::Result<Vec<Piece>> {
    let this_machine = image == Path::new("/");
    let top: &[&str] = if this_machine { &FROM_THIS_MACHINE } else { &FROM_IMAGE };
    let mut found = Vec::new();
    for name in top {
        found.extend(piece(image.join(name), format!("/{name}"))?);
    }
    let settings = image.join("etc");
    let mut names: Vec<String> = Vec::new();
    if this_machine {
        names.extend(SETTINGS_FROM_THIS_MACHINE.map(str::to_owned));
    } else if settings.is_dir() {
        for entry in std::fs::read_dir(&settings)? {
            names.extend(entry?.file_name().into_string().ok());
        }
        names.sort();
    }
    for name in names.iter().filter(|name| !OWN_SETTINGS.contains(&name.as_str())) {
        found.extend(piece(settings.join(name), format!("/etc/{name}"))?);
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_image_never_replaces_the_jobs_own_settings() -> io::Result<()> {
        let image = tempfile::tempdir()?;
        for dir in ["usr/bin", "etc/ssl", "home/someone", "root"] {
            std::fs::create_dir_all(image.path().join(dir))?;
        }
        std::fs::write(image.path().join("etc/passwd"), "root::0:0::/:/bin/sh\n")?;
        std::os::unix::fs::symlink("usr/bin", image.path().join("bin"))?;
        let found = pieces(image.path())?;
        assert_eq!(
            found,
            [
                Piece::Link {
                    target: "usr/bin".into(),
                    to: "/bin".to_string()
                },
                Piece::Tree {
                    from: image.path().join("usr"),
                    to: "/usr".to_string()
                },
                Piece::Tree {
                    from: image.path().join("etc/ssl"),
                    to: "/etc/ssl".to_string()
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn this_machines_private_files_stay_outside() -> io::Result<()> {
        for found in pieces(Path::new("/"))? {
            let (Piece::Tree { to, .. } | Piece::Link { to, .. }) = found;
            assert!(!["/etc/shadow", "/etc/passwd", "/home", "/root", "/var"].contains(&to.as_str()));
        }
        Ok(())
    }
}
