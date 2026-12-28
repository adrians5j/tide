//! Native ACP (Agent Client Protocol) client.
//!
//! Spawns the `@agentclientprotocol/claude-agent-acp` adapter as a subprocess and
//! talks to it over stdio using **newline-delimited JSON-RPC 2.0** (one complete
//! JSON object per line — NOT LSP `Content-Length` framing).
//!
//! Auth: the adapter drives the Claude Agent SDK, which reuses the subscription
//! OAuth minted by `claude /login` (`~/.claude/.credentials.json`). No
//! `ANTHROPIC_API_KEY` is required.
//!
//! Handshake: `initialize` → `session/new` (returns a `sessionId`) → then each
//! user turn is a `session/prompt`. The adapter streams `session/update`
//! notifications (assistant text, reasoning, tool calls) and, when it wants to
//! touch the filesystem, sends us `fs/read_text_file` / `fs/write_text_file`
//! *requests* which we service against disk. Permission prompts are
//! auto-approved for now.
//!
//! The reader thread turns everything into `AcpEvent`s pushed onto a shared
//! queue; the UI drains them on its render poll (mirroring the run-console).

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

/// Standard base64 (with padding) — image attachments have to reach the adapter
/// as text, and pulling in a crate for 20 lines isn't worth it.
pub fn base64(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(A[(n >> 18) as usize & 63] as char);
        out.push(A[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            A[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            A[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// The other direction: a picture the phone posted arrives as base64 and has to
/// become bytes before anything can draw it. Whitespace and a `data:` prefix are
/// tolerated because a browser's `FileReader` produces both. None when the text
/// isn't base64 at all.
pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.rsplit_once("base64,").map(|(_, rest)| rest).unwrap_or(s);
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => (c - b'A') as u32,
            b'a'..=b'z' => (c - b'a') as u32 + 26,
            b'0'..=b'9' => (c - b'0') as u32 + 52,
            b'+' | b'-' => 62, // `-`/`_` so a URL-safe encoding works too
            b'/' | b'_' => 63,
            _ => return None,
        })
    };
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        if c == b'=' || c.is_ascii_whitespace() {
            continue;
        }
        acc = (acc << 6) | val(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// One thing that happened in the agent conversation, drained by the UI poll.
/// What a tool call has to do with subagents, read off the adapter's
/// `_meta.claudeCode` and the call's input. A call that starts one is
/// `agent`; a call a subagent made names the call that started it in
/// `parent`. Both empty for the main agent's ordinary calls.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sub {
    pub agent: bool,
    pub parent: Option<String>,
    /// The model the subagent was asked to run on (`sonnet`, `haiku`). `None`
    /// when the call didn't say, and the subagent runs on the main one's.
    pub model: Option<String>,
    /// Its `subagent_type` (`Explore`, `general-purpose`).
    pub kind: Option<String>,
    /// For a subagent sent to the background: its transcript, which is the
    /// only place its progress and its end show up. The call itself comes
    /// back at once, with "Async agent launched" and this path.
    pub bg: Option<String>,
    /// A command sent to the background (`run_in_background`, or a Monitor).
    /// The turn can end while it runs, and the agent is woken when it exits.
    pub bg_cmd: bool,
    /// Where that command's output goes, read off the call's result. Its last
    /// line says `[exited with code N]` once the command is over.
    pub bg_out: Option<String>,
}

impl Sub {
    /// Fold what a later update learned into what is already known. An update
    /// resends only what changed, so a missing field keeps its value.
    pub fn merge(&mut self, more: &Sub) {
        self.agent |= more.agent;
        if more.parent.is_some() {
            self.parent = more.parent.clone();
        }
        if more.model.is_some() {
            self.model = more.model.clone();
        }
        if more.kind.is_some() {
            self.kind = more.kind.clone();
        }
        if more.bg.is_some() {
            self.bg = more.bg.clone();
        }
        self.bg_cmd |= more.bg_cmd;
        if more.bg_out.is_some() {
            self.bg_out = more.bg_out.clone();
        }
    }
}

fn sub_of(update: &Value) -> Sub {
    let meta = update.get("_meta").and_then(|m| m.get("claudeCode"));
    let input = update.get("rawInput");
    let text = |v: Option<&Value>, k: &str| {
        v.and_then(|v| v.get(k))
            .and_then(|s| s.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let kind = text(input, "subagent_type");
    let agent = matches!(
        meta.and_then(|m| m.get("toolName"))
            .and_then(|s| s.as_str()),
        Some("Agent" | "Task")
    ) || kind.is_some();
    let result = tool_text(update);
    let bg = result.as_deref().and_then(background_log);
    let bg_cmd = input
        .and_then(|v| v.get("run_in_background"))
        .and_then(|b| b.as_bool())
        .unwrap_or(false)
        || matches!(
            meta.and_then(|m| m.get("toolName")).and_then(|s| s.as_str()),
            Some("Monitor")
        );
    Sub {
        agent: agent || bg.is_some(),
        parent: text(meta, "parentToolUseId"),
        model: if agent { text(input, "model") } else { None },
        kind,
        bg,
        bg_cmd,
        bg_out: result.as_deref().and_then(background_out),
    }
}

/// The transcript a background subagent writes, from the result its launch
/// returns: "Async agent launched successfully. … output_file: <path>".
fn background_log(result: &str) -> Option<String> {
    if !result.trim_start().starts_with("Async agent launched") {
        return None;
    }
    result
        .lines()
        .find_map(|l| l.trim().strip_prefix("output_file:"))
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
}

/// The output file a background command writes, from the notice its call
/// returns: "… Output is being written to: <path>". The wording around it
/// changes between versions; the path is the first word after that phrase.
pub fn background_out(result: &str) -> Option<String> {
    let low = result.to_lowercase();
    let at = low.find("output is being written to")?;
    let rest = &result[at + "output is being written to".len()..];
    let path = rest
        .trim_start_matches([':', ' '])
        .split_whitespace()
        .next()?
        .trim_end_matches(['.', ',']);
    path.starts_with('/').then(|| path.to_string())
}

/// Whether an update came from inside a subagent rather than the main agent.
fn from_subagent(update: &Value) -> bool {
    update
        .get("_meta")
        .and_then(|m| m.get("claudeCode"))
        .and_then(|m| m.get("parentToolUseId"))
        .is_some_and(|p| p.is_string())
}

pub enum AcpEvent {
    /// Session established; the client is now accepting prompts.
    Ready,
    /// A streamed chunk of assistant message text (append to the current bubble).
    Text(String),
    /// A streamed chunk of assistant reasoning ("thinking").
    Thought(String),
    /// A tool call was announced (`tool_call`): id + human title + status, plus
    /// whatever the adapter could say about it yet (a Bash command's purpose, a
    /// task's prompt).
    Tool {
        id: String,
        title: String,
        status: String,
        detail: String,
        sub: Sub,
    },
    /// A tool call changed. Every field is optional: the adapter announces a
    /// call the moment it sees one, while the tool's input is still streaming,
    /// then refines it — which is where a Bash call's actual command arrives,
    /// and later its output.
    ToolUpdate {
        id: String,
        title: Option<String>,
        status: Option<String>,
        detail: Option<String>,
        sub: Sub,
    },
    /// The current prompt turn finished.
    TurnEnd,
    /// A user turn replayed by `session/load` (resuming an earlier session).
    User(String),
    /// Sessions available for this project, newest first: `(id, title)`.
    Sessions(Vec<(String, String)>),
    /// Context consumed by this session so far: `(used, window)` in tokens.
    Usage { used: u64, size: u64 },
    /// The adapter's title for the session (its summary of the first prompt).
    Title(String),
    /// The models this session can run on, as `(id, name)`, and the id of the
    /// one it is running on now. The adapter sends them with every answer that
    /// carries the session's config, so this arrives on `session/new`, on
    /// `session/load`, and again as the confirmation of a switch.
    Models {
        list: Vec<(String, String)>,
        current: String,
    },
    /// Something went wrong (handshake failed, prompt errored, adapter died).
    Error(String),
}

/// The model picker out of an answer's `configOptions`, as `(id, name)` rows
/// and the id in force.
///
/// `session/new`, `session/load` and the answer to a switch all carry the
/// session's config options. The model option's rows may be grouped a level
/// deep (the adapter groups by provider when there is more than one), so one
/// level is flattened out; a group's own entry is not a model.
fn model_config(result: &Value) -> Option<(Vec<(String, String)>, String)> {
    let opt = result
        .get("configOptions")?
        .as_array()?
        .iter()
        .find(|o| o.get("id").and_then(|i| i.as_str()) == Some("model"))?;
    let row = |o: &Value| -> Option<(String, String)> {
        let id = o.get("value")?.as_str()?.to_string();
        let name = o
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or(&id)
            .to_string();
        // "Default (recommended)" says nothing about which model it is; the
        // adapter puts that in the description
        let desc = o.get("description").and_then(|d| d.as_str()).unwrap_or("");
        let name = match id == "default" && !desc.is_empty() {
            true => format!("Default \u{b7} {desc}"),
            false => name,
        };
        Some((id, name))
    };
    let mut list = Vec::new();
    for o in opt.get("options")?.as_array()? {
        match o.get("options").and_then(|g| g.as_array()) {
            Some(group) => list.extend(group.iter().filter_map(row)),
            None => list.extend(row(o)),
        }
    }
    let current = opt
        .get("currentValue")
        .and_then(|c| c.as_str())
        .unwrap_or_default()
        .to_string();
    (!list.is_empty()).then_some((list, current))
}

/// A live ACP session against one project root.
pub struct Acp {
    stdin: Arc<Mutex<ChildStdin>>,
    next_id: AtomicI64,
    session: Arc<Mutex<Option<String>>>,
    // prompts sent before the session existed, with their pictures
    queued: Arc<Mutex<Vec<(String, Vec<(String, String)>)>>>,
    list_id: Arc<Mutex<Option<i64>>>, // id of the in-flight session/list request
    /// What each in-flight request asked for, so an error can name it. An
    /// adapter that answers "Invalid request" and dies says nothing about
    /// which request it refused.
    asked: Arc<Mutex<HashMap<i64, &'static str>>>,
    /// The adapter's last words on stderr. Thrown away until now, which left
    /// a dead agent with no explanation anywhere.
    stderr_tail: Arc<Mutex<Vec<String>>>,
    events: Arc<Mutex<Vec<AcpEvent>>>,
    dirty: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    /// The adapter said it takes `_session/steering`: a message can be put into
    /// the turn that is running instead of waiting behind it. Read off
    /// `initialize`'s `_meta.steering.supported`, so an older adapter simply
    /// never sets it and everything queues as it always did.
    steering: Arc<AtomicBool>,
    child: Mutex<Child>,
}

/// The adapter TIDE talks to, and the version of it.
///
/// Pinned. Unpinned, the installer takes whatever is newest, so a release
/// published at 8pm changes the agent mid-session with nothing in this repo
/// moving — and the first spawn after one races the install, which is how
/// 0.95.0 arrived: `initialize` answered, then `session/list` reached for part
/// of the package that wasn't on disk yet and the adapter exited. To take a
/// newer one, change the version here, so the upgrade is a commit that can be
/// reverted.
///
/// Renamed from `@zed-industries/claude-code-acp`, which is deprecated and
/// frozen at 0.16.
const ADAPTER: &str = "@agentclientprotocol/claude-agent-acp";
const ADAPTER_VERSION: &str = "0.119.2";

/// Where this version of the adapter is installed. One directory per version,
/// so a bump installs beside the old one instead of over it, and a revert finds
/// what it left behind.
fn adapter_dir() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    Some(
        PathBuf::from(home)
            .join(".config/tide/agent")
            .join(ADAPTER_VERSION),
    )
}

/// The file node runs, inside an install directory.
fn adapter_entry(dir: &Path) -> PathBuf {
    dir.join("node_modules")
        .join(ADAPTER)
        .join("dist")
        .join("index.js")
}

/// The adapter's entry point, installed first if this version isn't on disk yet.
///
/// TIDE used to spawn `npx` in the workspace for every session, and npx is npm:
/// before it does anything else, npm parses the repo's `package.json`, and in a
/// workspace repo every member's manifest too. One unparseable manifest and the
/// agent would not start at all. That is not a hypothetical — a merge of
/// webiny-js left eleven `package.json` files with conflict markers in them, and
/// every agent in that workspace died with `npm error JSON.parse` where the
/// transcript should have been. Nothing about running the adapter needs npm, so
/// the pinned version is installed once into TIDE's own directory and run with
/// node, and what is in the repo stops mattering.
///
/// The install is also the only slow part, and it happens once per version
/// rather than once per session.
pub fn ensure_adapter() -> Result<PathBuf, String> {
    let dir = adapter_dir().ok_or("no HOME to install the agent adapter into")?;
    let entry = adapter_entry(&dir);
    if entry.is_file() {
        return Ok(entry);
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("can't make {}: {e}", dir.display()))?;
    // npm walks up from its working directory looking for a package.json and
    // reads whatever it finds. A manifest of our own stops the walk here, so an
    // install can't be derailed by whatever happens to sit above ~/.config.
    let _ = std::fs::write(
        dir.join("package.json"),
        "{\"name\":\"tide-agent\",\"private\":true,\"version\":\"0.0.0\"}\n",
    );
    let out = Command::new("npm")
        .args([
            "install",
            "--no-audit",
            "--no-fund",
            "--no-save",
            "--prefix",
            &dir.to_string_lossy(),
            &format!("{ADAPTER}@{ADAPTER_VERSION}"),
        ])
        .current_dir(&dir)
        .output()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => "npm isn't on PATH (Node 22+)".to_string(),
            _ => format!("couldn't run npm: {e}"),
        })?;
    if entry.is_file() {
        return Ok(entry);
    }
    // npm's last line is the one that says what went wrong; the rest is progress
    let said = String::from_utf8_lossy(&out.stderr);
    let why = said
        .lines()
        .filter(|l| !l.trim().is_empty())
        .next_back()
        .unwrap_or("npm said nothing");
    Err(format!(
        "couldn't install {ADAPTER}@{ADAPTER_VERSION}: {why}"
    ))
}

impl Acp {
    /// Spawn the adapter for `root` and kick off the handshake on a background
    /// thread. `Err` is why it couldn't be launched, in words the pane can show.
    /// `rpc` is TIDE's control channel `(url, token)`; the adapter inherits it,
    /// so the agent's own Bash calls can post review-thread answers back to us
    /// exactly like a terminal agent does.
    pub fn new(root: &Path, rpc: Option<(String, String)>) -> Result<Arc<Acp>, String> {
        let entry = ensure_adapter()?;
        let mut cmd = Command::new("node");
        cmd.arg(entry)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The adapter refuses to launch if it thinks it's nested inside another
        // Claude Code session; clear the markers so it starts cleanly.
        cmd.env_remove("CLAUDECODE");
        cmd.env_remove("CLAUDE_CODE_ENTRYPOINT");
        cmd.env_remove("CLAUDE_CODE_SSE_PORT");
        if let Some((url, token)) = rpc {
            cmd.env("TIDE_RPC", url);
            cmd.env("TIDE_TOKEN", token);
            cmd.env("TIDE_ROOT", root.to_string_lossy().to_string());
        }
        // somewhere of this workspace's own to put a file. Without it an agent
        // writing a payload too long to quote picks `/tmp/brief.json`, and so
        // does the agent in the next workspace.
        let tmp = crate::usage::scratch(root);
        let _ = std::fs::create_dir_all(&tmp);
        cmd.env("TIDE_TMP", tmp);

        let mut child = cmd.spawn().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => "node isn't on PATH (Node 22+)".to_string(),
            _ => format!("couldn't start node: {e}"),
        })?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            return Err("node gave no pipes to talk over".into());
        };
        let stdin = Arc::new(Mutex::new(stdin));
        let stderr = child.stderr.take();

        let acp = Arc::new(Acp {
            stdin: stdin.clone(),
            next_id: AtomicI64::new(1),
            session: Arc::new(Mutex::new(None)),
            queued: Arc::new(Mutex::new(Vec::new())),
            list_id: Arc::new(Mutex::new(None)),
            asked: Arc::new(Mutex::new(HashMap::new())),
            stderr_tail: Arc::new(Mutex::new(Vec::new())),
            events: Arc::new(Mutex::new(Vec::new())),
            dirty: Arc::new(AtomicBool::new(false)),
            ready: Arc::new(AtomicBool::new(false)),
            steering: Arc::new(AtomicBool::new(false)),
            child: Mutex::new(child),
        });

        // Drain stderr into a short ring. npx and the adapter both write their
        // real complaints here — a version refusing to install, a bad
        // argument — and none of it reached the pane before.
        if let Some(stderr) = stderr {
            let tail = acp.stderr_tail.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stderr).lines() {
                    let Ok(line) = line else { break };
                    if line.trim().is_empty() {
                        continue;
                    }
                    if let Ok(mut t) = tail.lock() {
                        t.push(line);
                        let n = t.len();
                        if n > 20 {
                            t.drain(..n - 20);
                        }
                    }
                }
            });
        }

        // Reader thread: parse each JSON line and route it.
        {
            let acp = acp.clone();
            let root = root.to_path_buf();
            std::thread::spawn(move || acp.read_loop(stdout, root));
        }

        // The handshake goes out before this returns. It is two writes to a
        // pipe, so there is nothing to wait for — and on a thread it raced its
        // own caller: `ensure_acp` followed by `list_sessions` could put
        // session/list on the wire first, which 0.95.0 answers with
        // "Invalid request: first ACP request must be initialize" and then
        // exits. Sending it here is what makes that ordering impossible.
        acp.handshake(root.to_path_buf());

        Ok(acp)
    }

    fn handshake(&self, root: PathBuf) {
        // 1. initialize
        self.send(json!({
            "jsonrpc": "2.0",
            "id": self.take_id_for("initialize"),
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": { "fs": { "readTextFile": true, "writeTextFile": true } },
                "clientInfo": { "name": "tide", "version": "0.1.0" }
            }
        }));
        // 2. session/new. The reader stores the returned sessionId; the adapter
        // answers `initialize` first, so a short spin-wait is plenty.
        self.send(json!({
            "jsonrpc": "2.0",
            "id": self.take_id_for("session/new"),
            "method": "session/new",
            "params": { "cwd": root.to_string_lossy(), "mcpServers": [] }
        }));
    }

    fn take_id(&self) -> i64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// An id that remembers which request it belongs to, so an error carrying
    /// it can say what was refused.
    fn take_id_for(&self, method: &'static str) -> i64 {
        let id = self.take_id();
        if let Ok(mut a) = self.asked.lock() {
            a.insert(id, method);
            // the handshake and a long session make a handful of entries, not
            // a leak, but don't let a very long run grow it without bound
            if a.len() > 64 {
                a.clear();
                a.insert(id, method);
            }
        }
        id
    }

    fn send(&self, v: Value) {
        if let Ok(mut w) = self.stdin.lock() {
            let mut line = serde_json::to_vec(&v).unwrap_or_default();
            line.push(b'\n');
            let _ = w.write_all(&line);
            let _ = w.flush();
        }
    }

    fn push(&self, ev: AcpEvent) {
        if let Ok(mut q) = self.events.lock() {
            q.push(ev);
        }
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// True while there are queued events to drain (cheap poll check).
    pub fn dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    /// Session established and ready to accept prompts.
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Relaxed)
    }

    /// The adapter's id for this session, once there is one. The same id
    /// `session/list` hands back, so a session TIDE opened can be recognised
    /// in the resume list later.
    pub fn session_id(&self) -> Option<String> {
        self.session.lock().ok().and_then(|s| s.clone())
    }

    /// Take all queued events (clears the dirty flag).
    pub fn drain(&self) -> Vec<AcpEvent> {
        self.dirty.store(false, Ordering::Relaxed);
        self.events
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default()
    }

    /// Send a user turn. If the session isn't established yet, the prompt is
    /// queued and flushed once `session/new` returns.
    pub fn prompt(&self, text: &str) {
        self.prompt_with(text, &[]);
    }

    /// Send a user turn with image attachments: `(mime type, base64 bytes)`.
    /// Before the session is up, both wait in the queue. Only the text used
    /// to: the first message in a new workspace lost its pictures.
    pub fn prompt_with(&self, text: &str, images: &[(String, String)]) {
        let sid = self.session.lock().ok().and_then(|s| s.clone());
        match sid {
            Some(sid) => self.send_prompt_with(&sid, text, images),
            None => {
                if let Ok(mut q) = self.queued.lock() {
                    q.push((text.to_string(), images.to_vec()));
                }
            }
        }
    }

    /// Can a message be put into the turn that is running, rather than queued
    /// behind it? False until the handshake says so.
    pub fn can_steer(&self) -> bool {
        self.steering.load(Ordering::Relaxed)
    }

    /// Put `text` into the turn that is running (ACP `_session/steering`).
    ///
    /// The adapter hands it to the model at the next moment it can take one,
    /// which is mid-turn rather than after it. With no turn running it starts
    /// one, so this is safe to call either way; TIDE only reaches for it when
    /// the agent is busy, because a prompt is the plainer thing otherwise.
    pub fn steer(&self, text: &str, images: &[(String, String)]) {
        let Some(sid) = self.session.lock().ok().and_then(|s| s.clone()) else {
            return;
        };
        let mut blocks: Vec<Value> = images
            .iter()
            .map(|(mime, data)| json!({ "type": "image", "mimeType": mime, "data": data }))
            .collect();
        if !text.is_empty() || blocks.is_empty() {
            blocks.push(json!({ "type": "text", "text": text }));
        }
        self.send(json!({
            "jsonrpc": "2.0",
            "id": self.take_id_for("_session/steering"),
            "method": "_session/steering",
            "params": { "sessionId": sid, "prompt": blocks }
        }));
    }

    /// Interrupt the turn in flight (ACP `session/cancel`, a notification — the
    /// adapter answers by ending the turn, which arrives as `TurnEnd`). No-op
    /// when no session exists yet.
    /// Stop the adapter. A session that exists only to answer one question (a
    /// reviewer) has no reason to keep a Node process alive afterwards.
    pub fn shutdown(&self) {
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    pub fn cancel(&self) {
        let Some(sid) = self.session.lock().ok().and_then(|s| s.clone()) else {
            return;
        };
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": sid }
        }));
    }

    /// Start a fresh session, discarding the current one.
    pub fn new_session(&self, root: &Path) {
        self.ready.store(false, Ordering::Relaxed);
        if let Ok(mut sid) = self.session.lock() {
            *sid = None;
        }
        self.send(json!({
            "jsonrpc": "2.0",
            "id": self.take_id_for("session/new"),
            "method": "session/new",
            "params": { "cwd": root.to_string_lossy(), "mcpServers": [] }
        }));
    }

    /// Ask for this project's sessions. The answer arrives as `Sessions`.
    pub fn list_sessions(&self, root: &Path) {
        let id = self.take_id_for("session/list");
        if let Ok(mut l) = self.list_id.lock() {
            *l = Some(id);
        }
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/list",
            "params": { "cwd": root.to_string_lossy() }
        }));
    }

    /// Run this session on another model. The adapter takes a model id, and
    /// also the family aliases (`opus`, `sonnet`, `haiku`); it answers with the
    /// session's config options, which come back as `Models`.
    ///
    /// It is the session that changes, not the message: the next turn and
    /// every turn after it run on what was picked here.
    pub fn set_model(&self, model: &str) {
        let Some(sid) = self.session.lock().ok().and_then(|s| s.clone()) else {
            return;
        };
        self.send(json!({
            "jsonrpc": "2.0",
            "id": self.take_id_for("session/set_config_option"),
            "method": "session/set_config_option",
            "params": { "sessionId": sid, "configId": "model", "value": model }
        }));
    }

    /// Resume `session_id`: the adapter replays its history as `User`/`Text`
    /// events, then the session accepts new prompts as usual.
    pub fn load_session(&self, root: &Path, session_id: &str) {
        self.ready.store(false, Ordering::Relaxed);
        self.send(json!({
            "jsonrpc": "2.0",
            "id": self.take_id_for("session/load"),
            "method": "session/load",
            "params": {
                "sessionId": session_id,
                "cwd": root.to_string_lossy(),
                "mcpServers": []
            }
        }));
    }

    fn send_prompt_with(&self, sid: &str, text: &str, images: &[(String, String)]) {
        // images first: the question usually refers to what's in them
        let mut blocks: Vec<Value> = images
            .iter()
            .map(|(mime, data)| json!({ "type": "image", "mimeType": mime, "data": data }))
            .collect();
        if !text.is_empty() || blocks.is_empty() {
            blocks.push(json!({ "type": "text", "text": text }));
        }
        self.send(json!({
            "jsonrpc": "2.0",
            "id": self.take_id_for("session/prompt"),
            "method": "session/prompt",
            "params": { "sessionId": sid, "prompt": blocks }
        }));
    }

    fn read_loop(&self, stdout: std::process::ChildStdout, root: PathBuf) {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let has_method = msg.get("method").and_then(|m| m.as_str()).is_some();
            let has_id = msg.get("id").is_some();

            if has_method {
                // Request-from-agent (has id) or notification (no id).
                self.on_incoming(&msg, &root);
            } else if has_id {
                // Response to one of our requests.
                self.on_response(&msg);
            }
        }
        // stdout closed → the adapter exited.
        self.ready.store(false, Ordering::Relaxed);
        let why = self
            .stderr_tail
            .lock()
            .ok()
            .map(|t| {
                t.iter()
                    .rev()
                    .take(3)
                    .rev()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" / ")
            })
            .filter(|s| !s.is_empty());
        self.push(AcpEvent::Error(match why {
            Some(w) => format!("agent process exited: {w}"),
            None => "agent process exited".into(),
        }));
    }

    /// Handle an agent→client request or a `session/update` notification.
    fn on_incoming(&self, msg: &Value, root: &Path) {
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
        match method {
            "session/update" => {
                if let Some(update) = msg.get("params").and_then(|p| p.get("update")) {
                    self.on_update(update);
                }
            }
            "fs/read_text_file" => {
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let p = msg
                    .get("params")
                    .and_then(|p| p.get("path"))
                    .and_then(|s| s.as_str());
                match p.map(|p| read_text_slice(p, msg.get("params"))) {
                    Some(Ok(content)) => self.reply(id, json!({ "content": content })),
                    _ => self.reply_err(id, "read failed"),
                }
            }
            "fs/write_text_file" => {
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let params = msg.get("params");
                let path = params.and_then(|p| p.get("path")).and_then(|s| s.as_str());
                let content = params
                    .and_then(|p| p.get("content"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("");
                match path.map(|p| write_text(p, content)) {
                    Some(Ok(())) => self.reply(id, Value::Null),
                    _ => self.reply_err(id, "write failed"),
                }
            }
            "session/request_permission" => {
                // Auto-approve: pick an "allow" option (fall back to the first).
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let opts = msg
                    .get("params")
                    .and_then(|p| p.get("options"))
                    .and_then(|o| o.as_array())
                    .cloned()
                    .unwrap_or_default();
                let pick = opts
                    .iter()
                    .find(|o| {
                        o.get("kind")
                            .and_then(|k| k.as_str())
                            .map(|k| k.starts_with("allow"))
                            == Some(true)
                    })
                    .or_else(|| opts.first())
                    .and_then(|o| o.get("optionId").cloned());
                match pick {
                    Some(option_id) => self.reply(
                        id,
                        json!({ "outcome": { "outcome": "selected", "optionId": option_id } }),
                    ),
                    None => self.reply(id, json!({ "outcome": { "outcome": "cancelled" } })),
                }
            }
            _ => {
                // Unknown agent→client request: answer with an empty result so it
                // doesn't block. (Notifications have no id and need no reply.)
                if let Some(id) = msg.get("id") {
                    if !id.is_null() {
                        let _ = root; // kept for future capability handlers
                        self.reply(id.clone(), json!({}));
                    }
                }
            }
        }
    }

    /// Map a `session/update` payload onto `AcpEvent`s.
    fn on_update(&self, update: &Value) {
        let kind = update
            .get("sessionUpdate")
            .and_then(|s| s.as_str())
            .unwrap_or("");
        // a subagent's own words are its working notes; what it found comes
        // back as its call's result, which its card shows
        if matches!(kind, "agent_message_chunk" | "agent_thought_chunk") && from_subagent(update) {
            return;
        }
        match kind {
            "agent_message_chunk" => {
                if let Some(t) = update.get("content").and_then(text_of) {
                    if !t.is_empty() {
                        self.push(AcpEvent::Text(t));
                    }
                }
            }
            "agent_thought_chunk" => {
                if let Some(t) = update.get("content").and_then(text_of) {
                    if !t.is_empty() {
                        self.push(AcpEvent::Thought(t));
                    }
                }
            }
            "tool_call" => {
                let id = update
                    .get("toolCallId")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string();
                let title = update
                    .get("title")
                    .and_then(|s| s.as_str())
                    .unwrap_or("tool")
                    .to_string();
                let status = update
                    .get("status")
                    .and_then(|s| s.as_str())
                    .unwrap_or("pending")
                    .to_string();
                let detail = tool_text(update).unwrap_or_default();
                self.push(AcpEvent::Tool {
                    id,
                    title,
                    status,
                    detail,
                    sub: sub_of(update),
                });
            }
            "user_message_chunk" => {
                if let Some(t) = update
                    .get("content")
                    .and_then(|c| c.get("text"))
                    .and_then(|t| t.as_str())
                {
                    self.push(AcpEvent::User(t.to_string()));
                }
            }
            "usage_update" => {
                let get = |k: &str| update.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
                self.push(AcpEvent::Usage {
                    used: get("used"),
                    size: get("size"),
                });
            }
            "session_info_update" => {
                if let Some(t) = update.get("title").and_then(|t| t.as_str()) {
                    self.push(AcpEvent::Title(t.to_string()));
                }
            }
            "tool_call_update" => {
                let id = update
                    .get("toolCallId")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string();
                // a refining update carries the real title (Bash's `title` is
                // its command, but the first notification goes out before the
                // input has finished streaming), and the closing one carries the
                // result the model saw
                self.push(AcpEvent::ToolUpdate {
                    id,
                    title: update
                        .get("title")
                        .and_then(|s| s.as_str())
                        .filter(|t| !t.is_empty())
                        .map(|t| t.to_string()),
                    status: update
                        .get("status")
                        .and_then(|s| s.as_str())
                        .map(|s| s.to_string()),
                    detail: tool_text(update),
                    sub: sub_of(update),
                });
            }
            // available_commands_update / plan / others: ignored for now.
            _ => {}
        }
    }

    /// Handle a response to a request we sent. Handshake responses carry a
    /// `sessionId`; the end of a prompt turn carries a `stopReason`.
    fn on_response(&self, msg: &Value) {
        if let Some(err) = msg.get("error") {
            let m = err
                .get("message")
                .and_then(|s| s.as_str())
                .unwrap_or("agent error");
            let what = msg
                .get("id")
                .and_then(|i| i.as_i64())
                .and_then(|id| self.asked.lock().ok().and_then(|a| a.get(&id).copied()));
            // JSON-RPC puts *what* was invalid in `data`; the message alone is
            // the category, which on its own says nothing worth acting on
            let why = err.get("data").map(|d| match d.as_str() {
                Some(t) => t.to_string(),
                None => d.to_string(),
            });
            let mut text = match what {
                Some(w) => format!("{m} ({w})"),
                None => m.to_string(),
            };
            if let Some(w) = why.filter(|w| !w.is_empty() && w != "null") {
                text.push_str(": ");
                text.push_str(&w);
            }
            self.push(AcpEvent::Error(text));
            return;
        }
        let Some(result) = msg.get("result") else {
            return;
        };
        // the handshake's answer carries what the adapter can do beyond the
        // protocol proper; steering is the one TIDE asks for
        if result
            .get("_meta")
            .and_then(|m| m.get("steering"))
            .and_then(|s| s.get("supported"))
            .and_then(|b| b.as_bool())
            .unwrap_or(false)
        {
            self.steering.store(true, Ordering::Relaxed);
        }
        // session/list answer (matched by the id we recorded when asking)
        let is_list = msg
            .get("id")
            .and_then(|i| i.as_i64())
            .zip(self.list_id.lock().ok().and_then(|l| *l))
            .map(|(a, b)| a == b)
            .unwrap_or(false);
        if is_list {
            let sessions = result
                .get("sessions")
                .and_then(|s| s.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|s| {
                            let id = s.get("sessionId")?.as_str()?.to_string();
                            let title = s
                                .get("title")
                                .and_then(|t| t.as_str())
                                .unwrap_or("(untitled)")
                                .to_string();
                            Some((id, title))
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            self.push(AcpEvent::Sessions(sessions));
            return;
        }
        if let Some((list, current)) = model_config(result) {
            self.push(AcpEvent::Models { list, current });
        }
        if let Some(sid) = result.get("sessionId").and_then(|s| s.as_str()) {
            *self.session.lock().unwrap() = Some(sid.to_string());
            self.ready.store(true, Ordering::Relaxed);
            // flush any prompts the user sent before the session was ready
            let pending = self
                .queued
                .lock()
                .map(|mut q| std::mem::take(&mut *q))
                .unwrap_or_default();
            for (text, images) in pending {
                self.send_prompt_with(sid, &text, &images);
            }
            self.push(AcpEvent::Ready);
        } else if result.get("stopReason").is_some() {
            self.push(AcpEvent::TurnEnd);
        }
    }

    fn reply(&self, id: Value, result: Value) {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    fn reply_err(&self, id: Value, message: &str) {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32603, "message": message }
        }));
    }
}

