//! Where a SQL or vector resource may connect. Databases normally live on private networks, so
//! private and loopback addresses are allowed; link-local (the cloud metadata service),
//! unspecified, multicast, reserved and IPv6 transition ranges are refused for every engine
//! (`egress::check_addr` with private networks allowed).
//!
//! PostgreSQL, MySQL and vector (pgvector, `state::pool`): the host from the parsed connection
//! options is checked (an IP literal directly, a name by resolving it, failing closed) when the
//! pool is built. sqlx resolves again when it connects, so a name whose answer changes after
//! that check is not seen; the database URL is an operator-set secret, never request input. A
//! Unix socket path is not a network address and is allowed. SQL Server: tiberius takes an open
//! stream, so every connection resolves the host, checks every address and connects to a
//! checked one (`mssql_pool`).

use std::net::SocketAddr;

use kernel::{ApiError, Code};

use crate::egress::{Refused, check_addr};

const LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Resolve `host:port` and check every address; any refusal refuses the whole answer.
pub async fn resolve_checked(host: &str, port: u16) -> Result<Vec<SocketAddr>, Refused> {
    let lookup = tokio::net::lookup_host((host, port));
    let addrs: Vec<SocketAddr> = match tokio::time::timeout(LOOKUP_TIMEOUT, lookup).await {
        Ok(Ok(a)) => a.collect(),
        _ => return Err(Refused("database host did not resolve")),
    };
    check_all(&addrs)?;
    Ok(addrs)
}

pub fn check_all(addrs: &[SocketAddr]) -> Result<(), Refused> {
    if addrs.is_empty() {
        return Err(Refused("database host resolved to no addresses"));
    }
    addrs.iter().try_for_each(|a| check_addr(a.ip(), true))
}

/// Check a host from parsed options. An empty host or a path is a local socket.
pub async fn check_host(host: &str, port: u16) -> Result<(), ApiError> {
    if host.is_empty() || host.starts_with('/') {
        return Ok(());
    }
    // Bracketed IPv6 literals come back with brackets from some parsers.
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    resolve_checked(bare, port).await.map(|_| ()).map_err(refused)
}

/// A refused database address: logged with the fixed reason, answered as `unavailable`.
pub fn refused(r: Refused) -> ApiError {
    tracing::error!(reason = %r, "resource database address refused");
    ApiError::with_message(Code::Unavailable, "The database address is not allowed.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn metadata_and_link_local_hosts_are_refused_private_ones_pass() {
        for bad in ["169.254.169.254", "[fd00:ec2::254]", "0.0.0.0", "fe80::1"] {
            assert!(check_host(bad, 5432).await.is_err(), "{bad}");
        }
        for ok in ["127.0.0.1", "10.0.0.5", "localhost", "/var/run/postgresql", ""] {
            assert!(check_host(ok, 5432).await.is_ok(), "{ok}");
        }
    }
}
