//! Keep Ollama's loopback runner below Windows' sustained socket capacity.
use super::read_body;
use crate::model_http::Reply;
use axum::http::StatusCode;
use serde_json::{json, Value};
use std::{future::Future, time::Duration};
use tokio::{sync::Mutex, time::Instant};

const ERROR_LIMIT: usize = 4096;
// A fragment can open several internal Ollama connections. Pace fragments, including retries.
const WINDOWS_RATES: [u64; 3] = [18, 24, 30];
const STABLE_WINDOW: Duration = Duration::from_secs(300);
const STABLE_INPUTS: usize = 4096;
static WINDOWS_PACE: Mutex<Pace> = Mutex::const_new(Pace {
    next: None,
    window_started: None,
    tier: 0,
    completed: 0,
});

#[derive(Default)]
struct Pace {
    next: Option<Instant>,
    window_started: Option<Instant>,
    tier: usize,
    completed: usize,
}

impl Pace {
    fn rate(&self) -> u64 {
        WINDOWS_RATES[self.tier]
    }

    fn reset(&mut self, now: Instant) {
        self.tier = 0;
        self.window_started = Some(now);
        self.completed = 0;
    }

    fn reset_after_idle(&mut self, now: Instant) {
        if self
            .next
            .is_none_or(|ready| now.saturating_duration_since(ready) >= STABLE_WINDOW)
        {
            let previous = self.rate();
            self.reset(now);
            log_rate(previous, self.rate(), "idle");
        }
    }

    fn success(&mut self, now: Instant, inputs: usize) {
        self.completed = self.completed.saturating_add(inputs);
        if self.tier + 1 < WINDOWS_RATES.len()
            && self.completed >= STABLE_INPUTS
            && self
                .window_started
                .is_some_and(|start| now.saturating_duration_since(start) >= STABLE_WINDOW)
        {
            self.tier += 1;
            self.window_started = Some(now);
            self.completed = 0;
        }
    }
}

fn spacing(inputs: usize, rate: u64) -> Duration {
    Duration::from_nanos((inputs as u64 * 1_000_000_000).div_ceil(rate))
}

fn log_rate(before: u64, after: u64, reason: &str) {
    if after != before {
        eprintln!(
            "{}",
            json!({"event":"embedding_ollama_rate_change","from":before,"to":after,"reason":reason})
        );
    }
}

async fn pace(pacer: &Mutex<Pace>, inputs: usize) {
    let mut turn = pacer.lock().await;
    turn.reset_after_idle(Instant::now());
    if let Some(ready) = turn.next {
        tokio::time::sleep_until(ready).await;
    }
    turn.next = Some(Instant::now() + spacing(inputs, turn.rate()));
}

fn classify(body: &[u8]) -> &'static str {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return "invalid_error_body";
    };
    let Some(reason) = value["error"].as_str() else {
        return "missing_error_message";
    };
    let reason = reason.to_ascii_lowercase();
    let matches = |phrases: &[&str]| phrases.iter().any(|phrase| reason.contains(phrase));
    if matches(&[
        "only one usage of each socket address",
        "address already in use",
        "no buffer space available",
        "wsaeaddrinuse",
        "wsaenobufs",
        "только одно использование каждого адреса сокета",
        "недостаточно места в буфере сокета",
    ]) {
        "socket_ports_exhausted"
    } else if matches(&[
        "connectex:",
        "dial tcp ",
        "wsarecv:",
        "connection reset by peer",
        "connection refused",
        "broken pipe",
    ]) {
        "runner_connection_failed"
    } else if matches(&["no slots available", "model is loading", "server is busy"]) {
        "runner_busy"
    } else if matches(&["exceeds the context length", "maximum context length"]) {
        "context_length_exceeded"
    } else if matches(&["nan or inf", "unsupported value: nan", "non-finite"]) {
        "non_finite_embedding"
    } else if matches(&["out of memory", "cuda error: memory allocation"]) {
        "runner_out_of_memory"
    } else if matches(&[
        "invalid input",
        "missing request body",
        "no text, image, or audio",
    ]) {
        "invalid_input"
    } else {
        // The provider may echo a fragment, path, or credentials in an unknown message.
        "unclassified_ollama_error"
    }
}