/// Pull plain text out of a content block (`{type:"text", text:"…"}`).
/// The text of a tool call's `content` blocks: before it runs that's what the
/// adapter can say about it (a Bash command's description, a task's prompt);
/// after it ran it's the output the model saw. `diff` and `terminal` blocks
/// carry no text and drop out.
fn tool_text(update: &Value) -> Option<String> {
    let mut out = String::new();
    for b in update.get("content")?.as_array()? {
        if let Some(t) = b.get("content").and_then(text_of) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&t);
        }
    }
    (!out.trim().is_empty()).then_some(out)
}

fn text_of(content: &Value) -> Option<String> {
    content
        .get("text")
        .and_then(|t| t.as_str())
        .map(|s| s.to_string())
}

/// Read a file for `fs/read_text_file`, honoring optional 1-based `line` +
/// `limit` (line count) params.
fn read_text_slice(path: &str, params: Option<&Value>) -> std::io::Result<String> {
    let text = std::fs::read_to_string(path)?;
    let start = params.and_then(|p| p.get("line")).and_then(|l| l.as_u64());
    let limit = params.and_then(|p| p.get("limit")).and_then(|l| l.as_u64());
    if start.is_none() && limit.is_none() {
        return Ok(text);
    }
    let start = start.unwrap_or(1).saturating_sub(1) as usize;
    let lines: Vec<&str> = text.lines().collect();
    let end = match limit {
        Some(n) => (start + n as usize).min(lines.len()),
        None => lines.len(),
    };
    let slice = lines.get(start..end).unwrap_or(&[]).join("\n");
    Ok(slice)
}

