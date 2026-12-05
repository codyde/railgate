//! Reverse `connect`: a client asks the relay to dial a target from the
//! relay's network. Targets must match `RAILGATE_CONNECT_ALLOW`; an empty
//! allow-list disables the feature entirely.
//!
//! Glob rules: one pattern is `HOST:PORT`, matched case-insensitively.
//! `*` (and `?`) match within a single host label and within the port; a `*`
//! host label never crosses a dot. So `*.railway.internal:*` matches
//! `postgres.railway.internal:5432` but not `evil.com:5432` or
//! `x.railway.internal.evil.com:1`.

use std::time::Duration;

use railgate_proto::{read_frame, write_frame, ConnectReply, MuxIncoming, StreamOpen};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use crate::access::{self, Principal};
use crate::state::SharedState;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Accept and serve client-opened streams for the life of the session.
pub(crate) async fn drain_incoming(
    state: SharedState,
    principal: std::sync::Arc<Principal>,
    mut incoming: MuxIncoming,
) {
    while let Some(mut stream) = incoming.accept().await {
        let state = state.clone();
        let principal = principal.clone();
        tokio::spawn(async move {
            match read_frame::<_, StreamOpen>(&mut stream).await {
                Ok(Some(StreamOpen::Connect { target })) => {
                    handle_connect(state, principal, stream, target).await;
                }
                Ok(Some(_)) | Ok(None) => {
                    let _ = stream.shutdown().await;
                }
                Err(_) => {
                    let _ = stream.shutdown().await;
                }
            }
        });
    }
}

async fn handle_connect(
    state: SharedState,
    principal: std::sync::Arc<Principal>,
    mut stream: railgate_proto::MuxStream,
    target: String,
) {
    if split_host_port(&target).is_none() {
        state
            .metrics
            .connect_result(crate::metrics::ConnectResult::Error);
        reply(
            &mut stream,
            false,
            Some(format!("target \"{target}\" must be host:port")),
        )
        .await;
        return;
    }

    if let Err(message) = access::connect_allowed(&state.cfg, &principal, &target) {
        state
            .metrics
            .connect_result(crate::metrics::ConnectResult::Denied);
        reply(&mut stream, false, Some(message)).await;
        return;
    }

    match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&target)).await {
        Ok(Ok(mut socket)) => {
            state
                .metrics
                .connect_result(crate::metrics::ConnectResult::Ok);
            let _ = socket.set_nodelay(true);
            if !reply(&mut stream, true, None).await {
                return;
            }
            let _ = tokio::io::copy_bidirectional(&mut stream, &mut socket).await;
            let _ = stream.shutdown().await;
        }
        Ok(Err(err)) => {
            state
                .metrics
                .connect_result(crate::metrics::ConnectResult::Error);
            reply(
                &mut stream,
                false,
                Some(format!("could not connect to {target}: {err}")),
            )
            .await;
        }
        Err(_) => {
            state
                .metrics
                .connect_result(crate::metrics::ConnectResult::Error);
            reply(
                &mut stream,
                false,
                Some(format!("timed out connecting to {target}")),
            )
            .await;
        }
    }
}

async fn reply(stream: &mut railgate_proto::MuxStream, ok: bool, error: Option<String>) -> bool {
    if write_frame(stream, &ConnectReply { ok, error })
        .await
        .is_ok()
    {
        return true;
    }
    let _ = stream.shutdown().await;
    false
}

/// True when `target` matches at least one allow-list pattern.
pub(crate) fn allowed(patterns: &[String], target: &str) -> bool {
    patterns.iter().any(|pattern| glob_match(pattern, target))
}

/// Match `target` (`host:port`) against one `HOST:PORT` glob.
pub(crate) fn glob_match(pattern: &str, target: &str) -> bool {
    let Some((pattern_host, pattern_port)) = split_host_port(pattern) else {
        return false;
    };
    let Some((target_host, target_port)) = split_host_port(target) else {
        return false;
    };
    host_match(pattern_host, target_host) && wildcard_eq(pattern_port, target_port)
}

