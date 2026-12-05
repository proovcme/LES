use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

pub const NEURAL_DIM: usize = 384;

struct WorkerHandle {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    dim: usize,
}

pub struct NeuralEmbedder {
    worker: Mutex<Option<WorkerHandle>>,
    script_path: Option<PathBuf>,
}

#[derive(Serialize)]
struct QueryReq<'a> {
    mode: &'static str,
    text: &'a str,
}

#[derive(Serialize)]
struct PassagesReq<'a> {
    mode: &'static str,
    texts: &'a [String],
}

#[derive(Deserialize)]
struct ReadyResp {
    ready: Option<bool>,
    dim: Option<usize>,
}

#[derive(Deserialize)]
struct QueryResp {
    vector: Option<Vec<i8>>,
}

#[derive(Deserialize)]
struct PassagesResp {
    vectors: Option<Vec<Vec<i8>>>,
}

fn find_embed_script() -> Option<PathBuf> {
    let local = PathBuf::from("tools/les-embed.py");
    if local.is_file() { return Some(local); }
    let exe = std::env::current_exe().ok()?;
    exe.ancestors().skip(1).take(4)
        .map(|dir| dir.join("tools/les-embed.py"))
        .find(|path| path.is_file())
}

impl NeuralEmbedder {
    pub fn new(allowed: bool) -> Self {
        Self {
            worker: Mutex::new(None),
            script_path: allowed.then(find_embed_script).flatten(),
        }
    }

    pub fn is_available(&self) -> bool {
        self.script_path.is_some()
    }

    fn ensure_started<'a>(
        guard: &'a mut Option<WorkerHandle>,
        script: &PathBuf,
    ) -> Option<&'a mut WorkerHandle> {
        if guard.is_some() {
            return guard.as_mut();
        }
        let mut child = Command::new("python3")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let stdin = child.stdin.take()?;
        let stdout = BufReader::new(child.stdout.take()?);
        let mut handle = WorkerHandle {
            _child: child,
            stdin,
            stdout,
            dim: NEURAL_DIM,
        };

        let mut ready_line = String::new();
        if handle.stdout.read_line(&mut ready_line).ok()? == 0 {
            return None;
        }
        let parsed: ReadyResp = serde_json::from_str(&ready_line).ok()?;
        if parsed.ready != Some(true) {
            return None;
        }
        if let Some(d) = parsed.dim {
            if d >= 64 && d <= 4096 {
                handle.dim = d;
            }
        }
        *guard = Some(handle);
        guard.as_mut()
    }

    pub fn embed_query(&self, query: &str) -> Option<Vec<i8>> {
        let script = self.script_path.as_ref()?;
        let mut guard = self.worker.lock().ok()?;
        let handle = Self::ensure_started(&mut guard, script)?;
        let expected_dim = handle.dim;
        let req = serde_json::to_string(&QueryReq {
            mode: "query",
            text: query,
        })
        .ok()?;
        writeln!(handle.stdin, "{req}").ok()?;
        handle.stdin.flush().ok()?;

        let mut line = String::new();
        if handle.stdout.read_line(&mut line).ok()? == 0 {
            *guard = None;
            return None;
        }
        let resp: QueryResp = serde_json::from_str(&line).ok()?;
        resp.vector.filter(|v| v.len() == expected_dim)
    }

    pub fn embed_passages(&self, texts: &[String]) -> Option<Vec<Vec<i8>>> {
        let script = self.script_path.as_ref()?;
        let mut guard = self.worker.lock().ok()?;
        let handle = Self::ensure_started(&mut guard, script)?;
        let expected_dim = handle.dim;
        let req = serde_json::to_string(&PassagesReq {
            mode: "passages",
            texts,
        })
        .ok()?;
        writeln!(handle.stdin, "{req}").ok()?;
        handle.stdin.flush().ok()?;

        let mut line = String::new();
        if handle.stdout.read_line(&mut line).ok()? == 0 {
            *guard = None;
            return None;
        }
        let resp: PassagesResp = serde_json::from_str(&line).ok()?;
        resp.vectors
            .filter(|vs| vs.len() == texts.len() && vs.iter().all(|v| v.len() == expected_dim))
    }
}

pub fn dot_i8(a: &[i8], b: &[i8]) -> f32 {
    let mut sum: i32 = 0;
    for i in 0..a.len().min(b.len()) {
        sum += (a[i] as i32) * (b[i] as i32);
    }
    (sum as f32) / (127.0 * 127.0)
}