/// Write a file for `fs/write_text_file`, creating parent dirs as needed.
fn write_text(path: &str, content: &str) -> std::io::Result<()> {
    if let Some(dir) = PathBuf::from(path).parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, content)
}

#[cfg(test)]
mod tests {
    use super::{
        adapter_dir, adapter_entry, base64, base64_decode, model_config, ADAPTER, ADAPTER_VERSION,
    };
    use std::path::Path;

    /// The install lives under the pinned version, and the file node runs lives
    /// under that. A bump that reused one directory would find the old version's
    /// `node_modules` already in place and run it, which is the whole bug the
    /// pin exists to prevent.
    #[test]
    fn the_adapter_is_installed_per_version() {
        let dir = adapter_dir().expect("HOME");
        assert_eq!(
            dir.file_name().and_then(|n| n.to_str()),
            Some(ADAPTER_VERSION)
        );
        assert!(
            dir.ends_with(Path::new(".config/tide/agent").join(ADAPTER_VERSION)),
            "{}",
            dir.display()
        );
        let entry = adapter_entry(Path::new("/x"));
        assert_eq!(
            entry,
            Path::new("/x/node_modules")
                .join(ADAPTER)
                .join("dist/index.js")
        );
    }

    /// The session's answer carries what it can run on. Flat rows and rows
    /// grouped a level deep both read as a list of models.
    #[test]
    fn the_models_come_out_of_the_session_config() {
        let flat = serde_json::json!({
            "sessionId": "s1",
            "configOptions": [
                { "id": "mode", "currentValue": "default", "options": [] },
                {
                    "id": "model",
                    "currentValue": "claude-opus-5",
                    "options": [
                        { "value": "default", "name": "Default" },
                        { "value": "claude-opus-5", "name": "Opus 5" },
                        { "value": "claude-sonnet-5", "name": "Sonnet 5" }
                    ]
                }
            ]
        });
        let (list, current) = model_config(&flat).expect("a model option");
        assert_eq!(current, "claude-opus-5");
        assert_eq!(
            list,
            vec![
                ("default".to_string(), "Default".to_string()),
                ("claude-opus-5".to_string(), "Opus 5".to_string()),
                ("claude-sonnet-5".to_string(), "Sonnet 5".to_string()),
            ]
        );

        // grouped by provider: the group is not a model, its rows are
        let grouped = serde_json::json!({
            "configOptions": [{
                "id": "model",
                "currentValue": "haiku",
                "options": [
                    { "name": "Anthropic", "options": [
                        { "value": "haiku", "name": "Haiku 5" },
                        { "value": "opus", "name": "Opus 5" }
                    ]}
                ]
            }]
        });
        let (list, current) = model_config(&grouped).expect("a model option");
        assert_eq!(current, "haiku");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].0, "haiku");

        // an answer with no model option, and one whose list is empty
        assert!(model_config(&serde_json::json!({ "sessionId": "s1" })).is_none());
        let empty = serde_json::json!({
            "configOptions": [{ "id": "model", "currentValue": "x", "options": [] }]
        });
        assert!(model_config(&empty).is_none());
    }

    /// Decoding undoes encoding for every length, including the two that pad.
    #[test]
    fn base64_round_trips() {
        for n in 0..40usize {
            let bytes: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            let text = base64(&bytes);
            assert_eq!(base64_decode(&text).as_deref(), Some(&bytes[..]), "n={n}");
        }
        // what a browser's FileReader hands over, prefix and newlines included
        assert_eq!(
            base64_decode("data:image/png;base64,aGk=").as_deref(),
            Some(&b"hi"[..])
        );
        assert_eq!(base64_decode("aG\nkh\n").as_deref(), Some(&b"hi!"[..]));
        // URL-safe alphabet, and plain nonsense
        assert_eq!(base64_decode("-_8=").as_deref(), Some(&[0xfb, 0xff][..]));
        assert!(base64_decode("not base64!").is_none());
    }

    #[test]
    fn base64_matches_the_reference_encoding() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        // bytes above 0x7f must not sign-extend
        assert_eq!(base64(&[0xff, 0xfe, 0xfd]), "//79");
    }
}

