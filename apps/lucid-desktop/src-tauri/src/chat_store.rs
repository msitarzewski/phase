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
const MAX_THREADS: usize = 500;
const MAX_THREAD_BYTES: usize = 4 * 1024 * 1024;
const MAX_TITLE_CHARS: usize = 120;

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredChatMessage {
    pub role: String,
    pub content: String,
    #[serde(default)]
    pub images: Vec<String>,
    #[serde(default)]
    pub in_history: bool,
    #[serde(default)]
    pub evidence: Option<StoredChatEvidence>,
    #[serde(default)]
    pub shard_summary: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<StoredToolCallRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredChatThread {
    pub id: String,
    pub title: String,
    pub model: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub messages: Vec<StoredChatMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatThreadSummary {
    pub id: String,
    pub title: String,
    pub model: String,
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
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_THREAD_BYTES as u64 {
            continue;
        }
        let Ok(raw) = fs::read(&path) else {
            continue;
        };
        if let Ok(thread) = serde_json::from_slice::<StoredChatThread>(&raw) {
            threads.push(thread);
        }
    }
    threads.sort_by_key(|a| std::cmp::Reverse(a.updated_at_ms));
    threads
}

pub(crate) fn save_thread_to_dir(
    state_dir: &Path,
    mut thread: StoredChatThread,
) -> Result<StoredChatThread> {
    let path = thread_file_path(state_dir, &thread.id)?;
    let dir = history_dir(state_dir);
    ensure_private_dir(&dir)?;

    let now = now_ms();
    if thread.created_at_ms == 0 {
        thread.created_at_ms = now;
    }
    thread.updated_at_ms = now;
    thread.title = normalize_title(&thread.title, &thread.messages);

    let encoded = serde_json::to_vec_pretty(&thread).context("serialize chat thread")?;
    if encoded.len() > MAX_THREAD_BYTES {
        bail!("Chat thread exceeds the 4 MiB local storage limit.");
    }

    // Enforce bounded thread count by pruning oldest if adding a new thread.
    if !path.exists() {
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
                let mut corpus = format!("{} {}", thread.title, thread.model);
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
    let path = thread_file_path(&ctrl.state_dir, &thread_id).map_err(|e| e.to_string())?;
    let raw = fs::read(&path).map_err(|_| "Chat thread not found.".to_string())?;
    serde_json::from_slice(&raw).map_err(|_| "Saved chat thread could not be read.".to_string())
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
    let path = thread_file_path(&ctrl.state_dir, &thread_id).map_err(|e| e.to_string())?;
    let raw = fs::read(&path).map_err(|_| "Chat thread not found.".to_string())?;
    let mut thread: StoredChatThread = serde_json::from_slice(&raw)
        .map_err(|_| "Saved chat thread could not be read.".to_string())?;
    thread.title = normalize_title(&title, &thread.messages);
    let saved = save_thread_to_dir(&ctrl.state_dir, thread).map_err(|e| e.to_string())?;
    Ok(ChatThreadSummary {
        id: saved.id,
        title: saved.title,
        model: saved.model,
        created_at_ms: saved.created_at_ms,
        updated_at_ms: saved.updated_at_ms,
        message_count: saved.messages.len(),
        preview: preview_text(&saved.messages),
        match_snippet: None,
    })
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
            created_at_ms: 0,
            updated_at_ms: 0,
            messages: vec![
                StoredChatMessage {
                    role: "user".to_string(),
                    content: content.to_string(),
                    images: Vec::new(),
                    in_history: true,
                    evidence: None,
                    shard_summary: None,
                    tool_calls: Vec::new(),
                },
                StoredChatMessage {
                    role: "assistant".to_string(),
                    content: "Here is the Mermaid architecture diagram.".to_string(),
                    images: Vec::new(),
                    in_history: true,
                    evidence: None,
                    shard_summary: None,
                    tool_calls: Vec::new(),
                },
            ],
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
    fn rejects_non_uuid_thread_ids_against_traversal() {
        let dir = tempfile::tempdir().unwrap();
        assert!(thread_file_path(dir.path(), "../policy.toml").is_err());
        assert!(thread_file_path(dir.path(), "not-a-uuid").is_err());
    }
}
