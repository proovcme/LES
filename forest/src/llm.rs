use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

struct LlmWorkerHandle {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

pub struct LocalLlm {
    worker: Mutex<Option<LlmWorkerHandle>>,
    script_path: Option<PathBuf>,
}

#[derive(Serialize)]
pub struct ClusterSample {
    pub id: String,
    pub samples: Vec<String>,
}

#[derive(Serialize)]
struct LabelTopicsReq<'a> {
    cmd: &'static str,
    clusters: &'a [ClusterSample],
}

#[derive(Serialize)]
struct SummarizeReq<'a> {
    cmd: &'static str,
    name: &'a str,
    rel_path: &'a str,
    ext: &'a str,
    text: &'a str,
}

#[derive(Serialize)]
pub struct AskPassage {
    pub index: usize,
    pub locator: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive_member: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section_address: Option<String>,
}

#[derive(Serialize)]
struct AskFileReq<'a> {
    cmd: &'static str,
    name: &'a str,
    rel_path: &'a str,
    question: &'a str,
    passages: &'a [AskPassage],
}

#[derive(Deserialize)]
struct AskFileResp {
    answer: Option<String>,
}

#[derive(Deserialize)]
struct ReadyResp {
    ready: Option<bool>,
}

#[derive(Deserialize)]
struct LabelTopicsResp {
    labels: Option<HashMap<String, String>>,
}

#[derive(Deserialize)]
struct SummarizeResp {
    summary: Option<String>,
}

fn find_llm_script() -> Option<PathBuf> {
    if std::env::var("LES_LLM_DISABLE").ok().as_deref() == Some("1") {
        return None;
    }
    if let Ok(custom) = std::env::var("LES_LLM_SCRIPT") {
        let p = PathBuf::from(custom);
        if p.is_file() {
            return Some(p);
        }
    }
    if std::env::var("LES_LLM_MODEL").unwrap_or_default().trim().is_empty() { return None; }
    let local = PathBuf::from("tools/les-llm.py");
    if local.is_file() {
        return Some(local);
    }
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .skip(1)
        .take(4)
        .map(|dir| dir.join("tools/les-llm.py"))
        .find(|path| path.is_file())
}

impl LocalLlm {
    pub fn new(allowed: bool) -> Self {
        Self {
            worker: Mutex::new(None),
            script_path: allowed.then(find_llm_script).flatten(),
        }
    }

    pub fn is_available(&self) -> bool {
        self.script_path.is_some()
    }

    fn ensure_started<'a>(
        guard: &'a mut Option<LlmWorkerHandle>,
        script: &PathBuf,
    ) -> Option<&'a mut LlmWorkerHandle> {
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
        let mut handle = LlmWorkerHandle {
            _child: child,
            stdin,
            stdout,
        };

        let mut ready_line = String::new();
        if handle.stdout.read_line(&mut ready_line).ok()? == 0 {
            return None;
        }
        let parsed: ReadyResp = serde_json::from_str(&ready_line).ok()?;
        if parsed.ready != Some(true) {
            return None;
        }
        *guard = Some(handle);
        guard.as_mut()
    }

    pub fn label_topics(&self, clusters: &[ClusterSample]) -> Option<HashMap<String, String>> {
        if clusters.is_empty() {
            return Some(HashMap::new());
        }
        let script = self.script_path.as_ref()?;
        let mut guard = self.worker.lock().ok()?;
        let handle = Self::ensure_started(&mut guard, script)?;
        let req = serde_json::to_string(&LabelTopicsReq {
            cmd: "label_topics",
            clusters,
        })
        .ok()?;
        writeln!(handle.stdin, "{req}").ok()?;
        handle.stdin.flush().ok()?;

        let mut line = String::new();
        if handle.stdout.read_line(&mut line).ok()? == 0 {
            *guard = None;
            return None;
        }
        let resp: LabelTopicsResp = serde_json::from_str(&line).ok()?;
        resp.labels
    }

    pub fn summarize(&self, name: &str, rel_path: &str, ext: &str, text: &str) -> Option<String> {
        let script = self.script_path.as_ref()?;
        let mut guard = self.worker.lock().ok()?;
        let handle = Self::ensure_started(&mut guard, script)?;
        let req = serde_json::to_string(&SummarizeReq {
            cmd: "summarize",
            name,
            rel_path,
            ext,
            text,
        })
        .ok()?;
        writeln!(handle.stdin, "{req}").ok()?;
        handle.stdin.flush().ok()?;

        let mut line = String::new();
        if handle.stdout.read_line(&mut line).ok()? == 0 {
            *guard = None;
            return None;
        }
        let resp: SummarizeResp = serde_json::from_str(&line).ok()?;
        resp.summary.filter(|s| !s.trim().is_empty())
    }

    pub fn ask_file(
        &self,
        name: &str,
        rel_path: &str,
        question: &str,
        passages: &[AskPassage],
    ) -> Option<String> {
        let script = self.script_path.as_ref()?;
        let mut guard = self.worker.lock().ok()?;
        let handle = Self::ensure_started(&mut guard, script)?;
        let req = serde_json::to_string(&AskFileReq {
            cmd: "ask_file",
            name,
            rel_path,
            question,
            passages,
        })
        .ok()?;
        writeln!(handle.stdin, "{req}").ok()?;
        handle.stdin.flush().ok()?;

        let mut line = String::new();
        if handle.stdout.read_line(&mut line).ok()? == 0 {
            *guard = None;
            return None;
        }
        let resp: AskFileResp = serde_json::from_str(&line).ok()?;
        resp.answer.filter(|s| !s.trim().is_empty())
    }
}
