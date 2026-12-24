use oaktree_guest::{LINK_DIR, link_name};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use vsock::{VMADDR_CID_HOST, VsockStream};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Sandbox,
    Machine,
}

pub enum Stream {
    Unix(UnixStream),
    Vsock(VsockStream),
}

impl Place {
    pub fn connect(self, port: u32) -> io::Result<Stream> {
        Ok(match self {
            Self::Sandbox => {
                Stream::Unix(UnixStream::connect(Path::new(LINK_DIR).join(link_name(port)))?)
            }
            Self::Machine => {
                Stream::Vsock(VsockStream::connect_with_cid_port(VMADDR_CID_HOST, port)?)
            }
        })
    }
}

impl Stream {
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(match self {
            Self::Unix(stream) => Self::Unix(stream.try_clone()?),
            Self::Vsock(stream) => Self::Vsock(stream.try_clone()?),
        })
    }

    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        match self {
            Self::Unix(stream) => stream.shutdown(how),
            Self::Vsock(stream) => stream.shutdown(how),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Unix(stream) => stream.read(into),
            Self::Vsock(stream) => stream.read(into),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Unix(stream) => stream.write(bytes),
            Self::Vsock(stream) => stream.write(bytes),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Unix(stream) => stream.flush(),
            Self::Vsock(stream) => stream.flush(),
        }
    }
}
