//! A RESP2 connection for the Redis adapter: one connection per search, opened through the same
//! egress rules as the HTTP stores. The host resolves here, every address is checked
//! (`Reach::check_all`, so link-local and metadata addresses are always refused and private ones
//! need `allow_private_network`), and the socket connects only to a checked address. `rediss://`
//! wraps it in TLS (rustls, the platform's roots, SNI and name check on the configured host);
//! `check_redis_url` already refused plain `redis://` with a credential. Replies are read
//! against a byte budget, so a server cannot make the middleware buffer more than the HTTP
//! stores' answer cap. Errors are fixed text: server error replies can echo the query.

use std::{future::Future, pin::Pin, sync::Arc};

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::egress::Reach;

/// One RESP2 reply. Simple strings and errors keep no text the adapter needs.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Ok(Vec<u8>),
    Error,
    Int(i64),
    Bulk(Option<Vec<u8>>),
    Array(Option<Vec<Reply>>),
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

pub struct Conn {
    io: BufReader<Box<dyn Io>>,
    /// Bytes the next replies may still use.
    left: usize,
}

/// Deepest reply nesting read (FT.SEARCH answers two levels deep).
const MAX_DEPTH: usize = 4;
/// What one parsed array element is charged against the budget beyond its bytes: about the
/// size of a `Reply` in memory.
const ELEMENT_COST: usize = 32;
const CONNECT: std::time::Duration = std::time::Duration::from_secs(5);

/// Connect to a `redis://` or `rediss://` URL already checked by `check_redis_url`.
pub async fn connect(raw: &str, reach: Reach, budget: usize) -> Result<Conn, &'static str> {
    let url = url::Url::parse(raw).map_err(|_| "redis base_url is invalid")?;
    let port = url.port().unwrap_or(6379);
    let host = url.host().ok_or("redis base_url has no host")?;
    let addrs: Vec<std::net::SocketAddr> = match &host {
        url::Host::Ipv4(ip) => vec![(*ip, port).into()],
        url::Host::Ipv6(ip) => vec![(*ip, port).into()],
        // `redis://` hosts, IP literals included, arrive as `Domain` (a non-special scheme);
        // resolving them and checking every answer covers literals too.
        url::Host::Domain(d) => tokio::time::timeout(CONNECT, tokio::net::lookup_host((*d, port)))
            .await
            .map_err(|_| "redis host lookup timed out")?
            .map_err(|_| "redis host did not resolve")?
            .collect(),
    };
    reach.check_all(&addrs).map_err(|r| r.0)?;
    let tcp = tokio::time::timeout(CONNECT, tokio::net::TcpStream::connect(&addrs[..]))
        .await
        .map_err(|_| "redis connect timed out")?
        .map_err(|_| "redis connect failed")?;
    let io: Box<dyn Io> = if url.scheme() == "rediss" {
        let name = match host {
            url::Host::Ipv4(ip) => rustls::pki_types::ServerName::from(std::net::IpAddr::V4(ip)),
            url::Host::Ipv6(ip) => rustls::pki_types::ServerName::from(std::net::IpAddr::V6(ip)),
            url::Host::Domain(d) => rustls::pki_types::ServerName::try_from(d.to_owned())
                .map_err(|_| "redis host is not a TLS name")?,
        };
        let tls = tokio_rustls::TlsConnector::from(Arc::new(tls_config()?));
        Box::new(
            tokio::time::timeout(CONNECT, tls.connect(name, tcp))
                .await
                .map_err(|_| "redis TLS handshake timed out")?
                .map_err(|_| "redis TLS handshake failed")?,
        )
    } else {
        Box::new(tcp)
    };
    Ok(Conn {
        io: BufReader::new(io),
        left: budget,
    })
}

fn tls_config() -> Result<rustls::ClientConfig, &'static str> {
    use rustls_platform_verifier::BuilderVerifierExt;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| "redis TLS config failed")?
        .with_platform_verifier()
        .map_err(|_| "redis TLS roots unavailable")?
        .with_no_client_auth())
}

/// One command as a RESP array of bulk strings: arguments are length-prefixed, never parsed.
pub fn encode(args: &[Vec<u8>]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        out.extend_from_slice(format!("${}\r\n", a.len()).as_bytes());
        out.extend_from_slice(a);
        out.extend_from_slice(b"\r\n");
    }
    out
}