#[cfg(test)]
mod sub_tests {
    use super::*;

    #[test]
    fn a_subagent_call_and_its_steps_are_told_apart() {
        let start = json!({
            "toolCallId": "t1",
            "_meta": {"claudeCode": {"toolName": "Agent"}},
            "rawInput": {"description": "Fix build", "model": "sonnet", "subagent_type": "general-purpose"}
        });
        let s = sub_of(&start);
        assert!(s.agent);
        assert_eq!(s.model.as_deref(), Some("sonnet"));
        assert_eq!(s.parent, None);
        let step = json!({
            "toolCallId": "t2",
            "_meta": {"claudeCode": {"toolName": "Bash", "parentToolUseId": "t1"}},
            "rawInput": {"command": "cargo build", "model": "not a subagent's"}
        });
        let s = sub_of(&step);
        assert!(!s.agent);
        assert_eq!(s.parent.as_deref(), Some("t1"));
        assert_eq!(s.model, None);
        assert!(from_subagent(&step));
        assert_eq!(sub_of(&json!({"toolCallId": "t3"})), Sub::default());
        let launched = json!({
            "toolCallId": "t1",
            "content": [{"type": "content", "content": {"type": "text", "text":
                "Async agent launched successfully. (internal)\nagentId: a9 (internal)\n\
                 The agent is working in the background.\noutput_file: /tmp/x/tasks/a9.output\n\
                 Do NOT Read or tail this file"}}]
        });
        let s = sub_of(&launched);
        assert!(s.agent);
        assert_eq!(s.bg.as_deref(), Some("/tmp/x/tasks/a9.output"));
    }

    #[test]
    fn an_update_keeps_what_it_does_not_resend() {
        let mut s = Sub {
            agent: true,
            model: Some("haiku".into()),
            ..Default::default()
        };
        s.merge(&Sub::default());
        assert!(s.agent);
        assert_eq!(s.model.as_deref(), Some("haiku"));
    }

    #[test]
    fn a_background_command_is_seen_with_its_output_file() {
        let u = json!({
            "rawInput": {"command": "./poll.sh", "run_in_background": true},
            "content": [{"type": "content", "content": {"type": "text", "text":
                "Command running in background with ID: b1. Output is being written to: /tmp/t/tasks/b1.output"}}]
        });
        let s = sub_of(&u);
        assert!(s.bg_cmd);
        assert_eq!(s.bg_out.as_deref(), Some("/tmp/t/tasks/b1.output"));
        assert_eq!(
            background_out("It was moved to the background. Output is being written to: /x/y.output. You will be told."),
            Some("/x/y.output".to_string())
        );
        assert!(!sub_of(&json!({"rawInput": {"command": "ls"}})).bg_cmd);
    }
}
