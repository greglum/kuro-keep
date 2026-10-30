//! A small SQL Server connection pool: tiberius has none. Connections are bounded by a
//! semaphore (`resource_pool_max`), waiting is bounded (`resource_pool_acquire_secs`, then
//! `overloaded`), idle connections older than five minutes are dropped, and a connection goes
//! back only when its run finished cleanly ([`Conn::release`]). Every connect resolves the host
//! itself, checks every address (`host`), and opens the TCP stream to a checked address, so the
//! address checked is the address used. An Azure SQL redirect is followed once, checked the same
//! way. Named instances need an explicit port (the SQL Browser lookup is not built in).

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use kernel::{ApiError, Code};
use tiberius::{Client, Config};
use tokio::{
    net::TcpStream,
    sync::{OwnedSemaphorePermit, Semaphore},
};
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use super::host;

pub type MsClient = Client<Compat<TcpStream>>;

const IDLE: Duration = Duration::from_secs(300);

pub struct Pool {
    config: Config,
    permits: Arc<Semaphore>,
    idle: Mutex<Vec<(MsClient, Instant)>>,
    acquire: Duration,
}

/// A held connection. Dropped without [`Conn::release`], it is closed, not reused.
pub struct Conn {
    pub client: MsClient,
    pool: Arc<Pool>,
    _permit: OwnedSemaphorePermit,
}

impl Conn {
    /// Return a connection whose run ended cleanly (transaction rolled back, stream drained).
    pub fn release(self) {
        let mut idle = self.pool.idle.lock().unwrap_or_else(|p| p.into_inner());
        idle.push((self.client, Instant::now()));
    }
}

/// Parse a connection string: `jdbc:sqlserver://...` or ADO.NET (`server=tcp:host,1433;...`).
/// The parse error can echo the string, so it is replaced with a fixed message.
pub fn parse(conn_str: &str) -> Result<Config, ApiError> {
    let parsed = if conn_str.trim_start().starts_with("jdbc:") {
        Config::from_jdbc_string(conn_str)
    } else {
        Config::from_ado_string(conn_str)
    };
    parsed.map_err(|_| ApiError::internal("SQL Server connection string is invalid"))
}

impl Pool {
    pub fn new(config: Config, max: u32, acquire: Duration) -> Arc<Self> {
        Arc::new(Self {
            config,
            permits: Arc::new(Semaphore::new(max.max(1) as usize)),
            idle: Mutex::new(Vec::new()),
            acquire,
        })
    }

    pub async fn acquire(self: &Arc<Self>) -> Result<Conn, ApiError> {
        let permit = tokio::time::timeout(self.acquire, self.permits.clone().acquire_owned())
            .await
            .map_err(|_| ApiError::new(Code::Overloaded))?
            .map_err(|_| ApiError::new(Code::Unavailable))?;
        let reused = {
            let mut idle = self.idle.lock().unwrap_or_else(|p| p.into_inner());
            idle.retain(|(_, at)| at.elapsed() < IDLE);
            idle.pop()
        };
        let client = match reused {
            Some((c, _)) => c,
            None => tokio::time::timeout(self.acquire, connect(self.config.clone()))
                .await
                .map_err(|_| ApiError::new(Code::UpstreamFailed))??,
        };
        Ok(Conn {
            client,
            pool: self.clone(),
            _permit: permit,
        })
    }

    pub fn close(&self) {
        self.permits.close();
        self.idle.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }
}

async fn connect(mut config: Config) -> Result<MsClient, ApiError> {
    for _ in 0..2 {
        let stream = open(&config.get_addr()).await?;
        match Client::connect(config.clone(), stream.compat_write()).await {
            Ok(c) => return Ok(c),
            Err(tiberius::error::Error::Routing { host, port }) => {
                config.host(&host);
                config.port(port);
            }
            Err(e) => {
                tracing::warn!(kind = %kind(&e), "sql server connect failed");
                return Err(ApiError::new(Code::UpstreamFailed));
            }
        }
    }
    tracing::warn!("sql server redirected more than once");
    Err(ApiError::new(Code::UpstreamFailed))
}

/// Resolve `host:port`, refuse the answer if any address is refused, connect to a checked one.
async fn open(addr: &str) -> Result<TcpStream, ApiError> {
    let (host, port) = split_addr(addr).ok_or_else(|| ApiError::internal("SQL Server address is invalid"))?;
    let addrs = host::resolve_checked(host, port).await.map_err(host::refused)?;
    for a in addrs {
        if let Ok(s) = TcpStream::connect(a).await {
            let _ = s.set_nodelay(true);
            return Ok(s);
        }
    }
    tracing::warn!("sql server address unreachable");
    Err(ApiError::new(Code::UpstreamFailed))
}

/// `host:port` as tiberius prints it; an IPv6 host may carry brackets.
pub fn split_addr(addr: &str) -> Option<(&str, u16)> {
    let (host, port) = addr.rsplit_once(':')?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    Some((host, port.parse().ok()?)).filter(|(h, _)| !h.is_empty())
}

/// A loggable error kind: the server error number or the error class, never message text.
pub fn kind(e: &tiberius::error::Error) -> String {
    use tiberius::error::Error as E;
    match e {
        E::Server(t) => format!("server error {}", t.code()),
        E::Io { .. } => "io".into(),
        E::Tls(_) => "tls".into(),
        E::Protocol(_) => "protocol".into(),
        E::Conversion(_) => "conversion".into(),
        E::Routing { .. } => "routing".into(),
        _ => "other".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_strings_parse_without_echoing_and_addresses_split() {
        let c = parse(
            "server=tcp:db.internal,14330;database=facts;user=reader;password=x;TrustServerCertificate=true",
        )
        .expect("ado");
        assert_eq!(split_addr(&c.get_addr()), Some(("db.internal", 14330)));
        let c = parse("jdbc:sqlserver://10.0.0.5:1433;databaseName=facts;user=r;password=x").expect("jdbc");
        assert_eq!(split_addr(&c.get_addr()), Some(("10.0.0.5", 1433)));
        assert_eq!(split_addr("[fd00:ec2::254]:1433"), Some(("fd00:ec2::254", 1433)));
        assert_eq!(split_addr(":1433"), None);
    }
}
