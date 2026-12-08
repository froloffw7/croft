//! Navigator conversation memory across `croft pair` runs.
//!
//! * local provider: the last few messages are saved to the state directory
//!   after every successful turn and reloaded when the seat starts.
//! * claude provider: a stable session id per (workspace, seat) is handed to
//!   the CLI as `--session-id` the first time and `--resume` afterwards.
//!
//! `CROFT_PAIR_HISTORY=off` disables it, `=fresh` discards what was saved and
//! starts over. A history problem never blocks a turn: every error is
//! swallowed and the conversation simply starts empty.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Messages kept for a local model: 3 exchanges. Every ask embeds a buffer,
/// so older turns are both large and stale; a few are enough for "and the
/// second one?" follow-ups without eating a small model's context.
pub(crate) const KEEP_MESSAGES: usize = 6;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    On,
    Off,
    Fresh,
}

pub(crate) fn mode() -> Mode {
    match std::env::var("CROFT_PAIR_HISTORY").as_deref() {
        Ok("off") => Mode::Off,
        Ok("fresh") => Mode::Fresh,
        _ => Mode::On,
    }
}

fn key(workspace: &Path, name: &str) -> String {
    let mut h = Sha256::new();
    h.update(workspace.to_string_lossy().as_bytes());
    h.update([0]);
    h.update(name.as_bytes());
    h.finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn dir_in(state: &Path) -> PathBuf {
    state.join("pair")
}

/// The conversation a local seat resumes. The server is part of the key: a
/// switch from a loopback model to a hosted one starts empty, and the hosted
/// server never receives what the local one was sent (buffer contents
/// included). The same server resumes.
pub(crate) fn local_path(workspace: &Path, name: &str, base_url: &str) -> PathBuf {
    let server = base_url.trim_end_matches('/');
    dir_in(&crate::paths::state_dir()).join(format!(
        "{}.messages.json",
        key(workspace, &format!("{name}@{server}"))
    ))
}

fn session_path(workspace: &Path, name: &str) -> PathBuf {
    dir_in(&crate::paths::state_dir()).join(format!("{}.session", key(workspace, name)))
}

/// Start the seat's conversation over: delete the saved local conversation
/// (when the seat talks to `base_url`) and the claude CLI's session id.
pub(crate) fn forget_conversation(workspace: &Path, name: &str, base_url: Option<&str>) {
    if let Some(url) = base_url {
        let _ = std::fs::remove_file(local_path(workspace, name, url));
    }
    let _ = std::fs::remove_file(session_path(workspace, name));
}

/// Keep the last `KEEP_MESSAGES`, starting on a user message (an API refuses
/// a conversation that opens with the assistant).
pub(crate) fn trim(mut msgs: Vec<Value>) -> Vec<Value> {
    if msgs.len() > KEEP_MESSAGES {
        msgs.drain(..msgs.len() - KEEP_MESSAGES);
    }
    while msgs
        .first()
        .is_some_and(|m| m.get("role").and_then(Value::as_str) != Some("user"))
    {
        msgs.remove(0);
    }
    msgs
}

/// Replace the buffer copy inside every EARLIER user message with a one-line
/// stub, provided the newest message carries a fresh one. A turn re-sends the
/// whole file, so the saved exchanges otherwise hold up to three stale copies:
/// wasted context (small local models run out first) and old row numbers the
/// model may quote against the current text. The task, the answer and any
/// selection stay; only the superseded `--- CURRENT BUFFER ... END BUFFER ---`
/// block goes.
pub(crate) fn stub_superseded_buffers(msgs: &mut [Value]) {
    const OPEN: &str = "--- CURRENT BUFFER (";
    const CLOSE: &str = "--- END BUFFER ---";
    let Some((last, earlier)) = msgs.split_last_mut() else {
        return;
    };
    if !last
        .get("content")
        .and_then(Value::as_str)
        .is_some_and(|c| c.contains(OPEN))
    {
        return;
    }
    for m in earlier {
        if m.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(text) = m.get("content").and_then(Value::as_str) else {
            continue;
        };
        let (Some(start), Some(end)) = (text.find(OPEN), text.find(CLOSE)) else {
            continue;
        };
        if end < start {
            continue;
        }
        let file = text[start + OPEN.len()..]
            .split([',', ')'])
            .next()
            .unwrap_or("the file")
            .to_string();
        let stubbed = format!(
            "{}[buffer of {file} omitted: superseded by the current one in the latest message]{}",
            &text[..start],
            &text[end + CLOSE.len()..]
        );
        m["content"] = Value::String(stubbed);
    }
}

/// Marks a message on the turn queue as "forget this exchange" instead of a
/// user turn (the NULs cannot start a real prompt).
pub(crate) const FORGET_PREFIX: &str = "\u{0}forget\u{0}";

/// Drop from the conversation every answer whose text sits in `note_body`
/// (a comment box's running text), with the user turn that prompted it.
/// Returns how many messages went. Replies appended to the box (`you: ..`)
/// are covered through their answers: each answer takes its own prompt along.
pub(crate) fn forget_exchange(msgs: &mut Vec<Value>, note_body: &str) -> usize {
    let before = msgs.len();
    let mut i = 0;
    while i < msgs.len() {
        let is_answer = msgs[i].get("role").and_then(Value::as_str) == Some("assistant")
            && msgs[i]
                .get("content")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|t| !t.is_empty() && note_body.contains(t));
        if is_answer {
            msgs.remove(i);
            if i > 0 && msgs[i - 1].get("role").and_then(Value::as_str) == Some("user") {
                msgs.remove(i - 1);
                i -= 1;
            }
        } else {
            i += 1;
        }
    }
    before - msgs.len()
}

