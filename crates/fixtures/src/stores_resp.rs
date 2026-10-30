//! The Redis double: a RESP2 listener that answers `AUTH` and `FT.SEARCH` over the same two
//! documents as the HTTP stores. `FT.SEARCH` returns `salary-bands` only when a bound parameter
//! is exactly its id (the way the query engine binds a granted id), returns the fields the
//! request's `RETURN` names (as strings, like a HASH) plus the distance alias, and answers an error
//! reply for an index named `broken`. Each command is recorded: `path` is the command and index,
//! `body` its arguments as JSON strings (the vector blob as `<vector>`), and `AUTH` as an `auth`
//! header. A child module of `stores.rs`, so it shares the recorder and documents.

use std::{net::SocketAddr, sync::Arc};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use super::{Recorder, Seen, matching};

/// Serve RESP on `addr`, recording into `rec`. Returns the bound address.
pub async fn spawn_redis(addr: SocketAddr, rec: Arc<Recorder>) -> Result<SocketAddr, String> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| e.to_string())?;
    let bound = listener.local_addr().map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let rec = rec.clone();
            tokio::spawn(async move {
                let mut io = BufReader::new(socket);
                while let Some(args) = command(&mut io).await {
                    let reply = answer(&rec, &args);
                    if io.get_mut().write_all(&reply).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    Ok(bound)
}

/// One command: an array of bulk strings. `None` at end of stream or on anything else.
async fn command(io: &mut BufReader<tokio::net::TcpStream>) -> Option<Vec<Vec<u8>>> {
    async fn header(io: &mut BufReader<tokio::net::TcpStream>, kind: u8) -> Option<usize> {
        let mut line = String::new();
        io.read_line(&mut line).await.ok()?;
        let rest = line.strip_suffix("\r\n")?.strip_prefix(kind as char)?;
        rest.parse().ok().filter(|n| *n <= 1 << 20)
    }
    let n = header(io, b'*').await?;
    let mut args = Vec::with_capacity(n.min(4096));
    for _ in 0..n {
        let len = header(io, b'$').await?;
        let mut buf = vec![0; len + 2];
        io.read_exact(&mut buf).await.ok()?;
        buf.truncate(len);
        args.push(buf);
    }
    Some(args)
}

fn bulk(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(format!("${}\r\n", b.len()).as_bytes());
    out.extend_from_slice(b);
    out.extend_from_slice(b"\r\n");
}

fn answer(rec: &Recorder, args: &[Vec<u8>]) -> Vec<u8> {
    let text = |b: &Vec<u8>| String::from_utf8_lossy(b).into_owned();
    let name = args.first().map(text).unwrap_or_default().to_ascii_uppercase();
    if name == "AUTH" {
        let creds: Vec<String> = args[1..].iter().map(text).collect();
        rec.push(Seen {
            path: "AUTH".into(),
            headers: vec![("auth".into(), creds.join(" "))],
            body: json!([]),
        });
        return b"+OK\r\n".to_vec();
    }
    if name != "FT.SEARCH" || args.len() < 3 {
        return b"-ERR unknown command\r\n".to_vec();
    }
    let index = text(&args[1]);
    // The vector follows its `vec` parameter name; every other argument is text.
    let shown: Vec<Value> = args
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let blob = i > 0 && args[i - 1] == b"vec";
            json!(if blob { "<vector>".to_owned() } else { text(a) })
        })
        .collect();
    rec.push(Seen {
        path: format!("FT.SEARCH {index}"),
        headers: vec![],
        body: Value::Array(shown.clone()),
    });
    if index.contains("broken") {
        return b"-ERR fixture failure\r\n".to_vec();
    }
    let at = |word: &str| args.iter().position(|a| a == word.as_bytes());
    // Granted ids arrive as whole parameter values; the query text never holds them.
    let params = at("PARAMS").map_or(&args[0..0], |i| &args[i + 2..]);
    let granted = params
        .chunks(2)
        .any(|kv| kv.get(1).is_some_and(|v| v == b"salary-bands"));
    let returned: Vec<String> = at("RETURN").map_or(vec![], |i| {
        let n: usize = text(&args[i + 1]).parse().unwrap_or(0);
        args[i + 2..(i + 2 + n).min(args.len())]
            .iter()
            .map(text)
            .collect()
    });
    let k: usize = at("LIMIT").map_or(10, |i| text(&args[i + 2]).parse().unwrap_or(10));
    let filter = if granted { "salary-bands" } else { "" };
    let hits = matching(&index, filter, k);
    let mut out = format!("*{}\r\n:{}\r\n", 1 + 2 * hits.len(), hits.len()).into_bytes();
    for (score, payload, body) in hits {
        bulk(
            &mut out,
            format!("doc:{}", payload["doc_id"].as_str().unwrap_or("")).as_bytes(),
        );
        let mut pairs: Vec<(String, String)> = vec![];
        for f in &returned {
            let v = match (f.as_str(), &payload[f.as_str()]) {
                ("body", _) => body.to_owned(),
                (f, _) if f.starts_with("__") => format!("{}", 1.0 - score),
                (_, Value::String(s)) => s.clone(),
                (_, Value::Null) => continue,
                (_, v) => v.to_string(),
            };
            pairs.push((f.clone(), v));
        }
        out.extend_from_slice(format!("*{}\r\n", 2 * pairs.len()).as_bytes());
        for (f, v) in pairs {
            bulk(&mut out, f.as_bytes());
            bulk(&mut out, v.as_bytes());
        }
    }
    out
}
