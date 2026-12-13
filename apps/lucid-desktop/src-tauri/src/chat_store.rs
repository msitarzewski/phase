// SPDX-License-Identifier: AGPL-3.0-or-later

//! Opt-in local-only searchable chat history store for LUCID Desktop.
//!
//! Privacy invariants:
//! - Disabled by default (`save_chat_history = false`); chats stay in memory
//!   until the user explicitly opts in.
//! - Hard-blocked in Tor / TailsOS mode (`LUCID_TOR_SOCKS5` set): never reads
//!   or writes chat history to disk.
//! - Strictly local to this device inside `<state_dir>/chat-history/` with
//!   `0700` directory and `0600` file permissions; never synced over P2P.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tauri::{State, WebviewWindow};
use uuid::Uuid;

use super::{
    configured_tor_socks5_proxy, ensure_private_dir, require_main_window, save_prefs,
    write_private_file, AppController,
};

const HISTORY_DIR_NAME: &str = "chat-history";
const FOLDERS_FILE_NAME: &str = "folders.json";
const MAX_THREADS: usize = 500;
const MAX_FOLDERS: usize = 50;
const MAX_FOLDER_NAME_CHARS: usize = 48;
const MAX_THREAD_BYTES: usize = 4 * 1024 * 1024;
const MAX_TITLE_CHARS: usize = 120;
/// Audio and PDF attachment metadata per message. The bytes are never stored.
const MAX_MESSAGE_ATTACHMENTS: usize = 8;
const MAX_ATTACHMENT_NAME_CHARS: usize = 64;
/// The `phase-protocol` capability input cap (`capabilities.rs`).
const MAX_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatHistoryConfig {
    pub enabled: bool,
    pub tor_locked: bool,
    pub thread_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredChatEvidence {
    #[serde(default)]
    pub routed_via: Option<String>,
    #[serde(default)]
    pub receipt_verified: Option<bool>,
    #[serde(default)]
    pub trust_label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredToolCallRecord {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub output: Option<String>,
}

/// A special transcript entry. The only kind is `compaction`: its `content`
/// is a model-written summary that stands in for every earlier message when
/// the chat is next sent to a model. Earlier messages stay stored and visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoredMessageKind {
    Compaction,
}

/// Unknown kinds (from a newer or edited file) load as ordinary messages
/// instead of making the whole thread unreadable.
fn deserialize_message_kind<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<StoredMessageKind>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| serde_json::from_value(value).ok()))
}

/// A missing or malformed flag reads as `false`.
fn deserialize_lenient_bool<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<bool, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| value.as_bool()).unwrap_or(false))
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// An audio or PDF file attached to a user message, as Desktop Chat shows it
/// after a reload: ref, display name, type and size. Never the file's bytes,
/// which stay in memory for the session only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredAttachment {
    #[serde(rename = "ref")]
    pub reference: String,
    pub name: String,
    pub mime: String,
    pub byte_len: u64,
}

impl StoredAttachment {
    /// `audio-N` for WAV, `pdf-N` for PDF; a bounded single-line name.
    fn is_valid(&self) -> bool {
        let kind = match self.mime.as_str() {
            "audio/wav" | "audio/x-wav" => "audio",
            "application/pdf" => "pdf",
            _ => return false,
        };
        let ref_ok = self
            .reference
            .strip_prefix(kind)
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|n| {
                (1..=4).contains(&n.len())
                    && !n.starts_with('0')
                    && n.bytes().all(|b| b.is_ascii_digit())
            });
        let name_chars = self.name.chars().count();
        ref_ok
            && (1..=MAX_ATTACHMENT_NAME_CHARS).contains(&name_chars)
            && !self
                .name
                .chars()
                .any(|ch| ch.is_control() || is_format_char(ch))
            && (1..=MAX_ATTACHMENT_BYTES).contains(&self.byte_len)
    }
}

/// Bidi overrides, zero-width and other invisible format characters.
fn is_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{00ad}'
            | '\u{061c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
    )
}

/// Invalid or excess entries (from a newer or edited file, or a buggy
/// client) are dropped instead of making the whole thread unreadable.
fn deserialize_attachments<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<StoredAttachment>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(serde_json::Value::Array(items)) = value else {
        return Ok(Vec::new());
    };
    Ok(items
        .into_iter()
        .filter_map(|item| serde_json::from_value::<StoredAttachment>(item).ok())
        .filter(StoredAttachment::is_valid)
        .take(MAX_MESSAGE_ATTACHMENTS)
        .collect())
}

/// Most MCP resources and prompts one message carries (`mcpContext.ts`).
const MAX_MESSAGE_MCP_CONTEXT: usize = 4;
const MAX_MCP_CONTEXT_SERVER_NAME_CHARS: usize = 64;
const MAX_MCP_CONTEXT_LABEL_CHARS: usize = 200;
const MAX_MCP_CONTEXT_REF_BYTES: usize = 2_048;
const MAX_MCP_CONTEXT_BYTES: u64 = 64 * 1024;

/// An MCP resource or prompt attached to a user message, as Desktop Chat
/// shows it after a reload: kind, server, label, URI or prompt name and size.
/// Never its text, which stays in memory for the session only. Its presence
/// keeps the chat off the Public Pool after a reload too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredMcpContextRef {
    pub kind: String,
    pub server_name: String,
    pub label: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub byte_len: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