/// Split `host:port`; IPv6 literals use `[addr]:port`.
fn split_host_port(value: &str) -> Option<(&str, &str)> {
    if value.starts_with('[') {
        let close = value.find(']')?;
        let host = &value[..=close];
        let port = value[close + 1..].strip_prefix(':')?;
        if port.is_empty() {
            return None;
        }
        return Some((host, port));
    }
    let idx = value.rfind(':')?;
    let host = &value[..idx];
    let port = &value[idx + 1..];
    if host.is_empty() || port.is_empty() {
        return None;
    }
    Some((host, port))
}

fn host_match(pattern: &str, host: &str) -> bool {
    let pattern_labels: Vec<&str> = pattern.split('.').collect();
    let host_labels: Vec<&str> = host.split('.').collect();
    if host_labels.iter().any(|label| label.is_empty()) {
        return false;
    }
    pattern_labels.len() == host_labels.len()
        && pattern_labels
            .iter()
            .zip(host_labels.iter())
            .all(|(pattern, label)| wildcard_eq(pattern, label))
}

/// Case-insensitive `*`/`?` wildcard matching within one component.
fn wildcard_eq(pattern: &str, text: &str) -> bool {
    let pattern = pattern.as_bytes();
    let text = text.as_bytes();
    let mut pi = 0;
    let mut ti = 0;
    let mut star: Option<usize> = None;
    let mut star_text = 0;

    while ti < text.len() {
        if pi < pattern.len()
            && (pattern[pi] == b'?' || pattern[pi].eq_ignore_ascii_case(&text[ti]))
        {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            star_text = ti;
        } else if let Some(star_pi) = star {
            pi = star_pi + 1;
            star_text += 1;
            ti = star_text;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == b'*' {
        pi += 1;
    }
    pi == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allow(patterns: &[&str], target: &str) -> bool {
        let patterns: Vec<String> = patterns.iter().map(|p| p.to_string()).collect();
        allowed(&patterns, target)
    }

    #[test]
    fn wildcard_host_and_port() {
        assert!(glob_match(
            "*.railway.internal:*",
            "postgres.railway.internal:5432"
        ));
        assert!(glob_match(
            "*.railway.internal:*",
            "redis.railway.internal:6379"
        ));
        assert!(!glob_match("*.railway.internal:*", "evil.com:5432"));
        assert!(!glob_match(
            "*.railway.internal:*",
            "x.railway.internal.evil.com:1"
        ));
        assert!(!glob_match(
            "*.railway.internal:*",
            "postgres.railway.internal"
        ));
        assert!(!glob_match("*.railway.internal:*", ".railway.internal:1"));
    }

    #[test]
    fn wildcard_does_not_cross_labels() {
        assert!(!glob_match("*.internal:*", "a.b.internal:1"));
        assert!(glob_match("*.*.internal:*", "a.b.internal:1"));
        assert!(!glob_match("*.*.internal:*", "a.internal:1"));
    }

    #[test]
    fn exact_and_partial_patterns() {
        assert!(glob_match("localhost:5432", "localhost:5432"));
        assert!(!glob_match("localhost:5432", "localhost:5433"));
        assert!(glob_match("localhost:54*", "localhost:5432"));
        assert!(!glob_match("localhost:54*", "localhost:6432"));
        assert!(glob_match("db-*.internal:5432", "db-1.internal:5432"));
        assert!(glob_match("10.0.0.*:5432", "10.0.0.7:5432"));
        assert!(!glob_match("10.0.0.*:5432", "10.0.1.7:5432"));
    }

    #[test]
    fn case_insensitive_and_ipv6() {
        assert!(glob_match(
            "*.Railway.Internal:*",
            "DB.railway.internal:5432"
        ));
        assert!(glob_match("[::1]:*", "[::1]:5432"));
        assert!(!glob_match("[::1]:*", "[::2]:5432"));
    }

    #[test]
    fn never_allowed_by_default_and_rejects_bad_patterns() {
        assert!(!allow(&[], "localhost:5432"));
        assert!(!glob_match("*", "localhost:5432"));
        assert!(!glob_match("localhost", "localhost:5432"));
        assert!(!glob_match("localhost:", "localhost:5432"));
        assert!(!glob_match(":5432", "localhost:5432"));
    }
}
