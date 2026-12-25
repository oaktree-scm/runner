use oaktree_api::egress::EgressRules;
use oaktree_api::pipeline_spec::HostRule;
use oaktree_client::outside_addresses;
use oaktree_dial::first_to_answer;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, copy_bidirectional};
use tokio::net::{TcpStream, UnixListener, UnixStream};
use tokio::runtime::Handle;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use url::{Host, Url};

const LARGEST_HEAD: usize = 32 * 1024;
const TIME_TO_ASK: Duration = Duration::from_secs(30);
const TIME_TO_CONNECT: Duration = Duration::from_secs(20);
const MOST_CONNECTIONS: usize = 512;

pub struct Gate {
    pub rules: Vec<HostRule>,
    pub egress: EgressRules,
    pub own_server: Option<(String, u16)>,
    pub notes: SyncSender<Vec<u8>>,
}

pub struct Proxy(JoinHandle<()>);

impl Drop for Proxy {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Asked {
    host: String,
    port: u16,
    forward: Option<Vec<u8>>,
}

fn understand(head: &str) -> Option<Asked> {
    let (first, rest) = head.split_once("\r\n")?;
    let mut words = first.split(' ');
    let (method, target, version) = (words.next()?, words.next()?, words.next()?);
    if method == "CONNECT" {
        let (host, port) = target.rsplit_once(':')?;
        return Some(Asked {
            host: host.to_string(),
            port: port.parse().ok()?,
            forward: None,
        });
    }
    let url = Url::parse(target).ok().filter(|url| url.scheme() == "http")?;
    let mut forward = format!("{method} {}", url.path());
    if let Some(query) = url.query() {
        forward.push('?');
        forward.push_str(query);
    }
    forward.push_str(&format!(" {version}\r\nConnection: close\r\n"));
    for line in rest.split("\r\n").filter(|line| !line.is_empty()) {
        let name = line.split(':').next().unwrap_or_default().to_ascii_lowercase();
        if name != "connection" && !name.starts_with("proxy-") {
            forward.push_str(line);
            forward.push_str("\r\n");
        }
    }
    forward.push_str("\r\n");
    Some(Asked {
        host: url.host_str()?.to_string(),
        port: url.port_or_known_default()?,
        forward: Some(forward.into_bytes()),
    })
}

async fn read_head(from: &mut BufReader<UnixStream>) -> Option<String> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let waiting = from.fill_buf().await.ok()?;
        let line = waiting.iter().position(|b| *b == b'\n').map_or(waiting.len(), |at| at + 1);
        if line == 0 || head.len() + line > LARGEST_HEAD {
            return None;
        }
        head.extend_from_slice(&waiting[..line]);
        from.consume(line);
    }
    String::from_utf8(head).ok()
}

impl Gate {
    fn is_own_server(&self, host: &str, port: u16) -> bool {
        self.own_server
            .as_ref()
            .is_some_and(|(name, own)| *own == port && name.eq_ignore_ascii_case(host))
    }

    async fn connect(&self, asked: &Asked) -> Result<TcpStream, String> {
        let Asked { host, port, .. } = asked;
        if !self.rules.iter().any(|rule| rule.covers(host, *port)) {
            return Err(format!("{host}:{port} is not in this job's 'hosts'"));
        }
        let egress = EgressRules {
            allow_private_networks: self.egress.allow_private_networks
                || self.is_own_server(host, *port),
        };
        let parsed = Host::parse(host).map_err(|e| format!("'{host}' is not a host: {e}"))?;
        let host_ref = match &parsed {
            Host::Domain(name) => Host::Domain(name.as_str()),
            Host::Ipv4(ip) => Host::Ipv4(*ip),
            Host::Ipv6(ip) => Host::Ipv6(*ip),
        };
        let connected = timeout(TIME_TO_CONNECT, async {
            let addresses = outside_addresses(host_ref, *port, egress).await?;
            first_to_answer(addresses, TcpStream::connect).await.map_err(|error| match error {
                Some(error) => error.to_string(),
                None => "the name has no address".to_string(),
            })
        });
        connected
            .await
            .map_err(|_| "it took too long to connect".to_string())?
            .map_err(|error| format!("could not reach {host}:{port}: {error}"))
    }

    async fn serve(&self, inside: UnixStream) -> std::io::Result<()> {
        let mut inside = BufReader::new(inside);
        let head = timeout(TIME_TO_ASK, read_head(&mut inside)).await.ok().flatten();
        let Some(asked) = head.as_deref().and_then(understand) else {
            return inside.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n").await;
        };
        let mut outside = match self.connect(&asked).await {
            Ok(outside) => outside,
            Err(reason) => {
                let _ = self.notes.try_send(format!("[network] {reason}\n").into_bytes());
                let answer = format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nConnection: close\r\n\
                     Content-Length: {}\r\n\r\n{reason}",
                    reason.len()
                );
                return inside.write_all(answer.as_bytes()).await;
            }
        };
        outside.set_nodelay(true)?;
        match &asked.forward {
            Some(head) => outside.write_all(head).await?,
            None => inside.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await?,
        }
        copy_bidirectional(&mut inside, &mut outside).await.map(|_| ())
    }

    pub fn open(self, at: &Path, runtime: &Handle) -> std::io::Result<Proxy> {
        let _inside = runtime.enter();
        let listener = UnixListener::bind(at)?;
        let gate = Arc::new(self);
        let places = Arc::new(Semaphore::new(MOST_CONNECTIONS));
        Ok(Proxy(runtime.spawn(async move {
            while let Ok(place) = Arc::clone(&places).acquire_owned().await {
                let Ok((inside, _)) = listener.accept().await else {
                    break;
                };
                let gate = Arc::clone(&gate);
                tokio::spawn(async move {
                    let _place = place;
                    let _ = gate.serve(inside).await;
                });
            }
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_request_is_rewritten_for_the_far_side() {
        let head = "GET http://example.com/a?b=1 HTTP/1.1\r\nHost: example.com\r\n\
                    Proxy-Authorization: x\r\nConnection: keep-alive\r\n\r\n";
        let asked = understand(head).map(|asked| {
            let forward = asked.forward.map(|head| String::from_utf8_lossy(&head).into_owned());
            (asked.host, asked.port, forward)
        });
        let expected = "GET /a?b=1 HTTP/1.1\r\nConnection: close\r\nHost: example.com\r\n\r\n";
        assert_eq!(asked, Some(("example.com".to_string(), 80, Some(expected.to_string()))));
        for bad in ["", "GET / HTTP/1.1\r\n\r\n", "GET https://a.b/ HTTP/1.1\r\n\r\n", "CONNECT a HTTP/1.1\r\n\r\n"] {
            assert!(understand(bad).is_none(), "{bad}");
        }
    }
}