#[derive(Debug)]
pub(super) enum Failure {
    Http(StatusCode, &'static str),
    Transport(&'static str),
}

impl Failure {
    fn retry_delay(&self, attempt: usize) -> Option<Duration> {
        let overloaded = match self {
            Self::Http(status, reason) => match (status.as_u16(), *reason) {
                (400 | 408 | 429 | 500 | 502 | 503 | 504, "socket_ports_exhausted") => true,
                (400, "runner_connection_failed" | "runner_busy") => false,
                (
                    _,
                    "invalid_input"
                    | "context_length_exceeded"
                    | "non_finite_embedding"
                    | "runner_out_of_memory",
                ) => return None,
                (408 | 429 | 500 | 502 | 503 | 504, _) => false,
                _ => return None,
            },
            Self::Transport(
                "UPSTREAM_UNREACHABLE" | "UPSTREAM_TIMEOUT" | "UPSTREAM_STREAM_INTERRUPTED",
            ) => false,
            _ => return None,
        };
        let delays = if overloaded {
            [2_000, 5_000]
        } else {
            [750, 2_000]
        };
        delays.get(attempt - 1).copied().map(Duration::from_millis)
    }

    fn detail(&self) -> (Option<u16>, &'static str) {
        match self {
            Self::Http(status, reason) => (Some(status.as_u16()), reason),
            Self::Transport(reason) => (None, reason),
        }
    }

    pub(super) fn code(&self, defer_file: bool) -> String {
        match self {
            Self::Http(StatusCode::BAD_REQUEST, _)
                if defer_file && self.retry_delay(1).is_some() =>
            {
                "OLLAMA_EMBEDDING_TEMPORARY".into()
            }
            Self::Http(status, _) => format!("UPSTREAM_HTTP_ERROR: {}", status.as_u16()),
            Self::Transport(code) => (*code).to_owned(),
        }
    }
}

pub(super) async fn request<F, Fut>(
    local: bool,
    indexing: bool,
    inputs: usize,
    limit: usize,
    send: F,
) -> Result<Vec<u8>, Failure>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<Reply, &'static str>>,
{
    let mut attempt = 1;
    loop {
        if cfg!(windows) && local {
            pace(&WINDOWS_PACE, inputs).await;
        }
        let failure = match send().await {
            Ok(reply) if reply.status.is_success() => match read_body(reply.source, limit).await {
                Ok(bytes) => {
                    if cfg!(windows) && local && indexing && attempt == 1 {
                        let mut pace = WINDOWS_PACE.lock().await;
                        let previous = pace.rate();
                        pace.success(Instant::now(), inputs);
                        log_rate(previous, pace.rate(), "stable");
                    }
                    if attempt > 1 {
                        eprintln!(
                            "{}",
                            json!({"event":"embedding_ollama_recovered","attempt":attempt,"inputs":inputs})
                        );
                    }
                    return Ok(bytes);
                }
                Err(code) => Failure::Transport(code),
            },
            Ok(reply) => {
                let reason = match read_body(reply.source, ERROR_LIMIT).await {
                    Ok(body) => classify(&body),
                    Err("UPSTREAM_RESPONSE_TOO_LARGE") => "error_body_too_large",
                    Err(_) => "error_body_unavailable",
                };
                Failure::Http(reply.status, reason)
            }
            Err(code) => Failure::Transport(code),
        };
        let delay = if local {
            failure.retry_delay(attempt)
        } else {
            None
        };
        let (status, reason) = failure.detail();
        if cfg!(windows) && local && failure.retry_delay(1).is_some() {
            let mut pace = WINDOWS_PACE.lock().await;
            let previous = pace.rate();
            pace.reset(Instant::now());
            log_rate(previous, pace.rate(), reason);
        }
        eprintln!(
            "{}",
            json!({"event":"embedding_ollama_failed","http_status":status,"reason":reason,
            "attempt":attempt,"inputs":inputs,"retry_delay_ms":delay.map(|d| d.as_millis() as u64)})
        );
        let Some(delay) = delay else {
            return Err(failure);
        };
        tokio::time::sleep(delay).await;
        attempt += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use futures_util::{stream, StreamExt};
    use std::cell::Cell;

    fn reply(status: StatusCode, body: &'static [u8]) -> Reply {
        Reply {
            status,
            source: stream::iter([Ok(Bytes::from_static(body))]).boxed(),
            location: None,
            content_type: None,
            mcp_session: None,
        }
    }

    fn run<T>(future: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn classifies_socket_failures_without_retaining_provider_text() {
        assert_eq!(classify(br#"{"error":"health resp: dial tcp: connectex: Only one usage of each socket address is normally permitted."}"#), "socket_ports_exhausted");
        assert_eq!(
            classify(br#"{"error":"dial tcp: connectex: target machine actively refused it"}"#),
            "runner_connection_failed"
        );
        assert_eq!(
            classify(br#"{"error":"arbitrary private content"}"#),
            "unclassified_ollama_error"
        );
        let socket = Failure::Http(StatusCode::BAD_REQUEST, "socket_ports_exhausted");
        assert_eq!(socket.retry_delay(1), Some(Duration::from_secs(2)));
        assert_eq!(socket.retry_delay(2), Some(Duration::from_secs(5)));
        assert_eq!(socket.retry_delay(3), None);
    }

    #[test]
    fn recovers_after_two_temporary_bad_requests() {
        let calls = Cell::new(0);
        let raw = run(request(true, false, 1, 128, || async {
            calls.set(calls.get() + 1);
            if calls.get() <= 2 {
                Ok(reply(
                    StatusCode::BAD_REQUEST,
                    br#"{"error":"no slots available after 10 retries"}"#,
                ))
            } else {
                Ok(reply(StatusCode::OK, b"valid batch"))
            }
        }))
        .unwrap();
        assert_eq!(calls.get(), 3);
        assert_eq!(raw, b"valid batch");
    }

    #[test]
    fn preserves_terminal_status_for_permanent_and_remote_failures() {
        for (local, body) in [
            (
                true,
                &br#"{"error":"the input length exceeds the context length"}"#[..],
            ),
            (false, &br#"{"error":"no slots available"}"#[..]),
        ] {
            let calls = Cell::new(0);
            let error = run(request(local, false, 1, 128, || async {
                calls.set(calls.get() + 1);
                Ok(reply(StatusCode::BAD_REQUEST, body))
            }))
            .unwrap_err();
            assert_eq!(calls.get(), 1);
            assert_eq!(error.code(local), "UPSTREAM_HTTP_ERROR: 400");
        }
    }

    #[test]
    fn exhausted_local_bad_request_can_defer_the_file() {
        let calls = Cell::new(0);
        let error = run(request(true, false, 1, 128, || async {
            calls.set(calls.get() + 1);
            Ok(reply(
                StatusCode::BAD_REQUEST,
                br#"{"error":"connection refused"}"#,
            ))
        }))
        .unwrap_err();
        assert_eq!(calls.get(), 3);
        assert_eq!(error.code(true), "OLLAMA_EMBEDDING_TEMPORARY");
        assert_eq!(error.code(false), "UPSTREAM_HTTP_ERROR: 400");
    }

    #[test]
    fn reserves_time_by_input_count_across_callers() {
        run(async {
            let next = Mutex::new(Pace::default());
            let start = Instant::now();
            pace(&next, 2).await;
            pace(&next, 1).await;
            assert!(start.elapsed() >= spacing(2, 18));
        });
        assert_eq!(spacing(18, 18), Duration::from_secs(1));
        assert_eq!(spacing(24, 24), Duration::from_secs(1));
        assert_eq!(spacing(30, 30), Duration::from_secs(1));
    }

    #[test]
    fn increases_only_after_sustained_success_and_recovers_at_baseline() {
        let start = Instant::now();
        let first = start + STABLE_WINDOW;
        let second = first + STABLE_WINDOW;
        let mut pace = Pace::default();
        pace.reset(start);
        pace.success(first - Duration::from_secs(1), STABLE_INPUTS - 2);
        assert_eq!(pace.rate(), 18);
        pace.success(first, 1);
        assert_eq!(pace.rate(), 18);
        pace.success(first, 1);
        assert_eq!(pace.rate(), 24);
        pace.success(second, STABLE_INPUTS);
        assert_eq!(pace.rate(), 30);
        let failed = second + Duration::from_secs(1);
        pace.reset(failed);
        assert_eq!(pace.rate(), 18);
        pace.success(
            failed + STABLE_WINDOW - Duration::from_secs(1),
            STABLE_INPUTS,
        );
        assert_eq!(pace.rate(), 18);
        pace.success(failed + STABLE_WINDOW, 16);
        assert_eq!(pace.rate(), 24);
    }

    #[test]
    fn keeps_the_first_request_after_idle_at_baseline() {
        let last = Instant::now();
        let mut pace = Pace {
            next: Some(last),
            tier: 2,
            ..Pace::default()
        };
        pace.reset_after_idle(last + STABLE_WINDOW - Duration::from_secs(1));
        assert_eq!(pace.rate(), 30);
        pace.reset_after_idle(last + STABLE_WINDOW);
        assert_eq!(pace.rate(), 18);
    }
}