impl Conn {
    /// Send one command and read its reply.
    pub async fn call(&mut self, args: &[Vec<u8>]) -> Result<Reply, &'static str> {
        let io = self.io.get_mut();
        io.write_all(&encode(args))
            .await
            .map_err(|_| "redis write failed")?;
        io.flush().await.map_err(|_| "redis write failed")?;
        self.read(0).await
    }

    async fn line(&mut self) -> Result<Vec<u8>, &'static str> {
        let mut buf = Vec::new();
        let limit = u64::try_from(self.left).unwrap_or(u64::MAX);
        (&mut self.io)
            .take(limit)
            .read_until(b'\n', &mut buf)
            .await
            .map_err(|_| "redis read failed")?;
        self.left = self.left.saturating_sub(buf.len());
        if buf.len() < 2 || !buf.ends_with(b"\r\n") {
            return Err("redis reply is too large or cut off");
        }
        buf.truncate(buf.len() - 2);
        Ok(buf)
    }

    fn read(
        &mut self,
        depth: usize,
    ) -> Pin<Box<dyn Future<Output = Result<Reply, &'static str>> + Send + '_>> {
        Box::pin(async move {
            if depth > MAX_DEPTH {
                return Err("redis reply is nested too deeply");
            }
            let line = self.line().await?;
            let (kind, rest) = line.split_first().ok_or("redis reply is empty")?;
            let n = || -> Result<i64, &'static str> {
                std::str::from_utf8(rest)
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .ok_or("redis reply has a bad length")
            };
            match kind {
                b'+' => Ok(Reply::Ok(rest.to_vec())),
                b'-' => Ok(Reply::Error),
                b':' => Ok(Reply::Int(n()?)),
                b'$' => {
                    let Ok(len) = usize::try_from(n()?) else {
                        return Ok(Reply::Bulk(None));
                    };
                    if len.saturating_add(2) > self.left {
                        return Err("redis reply is too large or cut off");
                    }
                    let mut buf = vec![0; len + 2];
                    self.io
                        .read_exact(&mut buf)
                        .await
                        .map_err(|_| "redis read failed")?;
                    self.left -= len + 2;
                    if !buf.ends_with(b"\r\n") {
                        return Err("redis reply is malformed");
                    }
                    buf.truncate(len);
                    Ok(Reply::Bulk(Some(buf)))
                }
                b'*' => {
                    let Ok(len) = usize::try_from(n()?) else {
                        return Ok(Reply::Array(None));
                    };
                    // Each element is charged its parsed size as well as its bytes, so a reply of
                    // many tiny elements cannot hold more memory than the budget allows.
                    if len.saturating_mul(ELEMENT_COST) > self.left {
                        return Err("redis reply is too large or cut off");
                    }
                    let mut items = Vec::with_capacity(len.min(1024));
                    for _ in 0..len {
                        self.left = self
                            .left
                            .checked_sub(ELEMENT_COST)
                            .ok_or("redis reply is too large or cut off")?;
                        items.push(self.read(depth + 1).await?);
                    }
                    Ok(Reply::Array(Some(items)))
                }
                _ => Err("redis reply has an unknown type"),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn(bytes: impl Into<Vec<u8>>, budget: usize) -> Conn {
        let bytes = bytes.into();
        let (client, mut server) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move {
            let _ = server.write_all(&bytes).await;
            let mut sink = Vec::new();
            let _ = server.read_to_end(&mut sink).await;
        });
        Conn {
            io: BufReader::new(Box::new(client)),
            left: budget,
        }
    }

    #[tokio::test]
    async fn replies_are_read_within_the_budget() {
        assert_eq!(
            encode(&[b"AUTH".to_vec(), b"a\r\nb".to_vec()]),
            b"*2\r\n$4\r\nAUTH\r\n$4\r\na\r\nb\r\n"
        );
        let mut c = conn(b"*3\r\n:1\r\n$4\r\nk\r\nx\r\n*2\r\n$1\r\na\r\n$-1\r\n", 1024);
        let r = c.read(0).await.expect("reply");
        assert_eq!(
            r,
            Reply::Array(Some(vec![
                Reply::Int(1),
                Reply::Bulk(Some(b"k\r\nx".to_vec())),
                Reply::Array(Some(vec![Reply::Bulk(Some(b"a".to_vec())), Reply::Bulk(None)])),
            ]))
        );
        let mut c = conn(b"$100000\r\n", 1024);
        assert!(
            c.read(0).await.is_err(),
            "a bulk past the budget is refused before reading"
        );
        let mut c = conn(b"*1000000\r\n", 1024);
        assert!(c.read(0).await.is_err(), "an array count past the budget");
        // Many tiny elements: their bytes fit the budget, their parsed size does not.
        let mut c = conn([&b"*400\r\n"[..], &b"+\r\n".repeat(400)].concat(), 4096);
        assert_eq!(c.read(0).await, Err("redis reply is too large or cut off"));
        let mut c = conn(b"*1\r\n*1\r\n*1\r\n*1\r\n*1\r\n*1\r\n:1\r\n", 1024);
        assert!(c.read(0).await.is_err(), "too deep");
        let mut c = conn(b"-ERR the query text echoed\r\n", 1024);
        assert_eq!(c.read(0).await, Ok(Reply::Error), "error text is dropped");
    }
}
