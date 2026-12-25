use serde::{Deserialize, Serialize};
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::io::{Read, Write};

mod filter;
mod job;
pub mod layout;
mod link;
pub mod loopback;
mod machine;
pub mod program;

pub const CONTROL_PORT: u32 = 1;
pub const PROXY_PORT: u32 = 2;
pub const PROXY_ADDRESS: &str = "127.0.0.1:3128";
pub const LINK_DIR: &str = "/run/oak";
pub const WORK_DIR: &str = "/work";
pub const HOME_DIR: &str = "/home/job";
pub const LARGEST_MESSAGE: usize = 4 * 1024 * 1024;
pub const LARGEST_PIECE: usize = 256 * 1024;

pub fn link_name(port: u32) -> String {
    format!("vsock_{port}")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Work {
    pub run: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub outputs: Vec<String>,
    pub largest_outputs: u64,
    pub most_outputs: u32,
    pub proxied: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FromGuest {
    Printed(Vec<u8>),
    Ended {
        code: i32,
        failure: Option<String>,
    },
    File {
        path: String,
        size: u64,
        executable: bool,
    },
    Piece(Vec<u8>),
}

#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    #[error("the connection to the job was lost: {0}")]
    Io(#[from] std::io::Error),
    #[error("the job sent something that can't be read: {0}")]
    Decode(#[from] postcard::Error),
    #[error("a message of {0} bytes is too large")]
    TooLarge(usize),
}

pub fn send<T: Serialize>(to: &mut impl Write, message: &T) -> Result<(), LinkError> {
    let bytes = postcard::to_stdvec(message)?;
    let length = u32::try_from(bytes.len())
        .ok()
        .filter(|length| *length as usize <= LARGEST_MESSAGE)
        .ok_or(LinkError::TooLarge(bytes.len()))?;
    let mut framed = Vec::with_capacity(bytes.len() + 4);
    framed.extend_from_slice(&length.to_be_bytes());
    framed.extend_from_slice(&bytes);
    to.write_all(&framed)?;
    Ok(to.flush()?)
}

pub fn receive<T: DeserializeOwned>(from: &mut impl Read) -> Result<T, LinkError> {
    let mut length = [0u8; 4];
    from.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > LARGEST_MESSAGE {
        return Err(LinkError::TooLarge(length));
    }
    let mut bytes = vec![0u8; length];
    from.read_exact(&mut bytes)?;
    Ok(postcard::from_bytes(&bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_survive_the_trip_and_huge_ones_are_refused() -> Result<(), LinkError> {
        let sent = FromGuest::File {
            path: "out/a".to_string(),
            size: 7,
            executable: true,
        };
        let mut wire = Vec::new();
        send(&mut wire, &sent)?;
        assert_eq!(receive::<FromGuest>(&mut wire.as_slice())?, sent);
        let lie = u32::MAX.to_be_bytes();
        assert!(matches!(
            receive::<FromGuest>(&mut lie.as_slice()),
            Err(LinkError::TooLarge(_))
        ));
        Ok(())
    }
}