pub(crate) fn load_local(path: &Path) -> Vec<Value> {
    match mode() {
        Mode::Off => return Vec::new(),
        Mode::Fresh => {
            let _ = std::fs::remove_file(path);
            return Vec::new();
        }
        Mode::On => {}
    }
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok())
        .map(trim)
        .unwrap_or_default()
}

pub(crate) fn save_local(path: &Path, msgs: &[Value]) {
    if mode() == Mode::Off {
        return;
    }
    let kept = trim(msgs.to_vec());
    if let Some(parent) = path.parent() {
        private_dir(parent);
    }
    if let Ok(text) = serde_json::to_string(&kept) {
        // Write-then-rename so a crash never leaves half a file. The temp
        // name is unique per writer, so two workers never share one.
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp = path.with_extension(format!(
            "{}-{}.tmp",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        if write_private(&tmp, text.as_bytes()).is_ok() {
            if std::fs::rename(&tmp, path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// Create `dir` readable by this account only: a transcript holds whole
/// buffers, so it must not depend on the umask.
fn private_dir(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let _ = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir);
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = std::fs::create_dir_all(dir);
}

/// Write a new file readable by this account only.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)?.write_all(bytes)
}

/// A fresh random-looking UUID (v4 layout) without a uuid dependency.
fn new_uuid() -> String {
    let mut h = Sha256::new();
    h.update(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
            .to_le_bytes(),
    );
    h.update(std::process::id().to_le_bytes());
    let mut b: [u8; 16] = h.finalize()[..16].try_into().unwrap();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// True when the claude CLI already has a transcript for `id` under any
/// project directory of its config dir.
fn claude_knows(config: &Path, id: &str) -> Known {
    match std::fs::read_dir(config.join("projects")) {
        Ok(rd) => {
            if rd
                .flatten()
                .any(|e| e.path().join(format!("{id}.jsonl")).is_file())
            {
                Known::Yes
            } else {
                Known::No
            }
        }
        // No projects folder: the CLI has no transcripts at all.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Known::No,
        // Unreadable right now: do not conclude the transcript is gone.
        Err(_) => Known::Unknown,
    }
}

/// Whether the claude CLI has a transcript: a failed lookup is not "no".
#[derive(Debug, PartialEq, Eq)]
enum Known {
    Yes,
    No,
    Unknown,
}

fn claude_config_dir() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(".claude")
        })
}

/// The claude CLI flags for this seat: `--session-id <id>` for a brand-new
/// conversation, `--resume <id>` when the CLI still has it. Empty when
/// history is off.
pub(crate) fn claude_args(workspace: &Path, name: &str) -> Vec<String> {
    if cfg!(test) {
        // Unit tests build commands for throwaway workspaces; keep them out
        // of the real state directory.
        return Vec::new();
    }
    claude_args_in(&session_path(workspace, name), &claude_config_dir(), mode())
}

pub(crate) fn claude_args_in(path: &Path, config: &Path, mode: Mode) -> Vec<String> {
    if mode == Mode::Off {
        return Vec::new();
    }
    let saved = std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let known = match (&mode, &saved) {
        (Mode::On, Some(id)) => claude_knows(config, id),
        _ => Known::No,
    };
    if known == Known::Yes
        && let Some(id) = &saved
    {
        return vec!["--resume".into(), id.clone()];
    }
    let id = new_uuid();
    if known == Known::Unknown {
        // The lookup failed: start an empty conversation for this run but
        // keep the saved id, so the real one resumes when the config dir
        // is readable again.
        return vec!["--session-id".into(), id];
    }
    if let Some(parent) = path.parent() {
        private_dir(parent);
    }
    let _ = std::fs::write(path, &id);
    vec!["--session-id".into(), id]
}