impl StoredMcpContextRef {
    fn is_valid(&self) -> bool {
        let visible_line = |text: &str, max_chars: usize| {
            (1..=max_chars).contains(&text.chars().count())
                && !text.chars().any(|ch| ch.is_control() || is_format_char(ch))
        };
        matches!(self.kind.as_str(), "resource" | "prompt")
            && visible_line(&self.server_name, MAX_MCP_CONTEXT_SERVER_NAME_CHARS)
            && visible_line(&self.label, MAX_MCP_CONTEXT_LABEL_CHARS)
            && self.reference.len() <= MAX_MCP_CONTEXT_REF_BYTES
            && visible_line(&self.reference, MAX_MCP_CONTEXT_REF_BYTES)
            && self.byte_len <= MAX_MCP_CONTEXT_BYTES
    }
}

/// A present but malformed field must still mark a legacy thread as private.
/// Preserve that distinction from a missing field until the thread is loaded.
fn deserialize_mcp_context<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Vec<StoredMcpContextRef>>, D::Error> {
    let serde_json::Value::Array(items) = serde_json::Value::deserialize(deserializer)? else {
        return Ok(Some(Vec::new()));
    };
    if items.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        items
            .into_iter()
            .filter_map(|item| serde_json::from_value::<StoredMcpContextRef>(item).ok())
            .filter(StoredMcpContextRef::is_valid)
            .take(MAX_MESSAGE_MCP_CONTEXT)
            .collect(),
    ))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredChatMessage {
    pub role: String,
    pub content: String,
    #[serde(default)]
    pub images: Vec<String>,
    /// Audio and PDF attachment metadata; never the files themselves.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_attachments"
    )]
    pub attachments: Vec<StoredAttachment>,
    /// MCP resource and prompt metadata; never their text.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_mcp_context"
    )]
    pub mcp_context: Option<Vec<StoredMcpContextRef>>,
    #[serde(default)]
    pub in_history: bool,
    #[serde(default)]
    pub evidence: Option<StoredChatEvidence>,
    #[serde(default)]
    pub shard_summary: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<StoredToolCallRecord>,
    /// Number of tools offered to the model on this turn (persisted so the
    /// provenance drawer can report `0 called (N offered)` after reload).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_offered: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commitment: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_message_kind"
    )]
    pub kind: Option<StoredMessageKind>,
    /// The reply stopped at the output token limit; Desktop Chat offers Continue.
    #[serde(
        default,
        skip_serializing_if = "is_false",
        deserialize_with = "deserialize_lenient_bool"
    )]
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredChatThread {
    pub id: String,
    pub title: String,
    pub model: String,
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(default)]
    pub pinned: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    /// Replies and summaries can quote MCP text long after the source is gone.
    #[serde(default, skip_serializing_if = "is_false")]
    pub mcp_private: bool,
    pub messages: Vec<StoredChatMessage>,
}

impl StoredChatThread {
    fn inherit_mcp_privacy(&mut self) {
        for message in &mut self.messages {
            if let Some(refs) = &message.mcp_context {
                self.mcp_private = true;
                if refs.is_empty() {
                    message.mcp_context = None;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatThreadSummary {
    pub id: String,
    pub title: String,
    pub model: String,
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(default)]
    pub pinned: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub message_count: usize,
    pub preview: String,
    pub match_snippet: Option<String>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn tor_locked() -> bool {
    configured_tor_socks5_proxy()
        .map(|proxy| proxy.is_some())
        .unwrap_or(true)
}

fn history_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(HISTORY_DIR_NAME)
}

fn thread_file_path(state_dir: &Path, id: &str) -> Result<PathBuf> {
    let parsed = Uuid::parse_str(id).context("Invalid chat thread ID.")?;
    Ok(history_dir(state_dir).join(format!("{parsed}.json")))
}

fn normalize_title(raw: &str, messages: &[StoredChatMessage]) -> String {
    let trimmed = raw.trim();
    let candidate = if !trimmed.is_empty() {
        trimmed
    } else {
        messages
            .iter()
            .find(|m| m.role == "user" && !m.content.trim().is_empty())
            .map(|m| m.content.trim())
            .unwrap_or("New Chat")
    };
    let single_line: String = candidate.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = single_line.chars().take(MAX_TITLE_CHARS).collect();
    if single_line.chars().count() > MAX_TITLE_CHARS {
        out.push('…');
    }
    if out.is_empty() {
        "New Chat".to_string()
    } else {
        out
    }
}

fn preview_text(messages: &[StoredChatMessage]) -> String {
    let source = messages
        .iter()
        .rev()
        .find(|m| !m.content.trim().is_empty())
        .map(|m| m.content.trim())
        .unwrap_or("");
    let compact: String = source.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = compact.chars().take(100).collect();
    if compact.chars().count() > 100 {
        out.push('…');
    }
    out
}

fn extract_snippet(haystack: &str, terms: &[String]) -> Option<String> {
    let lower = haystack.to_lowercase();
    let mut first_byte: Option<usize> = None;
    for term in terms {
        if let Some(pos) = lower.find(term) {
            first_byte = Some(first_byte.map_or(pos, |best| best.min(pos)));
        }
    }
    let byte_pos = first_byte?;
    // Convert matched byte offset in lowercased text safely via char count
    // so multibyte UTF-8 never splits mid-character.
    let char_pos = lower[..byte_pos].chars().count();
    let chars: Vec<char> = haystack.chars().collect();
    let start = char_pos.saturating_sub(32);
    let end = (char_pos + 76).min(chars.len());
    let slice: String = chars[start..end]
        .iter()
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let prefix = if start > 0 { "…" } else { "" };
    let suffix = if end < chars.len() { "…" } else { "" };
    Some(format!("{prefix}{slice}{suffix}"))
}

fn folders_file_path(state_dir: &Path) -> PathBuf {
    history_dir(state_dir).join(FOLDERS_FILE_NAME)
}

fn normalize_folder_name(raw: &str) -> Result<String> {
    let cleaned: String = raw
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed: String = cleaned.chars().take(MAX_FOLDER_NAME_CHARS).collect();
    if trimmed.is_empty() {
        bail!("Folder name cannot be empty.");
    }
    Ok(trimmed)
}

pub(crate) fn read_folders_in_dir(state_dir: &Path) -> Vec<String> {
    let mut folders: Vec<String> = fs::read(folders_file_path(state_dir))
        .ok()
        .and_then(|raw| serde_json::from_slice::<Vec<String>>(&raw).ok())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|f| normalize_folder_name(&f).ok())
        .collect();
    // Ensure any folder referenced by existing threads is also surfaced.
    for thread in read_all_threads(state_dir) {
        if let Some(folder) = thread.folder.as_deref() {
            if let Ok(clean) = normalize_folder_name(folder) {
                if !folders.iter().any(|f| f.eq_ignore_ascii_case(&clean)) {
                    folders.push(clean);
                }
            }
        }
    }
    folders.sort_by_key(|f| f.to_lowercase());
    folders.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    folders.truncate(MAX_FOLDERS);
    folders
}

fn write_folders_in_dir(state_dir: &Path, folders: &[String]) -> Result<()> {
    let dir = history_dir(state_dir);
    ensure_private_dir(&dir)?;
    let encoded = serde_json::to_vec_pretty(folders).context("serialize chat folders")?;
    write_private_file(&folders_file_path(state_dir), &encoded)
}

pub(crate) fn create_folder_in_dir(state_dir: &Path, raw_name: &str) -> Result<Vec<String>> {
    let name = normalize_folder_name(raw_name)?;
    let mut folders = read_folders_in_dir(state_dir);
    if !folders.iter().any(|f| f.eq_ignore_ascii_case(&name)) {
        if folders.len() >= MAX_FOLDERS {
            bail!("At most {MAX_FOLDERS} chat folders are supported.");
        }
        folders.push(name);
        folders.sort_by_key(|f| f.to_lowercase());
        write_folders_in_dir(state_dir, &folders)?;
    }
    Ok(folders)
}

pub(crate) fn rename_folder_in_dir(
    state_dir: &Path,
    old_raw: &str,
    new_raw: &str,
) -> Result<Vec<String>> {
    let old_name = normalize_folder_name(old_raw)?;
    let new_name = normalize_folder_name(new_raw)?;
    let mut folders = read_folders_in_dir(state_dir);
    folders.retain(|f| !f.eq_ignore_ascii_case(&old_name));
    if !folders.iter().any(|f| f.eq_ignore_ascii_case(&new_name)) {
        folders.push(new_name.clone());
    }
    folders.sort_by_key(|f| f.to_lowercase());
    write_folders_in_dir(state_dir, &folders)?;

    // Update all threads that belonged to `old_name`.
    for mut thread in read_all_threads(state_dir) {
        if thread
            .folder
            .as_deref()
            .is_some_and(|f| f.eq_ignore_ascii_case(&old_name))
        {
            thread.folder = Some(new_name.clone());
            let _ = save_thread_preserving_timestamps(state_dir, thread);
        }
    }
    Ok(folders)
}

pub(crate) fn delete_folder_in_dir(state_dir: &Path, raw_name: &str) -> Result<Vec<String>> {
    let name = normalize_folder_name(raw_name)?;
    let mut folders = read_folders_in_dir(state_dir);
    folders.retain(|f| !f.eq_ignore_ascii_case(&name));
    write_folders_in_dir(state_dir, &folders)?;

    // Unfile threads cleanly instead of deleting user conversations.
    for mut thread in read_all_threads(state_dir) {
        if thread
            .folder
            .as_deref()
            .is_some_and(|f| f.eq_ignore_ascii_case(&name))
        {
            thread.folder = None;
            let _ = save_thread_preserving_timestamps(state_dir, thread);
        }
    }
    Ok(folders)
}

/// Reads one thread file within the 4 MiB storage limit. A larger file is
/// refused before it is read, and `take` stops a file that grows meanwhile:
/// a load, rename or move never allocates for more than the limit.
fn read_thread_file(path: &Path) -> Result<StoredChatThread> {
    use std::io::Read as _;
    let file = fs::File::open(path).context("Chat thread not found.")?;
    let meta = file.metadata().context("Chat thread not found.")?;
    if !meta.is_file() {
        bail!("Chat thread not found.");
    }
    if meta.len() > MAX_THREAD_BYTES as u64 {
        bail!("Saved chat thread is larger than the 4 MiB local storage limit.");
    }
    let mut raw = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_THREAD_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .context("Saved chat thread could not be read.")?;
    if raw.len() > MAX_THREAD_BYTES {
        bail!("Saved chat thread is larger than the 4 MiB local storage limit.");
    }
    let mut thread: StoredChatThread =
        serde_json::from_slice(&raw).context("Saved chat thread could not be read.")?;
    thread.inherit_mcp_privacy();
    Ok(thread)
}

pub(crate) fn load_thread_from_dir(state_dir: &Path, thread_id: &str) -> Result<StoredChatThread> {
    read_thread_file(&thread_file_path(state_dir, thread_id)?)
}

pub(crate) fn rename_thread_in_dir(
    state_dir: &Path,
    thread_id: &str,
    title: &str,
) -> Result<ChatThreadSummary> {
    let mut thread = load_thread_from_dir(state_dir, thread_id)?;
    thread.title = normalize_title(title, &thread.messages);
    let saved = save_thread_to_dir(state_dir, thread)?;
    Ok(ChatThreadSummary {
        id: saved.id,
        title: saved.title,
        model: saved.model,
        folder: saved.folder,
        pinned: saved.pinned,
        created_at_ms: saved.created_at_ms,
        updated_at_ms: saved.updated_at_ms,
        message_count: saved.messages.len(),
        preview: preview_text(&saved.messages),
        match_snippet: None,
    })
}

pub(crate) fn move_thread_in_dir(
    state_dir: &Path,
    thread_id: &str,
    folder: Option<Option<String>>,
    pinned: Option<bool>,
) -> Result<ChatThreadSummary> {
    let mut thread = load_thread_from_dir(state_dir, thread_id)?;
    if let Some(next_folder) = folder {
        thread.folder = match next_folder {
            Some(name) if !name.trim().is_empty() => {
                let clean = normalize_folder_name(&name)?;
                let _ = create_folder_in_dir(state_dir, &clean);
                Some(clean)
            }
            _ => None,
        };
    }
    if let Some(next_pinned) = pinned {
        thread.pinned = next_pinned;
    }
    let saved = save_thread_preserving_timestamps(state_dir, thread)?;
    Ok(ChatThreadSummary {
        id: saved.id,
        title: saved.title,
        model: saved.model,
        folder: saved.folder,
        pinned: saved.pinned,
        created_at_ms: saved.created_at_ms,
        updated_at_ms: saved.updated_at_ms,
        message_count: saved.messages.len(),
        preview: preview_text(&saved.messages),
        match_snippet: None,
    })
}

fn read_all_threads(state_dir: &Path) -> Vec<StoredChatThread> {
    let dir = history_dir(state_dir);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut threads = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if path.file_name().and_then(|n| n.to_str()) == Some(FOLDERS_FILE_NAME) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_THREAD_BYTES as u64 {
            continue;
        }
        if let Ok(thread) = read_thread_file(&path) {
            threads.push(thread);
        }
    }
    threads.sort_by_key(|a| (!a.pinned, std::cmp::Reverse(a.updated_at_ms)));
    threads
}

pub(crate) fn save_thread_to_dir(
    state_dir: &Path,
    mut thread: StoredChatThread,
) -> Result<StoredChatThread> {
    let now = now_ms();
    if thread.created_at_ms == 0 {
        thread.created_at_ms = now;
    }
    thread.updated_at_ms = now;
    thread.title = normalize_title(&thread.title, &thread.messages);
    if let Some(folder) = thread.folder.as_deref() {
        thread.folder = normalize_folder_name(folder).ok();
    }

    save_thread_preserving_timestamps(state_dir, thread)
}

fn save_thread_preserving_timestamps(
    state_dir: &Path,
    mut thread: StoredChatThread,
) -> Result<StoredChatThread> {
    // Serialize the lock merge and replacement so a stale save or folder move
    // cannot race a private turn and clear the persisted lock.
    static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = WRITER
        .lock()
        .map_err(|_| anyhow::anyhow!("Chat history is unavailable."))?;
    let path = thread_file_path(state_dir, &thread.id)?;
    ensure_private_dir(&history_dir(state_dir))?;
    let exists = path.try_exists()?;
    thread.inherit_mcp_privacy();
    if exists && !thread.mcp_private {
        thread.mcp_private = read_thread_file(&path)?.mcp_private;
    }
    let encoded = serde_json::to_vec_pretty(&thread).context("serialize chat thread")?;
    if encoded.len() > MAX_THREAD_BYTES {
        bail!("Chat thread exceeds the 4 MiB local storage limit.");
    }

    // Enforce bounded thread count by pruning oldest if adding a new thread.
    if !exists {
        let existing = read_all_threads(state_dir);
        if existing.len() >= MAX_THREADS {
            for old in existing.iter().skip(MAX_THREADS - 1) {
                if let Ok(old_path) = thread_file_path(state_dir, &old.id) {
                    let _ = fs::remove_file(old_path);
                }
            }
        }
    }

    write_private_file(&path, &encoded)?;
    Ok(thread)
}

pub(crate) fn search_threads_in_dir(
    state_dir: &Path,
    query: Option<&str>,
) -> Vec<ChatThreadSummary> {
    let threads = read_all_threads(state_dir);
    let terms: Vec<String> = query
        .unwrap_or_default()
        .split_whitespace()
        .map(|t| t.to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();

    threads
        .into_iter()
        .filter_map(|thread| {
            let match_snippet = if terms.is_empty() {
                None
            } else {
                let mut corpus = format!(
                    "{} {} {}",
                    thread.title,
                    thread.model,
                    thread.folder.as_deref().unwrap_or("")
                );
                for msg in &thread.messages {
                    corpus.push(' ');
                    corpus.push_str(&msg.content);
                }
                let lower_corpus = corpus.to_lowercase();
                if !terms.iter().all(|term| lower_corpus.contains(term)) {
                    return None;
                }
                thread
                    .messages
                    .iter()
                    .find_map(|msg| extract_snippet(&msg.content, &terms))
                    .or_else(|| extract_snippet(&thread.title, &terms))
            };
            Some(ChatThreadSummary {
                id: thread.id,
                title: thread.title,
                model: thread.model,
                folder: thread.folder,
                pinned: thread.pinned,
                created_at_ms: thread.created_at_ms,
                updated_at_ms: thread.updated_at_ms,
                message_count: thread.messages.len(),
                preview: preview_text(&thread.messages),
                match_snippet,
            })
        })
        .collect()
}

#[tauri::command]
pub async fn get_chat_history_config(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<ChatHistoryConfig, String> {
    require_main_window(&window)?;
    let locked = tor_locked();
    if locked {
        return Ok(ChatHistoryConfig {
            enabled: false,
            tor_locked: true,
            thread_count: 0,
        });
    }
    let enabled = ctrl.prefs.lock().await.save_chat_history;
    let thread_count = read_all_threads(&ctrl.state_dir).len();
    Ok(ChatHistoryConfig {
        enabled,
        tor_locked: false,
        thread_count,
    })
}

#[tauri::command]
pub async fn set_chat_history_enabled(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    enabled: bool,
) -> Result<ChatHistoryConfig, String> {
    require_main_window(&window)?;
    if tor_locked() {
        return Err(
            "Chat history cannot be saved to disk in Tor / TailsOS mode (RAM-only enforced)."
                .to_string(),
        );
    }
    let mut prefs = ctrl.prefs.lock().await;
    prefs.save_chat_history = enabled;
    save_prefs(&ctrl.state_dir, &prefs).map_err(|e| e.to_string())?;
    drop(prefs);
    let thread_count = read_all_threads(&ctrl.state_dir).len();
    Ok(ChatHistoryConfig {
        enabled,
        tor_locked: false,
        thread_count,
    })
}

#[tauri::command]
pub async fn list_chat_threads(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    query: Option<String>,
) -> Result<Vec<ChatThreadSummary>, String> {
    require_main_window(&window)?;
    if tor_locked() {
        return Ok(Vec::new());
    }
    Ok(search_threads_in_dir(&ctrl.state_dir, query.as_deref()))
}

#[tauri::command]
pub async fn load_chat_thread(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    thread_id: String,
) -> Result<StoredChatThread, String> {
    require_main_window(&window)?;
    if tor_locked() {
        return Err("Chat history is unavailable in Tor / TailsOS mode.".to_string());
    }
    load_thread_from_dir(&ctrl.state_dir, &thread_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn save_chat_thread(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    thread: StoredChatThread,
) -> Result<StoredChatThread, String> {
    require_main_window(&window)?;
    if tor_locked() {
        return Err("Chat history cannot be saved to disk in Tor / TailsOS mode.".to_string());
    }
    if !ctrl.prefs.lock().await.save_chat_history {
        return Err("Chat history saving is turned off.".to_string());
    }
    save_thread_to_dir(&ctrl.state_dir, thread).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn rename_chat_thread(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    thread_id: String,
    title: String,
) -> Result<ChatThreadSummary, String> {
    require_main_window(&window)?;
    if tor_locked() {
        return Err("Chat history is unavailable in Tor / TailsOS mode.".to_string());
    }
    rename_thread_in_dir(&ctrl.state_dir, &thread_id, &title).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_chat_folders(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<Vec<String>, String> {
    require_main_window(&window)?;
    if tor_locked() {
        return Ok(Vec::new());
    }
    Ok(read_folders_in_dir(&ctrl.state_dir))
}

#[tauri::command]
pub async fn create_chat_folder(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    name: String,
) -> Result<Vec<String>, String> {
    require_main_window(&window)?;
    if tor_locked() {
        return Err("Chat folders are unavailable in Tor / TailsOS mode.".to_string());
    }
    create_folder_in_dir(&ctrl.state_dir, &name).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn rename_chat_folder(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    old_name: String,
    new_name: String,
) -> Result<Vec<String>, String> {
    require_main_window(&window)?;
    if tor_locked() {
        return Err("Chat folders are unavailable in Tor / TailsOS mode.".to_string());
    }
    rename_folder_in_dir(&ctrl.state_dir, &old_name, &new_name).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn delete_chat_folder(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    name: String,
) -> Result<Vec<String>, String> {
    require_main_window(&window)?;
    if tor_locked() {
        return Err("Chat folders are unavailable in Tor / TailsOS mode.".to_string());
    }
    delete_folder_in_dir(&ctrl.state_dir, &name).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn move_chat_thread(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    thread_id: String,
    update_folder: bool,
    folder: Option<String>,
    pinned: Option<bool>,
) -> Result<ChatThreadSummary, String> {
    require_main_window(&window)?;
    if tor_locked() {
        return Err("Chat history is unavailable in Tor / TailsOS mode.".to_string());
    }
    let folder_change = if update_folder { Some(folder) } else { None };
    move_thread_in_dir(&ctrl.state_dir, &thread_id, folder_change, pinned)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn delete_chat_thread(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    thread_id: String,
) -> Result<(), String> {
    require_main_window(&window)?;
    let path = thread_file_path(&ctrl.state_dir, &thread_id).map_err(|e| e.to_string())?;
    if path.exists() {
        fs::remove_file(&path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub async fn clear_chat_history(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<(), String> {
    require_main_window(&window)?;
    let dir = history_dir(&ctrl.state_dir);
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_thread(id: &str, title: &str, content: &str) -> StoredChatThread {
        StoredChatThread {
            id: id.to_string(),
            title: title.to_string(),
            model: "qwen3.8-27b".to_string(),
            folder: None,
            pinned: false,
            created_at_ms: 0,
            updated_at_ms: 0,
            mcp_private: false,
            messages: vec![
                StoredChatMessage {
                    role: "user".to_string(),
                    content: content.to_string(),
                    images: Vec::new(),
                    attachments: Vec::new(),
                    mcp_context: None,
                    in_history: true,
                    evidence: None,
                    shard_summary: None,
                    tool_calls: Vec::new(),
                    tools_offered: None,
                    model: None,
                    prompt_tokens: None,
                    completion_tokens: None,
                    eval_duration_ms: None,
                    total_duration_ms: None,
                    commitment: None,
                    kind: None,
                    truncated: false,
                },
                StoredChatMessage {
                    role: "assistant".to_string(),
                    content: "Here is the Mermaid architecture diagram.".to_string(),
                    images: Vec::new(),
                    attachments: Vec::new(),
                    mcp_context: None,
                    in_history: true,
                    evidence: None,
                    shard_summary: None,
                    tool_calls: Vec::new(),
                    tools_offered: Some(16),
                    model: Some("qwen3.8-27b".to_string()),
                    prompt_tokens: Some(42),
                    completion_tokens: Some(18),
                    eval_duration_ms: Some(900),
                    total_duration_ms: Some(1200),
                    commitment: None,
                    kind: None,
                    truncated: false,
                },
            ],
        }
    }

    #[test]
    fn compaction_markers_round_trip_and_unknown_kinds_degrade() {
        let dir = tempfile::tempdir().unwrap();
        let mut thread = sample_thread(&Uuid::new_v4().to_string(), "", "Plan the launch");
        let mut marker = thread.messages[0].clone();
        marker.role = "system".to_string();
        marker.content = "The user is planning a launch.".to_string();
        marker.kind = Some(StoredMessageKind::Compaction);
        thread.messages.insert(1, marker);
        thread.messages[2].truncated = true;
        let saved = save_thread_to_dir(dir.path(), thread).unwrap();
        let raw = fs::read_to_string(thread_file_path(dir.path(), &saved.id).unwrap()).unwrap();
        assert!(raw.contains("\"kind\": \"compaction\""));
        assert_eq!(
            raw.matches("\"kind\"").count(),
            1,
            "ordinary messages omit kind"
        );
        assert_eq!(
            raw.matches("\"truncated\"").count(),
            1,
            "complete replies omit truncated"
        );
        let loaded: StoredChatThread = serde_json::from_str(&raw).unwrap();
        assert_eq!(loaded.messages[1].kind, Some(StoredMessageKind::Compaction));
        assert_eq!(loaded.messages[0].kind, None);
        assert!(loaded.messages[2].truncated);
        assert!(!loaded.messages[0].truncated);
        // The title still comes from the first user message.
        assert_eq!(loaded.title, "Plan the launch");

        for kind in [
            serde_json::json!("future-kind"),
            serde_json::json!(7),
            serde_json::Value::Null,
        ] {
            let message: StoredChatMessage = serde_json::from_value(serde_json::json!({
                "role": "assistant",
                "content": "hi",
                "kind": kind,
                "truncated": "yes",
            }))
            .unwrap();
            assert_eq!(message.kind, None);
            assert!(!message.truncated);
        }
    }

    #[test]
    fn attachment_metadata_round_trips_and_invalid_entries_drop() {
        let dir = tempfile::tempdir().unwrap();
        let mut thread = sample_thread(&Uuid::new_v4().to_string(), "", "Transcribe this");
        let attachments: Vec<StoredAttachment> = serde_json::from_value(serde_json::json!([
            { "ref": "audio-1", "name": "meeting.wav", "mime": "audio/wav", "byte_len": 1_234_567 },
            { "ref": "pdf-2", "name": "Q3 report.pdf", "mime": "application/pdf", "byte_len": 42 },
        ]))
        .unwrap();
        thread.messages[0].attachments = attachments.clone();
        let saved = save_thread_to_dir(dir.path(), thread).unwrap();
        let raw = fs::read_to_string(thread_file_path(dir.path(), &saved.id).unwrap()).unwrap();
        assert_eq!(
            raw.matches("\"attachments\"").count(),
            1,
            "messages without attachments omit the field"
        );
        assert!(raw.contains("\"ref\": \"audio-1\""));
        let loaded: StoredChatThread = serde_json::from_str(&raw).unwrap();
        assert_eq!(loaded.messages[0].attachments, attachments);
        assert!(loaded.messages[1].attachments.is_empty());

        let too_big = MAX_ATTACHMENT_BYTES + 1;
        let message: StoredChatMessage = serde_json::from_value(serde_json::json!({
            "role": "user",
            "content": "hi",
            "attachments": [
                { "ref": "audio-1", "name": "ok.wav", "mime": "audio/x-wav", "byte_len": 10 },
                // Wrong prefix for the type, zero and leading-zero numbers.
                { "ref": "pdf-1", "name": "a.wav", "mime": "audio/wav", "byte_len": 10 },
                { "ref": "audio-0", "name": "a.wav", "mime": "audio/wav", "byte_len": 10 },
                { "ref": "audio-01", "name": "a.wav", "mime": "audio/wav", "byte_len": 10 },
                // Unsupported type, size bounds, hidden characters, missing fields.
                { "ref": "pdf-3", "name": "a.png", "mime": "image/png", "byte_len": 10 },
                { "ref": "pdf-4", "name": "big.pdf", "mime": "application/pdf", "byte_len": too_big },
                { "ref": "pdf-5", "name": "empty.pdf", "mime": "application/pdf", "byte_len": 0 },
                { "ref": "pdf-6", "name": "evil\u{202e}fdp.exe", "mime": "application/pdf", "byte_len": 10 },
                { "ref": "pdf-7", "name": "line\nbreak.pdf", "mime": "application/pdf", "byte_len": 10 },
                { "ref": "pdf-8", "name": "x".repeat(MAX_ATTACHMENT_NAME_CHARS + 1), "mime": "application/pdf", "byte_len": 10 },
                { "ref": "pdf-9", "mime": "application/pdf", "byte_len": 10 },
                "not an object",
                { "ref": "pdf-10", "name": "ok.pdf", "mime": "application/pdf", "byte_len": 10 },
            ],
        }))
        .unwrap();
        let refs: Vec<&str> = message
            .attachments
            .iter()
            .map(|a| a.reference.as_str())
            .collect();
        assert_eq!(refs, ["audio-1", "pdf-10"]);

        // A malformed field never makes the thread unreadable, and the count is bounded.
        for attachments in [
            serde_json::json!("audio-1"),
            serde_json::json!(7),
            serde_json::Value::Null,
        ] {
            let message: StoredChatMessage = serde_json::from_value(serde_json::json!({
                "role": "user",
                "content": "hi",
                "attachments": attachments,
            }))
            .unwrap();
            assert!(message.attachments.is_empty());
        }
        let many: Vec<serde_json::Value> = (1..=20)
            .map(|n| serde_json::json!({ "ref": format!("pdf-{n}"), "name": "a.pdf", "mime": "application/pdf", "byte_len": 1 }))
            .collect();
        let message: StoredChatMessage = serde_json::from_value(
            serde_json::json!({ "role": "user", "content": "hi", "attachments": many }),
        )
        .unwrap();
        assert_eq!(message.attachments.len(), MAX_MESSAGE_ATTACHMENTS);
    }

    #[test]
    fn mcp_context_metadata_round_trips_without_text_and_invalid_entries_drop() {
        let dir = tempfile::tempdir().unwrap();
        let mut thread = sample_thread(&Uuid::new_v4().to_string(), "", "Summarize the notes");
        let refs: Vec<StoredMcpContextRef> = serde_json::from_value(serde_json::json!([
            { "kind": "resource", "server_name": "Notes", "label": "Todo",
              "ref": "file:///notes/todo.md", "byte_len": 10, "truncated": true },
            { "kind": "prompt", "server_name": "Notes", "label": "Code review",
              "ref": "review", "byte_len": 22 },
        ]))
        .unwrap();
        thread.messages[0].mcp_context = Some(refs.clone());
        let saved = save_thread_to_dir(dir.path(), thread).unwrap();
        let raw = fs::read_to_string(thread_file_path(dir.path(), &saved.id).unwrap()).unwrap();
        assert_eq!(
            raw.matches("\"mcp_context\"").count(),
            1,
            "messages without MCP context omit the field"
        );
        assert_eq!(
            raw.matches("\"truncated\": true").count(),
            1,
            "only truncated items record it"
        );
        let loaded: StoredChatThread = serde_json::from_str(&raw).unwrap();
        assert!(loaded.mcp_private);
        assert_eq!(loaded.messages[0].mcp_context.as_ref(), Some(&refs));
        assert!(loaded.messages[1].mcp_context.is_none());

        let ok = serde_json::json!({ "kind": "resource", "server_name": "S", "label": "L", "ref": "file:///a", "byte_len": 1 });
        let with = |key: &str, value: serde_json::Value| {
            let mut item = ok.clone();
            item[key] = value;
            item
        };
        let message: StoredChatMessage = serde_json::from_value(serde_json::json!({
            "role": "user",
            "content": "hi",
            "mcp_context": [
                with("kind", serde_json::json!("tool")),
                with("server_name", serde_json::json!("")),
                with("label", serde_json::json!("evil\u{202e}txt")),
                with("ref", serde_json::json!("file:///a\nb")),
                with("ref", serde_json::json!(format!("file:///{}", "a".repeat(MAX_MCP_CONTEXT_REF_BYTES)))),
                with("byte_len", serde_json::json!(MAX_MCP_CONTEXT_BYTES + 1)),
                with("byte_len", serde_json::json!(-1)),
                "not an object",
                with("ref", serde_json::json!("file:///kept")),
            ],
        }))
        .unwrap();
        let kept: Vec<&str> = message
            .mcp_context
            .as_ref()
            .unwrap()
            .iter()
            .map(|r| r.reference.as_str())
            .collect();
        assert_eq!(kept, ["file:///kept"]);

        let many: Vec<serde_json::Value> = (0..10).map(|_| ok.clone()).collect();
        let message: StoredChatMessage = serde_json::from_value(
            serde_json::json!({ "role": "user", "content": "hi", "mcp_context": many }),
        )
        .unwrap();
        assert_eq!(message.mcp_context.unwrap().len(), MAX_MESSAGE_MCP_CONTEXT);
        let message: StoredChatMessage = serde_json::from_value(
            serde_json::json!({ "role": "user", "content": "hi", "mcp_context": "oops" }),
        )
        .unwrap();
        assert!(message.mcp_context.unwrap().is_empty());
    }

    #[test]
    fn mcp_private_survives_legacy_metadata_loss_and_stale_saves() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4().to_string();
        let initial = save_thread_to_dir(dir.path(), sample_thread(&id, "", "hello")).unwrap();
        assert!(!initial.mcp_private);
        let path = thread_file_path(dir.path(), &id).unwrap();
        for metadata in [
            serde_json::json!([{ "kind": "prompt", "server_name": "S", "label": "L", "ref": "r", "byte_len": 1 }]),
            serde_json::json!([{ "ref": "rejected" }]),
            serde_json::json!("rejected"),
            serde_json::Value::Null,
        ] {
            let mut legacy = serde_json::to_value(&initial).unwrap();
            legacy["messages"][0]["mcp_context"] = metadata;
            fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
            let loaded = load_thread_from_dir(dir.path(), &id).unwrap();
            assert!(loaded.mcp_private);
            assert!(!serde_json::to_string(&loaded).unwrap().contains("rejected"));
            let stale = save_thread_to_dir(dir.path(), initial.clone()).unwrap();
            assert!(stale.mcp_private);
            assert!(stale.messages[0].mcp_context.is_none());
            move_thread_in_dir(dir.path(), &id, None, Some(true)).unwrap();
            assert!(load_thread_from_dir(dir.path(), &id).unwrap().mcp_private);
        }
    }

    #[test]
    fn saves_searches_and_extracts_snippets() {
        let dir = tempfile::tempdir().unwrap();
        let id1 = Uuid::new_v4().to_string();
        let id2 = Uuid::new_v4().to_string();
        save_thread_to_dir(
            dir.path(),
            sample_thread(&id1, "", "How do I run Hermes over Tor?"),
        )
        .unwrap();
        save_thread_to_dir(
            dir.path(),
            sample_thread(&id2, "GPU Pool Notes", "3-GPU Metal and CUDA sharding"),
        )
        .unwrap();

        let all = search_threads_in_dir(dir.path(), None);
        assert_eq!(all.len(), 2);

        let hits = search_threads_in_dir(dir.path(), Some("hermes mermaid"));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, id1);
        assert_eq!(hits[0].title, "How do I run Hermes over Tor?");
        assert!(hits[0].match_snippet.is_some());
    }

    #[test]
    fn oversized_thread_files_are_refused_on_load_rename_and_move() {
        let dir = tempfile::tempdir().unwrap();
        // Well-formed but over the cap: written by another build, tool or hand edit,
        // since saving refuses it.
        let id = Uuid::new_v4().to_string();
        let big = sample_thread(&id, "Big", &"x".repeat(MAX_THREAD_BYTES + 1024));
        let path = thread_file_path(dir.path(), &id).unwrap();
        ensure_private_dir(&history_dir(dir.path())).unwrap();
        fs::write(&path, serde_json::to_vec(&big).unwrap()).unwrap();
        let before = fs::read(&path).unwrap();

        let errors = [
            load_thread_from_dir(dir.path(), &id).map(|_| ()),
            rename_thread_in_dir(dir.path(), &id, "Renamed").map(|_| ()),
            move_thread_in_dir(dir.path(), &id, None, Some(true)).map(|_| ()),
        ];
        for result in errors {
            let err = result.expect_err("an oversized thread must be refused");
            assert!(
                err.to_string().contains("larger than the 4 MiB"),
                "unexpected error: {err:#}"
            );
        }
        assert_eq!(fs::read(&path).unwrap(), before, "nothing is rewritten");

        // Threads within the limit still load and rename.
        let small = Uuid::new_v4().to_string();
        save_thread_to_dir(dir.path(), sample_thread(&small, "Small", "hi")).unwrap();
        assert_eq!(
            load_thread_from_dir(dir.path(), &small).unwrap().title,
            "Small"
        );
        assert_eq!(
            rename_thread_in_dir(dir.path(), &small, "Renamed")
                .unwrap()
                .title,
            "Renamed"
        );
    }

    #[test]
    fn rejects_non_uuid_thread_ids_against_traversal() {
        let dir = tempfile::tempdir().unwrap();
        assert!(thread_file_path(dir.path(), "../policy.toml").is_err());
        assert!(thread_file_path(dir.path(), "not-a-uuid").is_err());
    }

    #[test]
    fn manages_folders_moves_and_pins_threads_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let id1 = Uuid::new_v4().to_string();
        let id2 = Uuid::new_v4().to_string();
        save_thread_to_dir(dir.path(), sample_thread(&id1, "First", "hello")).unwrap();
        save_thread_to_dir(dir.path(), sample_thread(&id2, "Second", "world")).unwrap();

        let folders = create_folder_in_dir(dir.path(), "Research").unwrap();
        assert_eq!(folders, vec!["Research".to_string()]);

        let moved = move_thread_in_dir(
            dir.path(),
            &id1,
            Some(Some("Research".to_string())),
            Some(true),
        )
        .unwrap();
        assert_eq!(moved.folder.as_deref(), Some("Research"));
        assert!(moved.pinned);

        // Pinned thread sorts first.
        let ordered = search_threads_in_dir(dir.path(), None);
        assert_eq!(ordered[0].id, id1);

        // Renaming folder updates its threads.
        let renamed = rename_folder_in_dir(dir.path(), "Research", "Projects").unwrap();
        assert_eq!(renamed, vec!["Projects".to_string()]);
        let after_rename = search_threads_in_dir(dir.path(), None);
        assert_eq!(after_rename[0].folder.as_deref(), Some("Projects"));

        // Deleting folder unfiles threads without losing them.
        let remaining = delete_folder_in_dir(dir.path(), "Projects").unwrap();
        assert!(remaining.is_empty());
        let after_delete = search_threads_in_dir(dir.path(), None);
        assert_eq!(after_delete.len(), 2);
        assert!(after_delete[0].folder.is_none());
    }
}
