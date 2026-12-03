<script lang="ts">
  import { open } from "@tauri-apps/plugin-dialog";
  import {
    toolsHubApi,
    type BuiltinToolsConfig,
    type ExternalMcpCandidate,
    type McpServerConfig,
    type SkillDefinition,
    type ToolsHubSnapshot,
  } from "./chatClient";

  interface Props {
    snapshot: ToolsHubSnapshot;
    onUpdate: (next: ToolsHubSnapshot) => void;
    onClose: () => void;
  }

  let { snapshot, onUpdate, onClose }: Props = $props();
  let tab = $state<"builtins" | "skills" | "mcp">("builtins");
  let busy = $state(false);
  let statusError = $state<string | null>(null);
  let statusNotice = $state<string | null>(null);

  // Skill editor state
  let editingSkill = $state<SkillDefinition | null>(null);

  // MCP server editor state
  let editingServer = $state<{
    id: string;
    name: string;
    command: string;
    argsText: string;
    envLines: string;
    enabled: boolean;
  } | null>(null);
  let discoveredExternal = $state<ExternalMcpCandidate[] | null>(null);
  let testingServerId = $state<string | null>(null);

  function clearFeedback() {
    statusError = null;
    statusNotice = null;
  }

  async function saveBuiltins(patch: Partial<BuiltinToolsConfig>) {
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.updateBuiltins({
        ...snapshot.state.builtins,
        ...patch,
      });
      onUpdate(next);
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function addApprovedFolder() {
    clearFeedback();
    const chosen = await open({ directory: true, multiple: false, title: "Choose a folder LUCID can read" });
    if (typeof chosen !== "string" || !chosen.trim()) return;
    const current = snapshot.state.builtins.allowed_folders;
    if (current.includes(chosen)) return;
    await saveBuiltins({
      local_files: true,
      allowed_folders: [...current, chosen],
    });
  }

  async function removeApprovedFolder(folder: string) {
    const nextFolders = snapshot.state.builtins.allowed_folders.filter((f) => f !== folder);
    await saveBuiltins({
      allowed_folders: nextFolders,
      local_files: nextFolders.length > 0 ? snapshot.state.builtins.local_files : false,
    });
  }

  function startNewSkill() {
    clearFeedback();
    editingSkill = {
      id: "",
      name: "",
      trigger: "",
      description: "",
      instructions: "",
      enabled: true,
      attached_tools: [],
    };
  }

  async function submitSkill() {
    if (!editingSkill) return;
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.saveSkill(editingSkill);
      onUpdate(next);
      editingSkill = null;
      statusNotice = "Skill saved.";
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function toggleSkill(skill: SkillDefinition) {
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.saveSkill({ ...skill, enabled: !skill.enabled });
      onUpdate(next);
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function removeSkill(skillId: string) {
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.deleteSkill(skillId);
      onUpdate(next);
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function importSkillMd() {
    clearFeedback();
    const chosen = await open({
      multiple: false,
      title: "Import a SKILL.md file",
      filters: [{ name: "Markdown", extensions: ["md", "markdown", "txt"] }],
    });
    if (typeof chosen !== "string" || !chosen.trim()) return;
    busy = true;
    try {
      const next = await toolsHubApi.importSkillFile(chosen);
      onUpdate(next);
      statusNotice = "Imported skill from Markdown file.";
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  function startNewMcpServer() {
    clearFeedback();
    editingServer = {
      id: "",
      name: "",
      command: "npx",
      argsText: "",
      envLines: "",
      enabled: true,
    };
  }

  function startEditMcpServer(server: McpServerConfig) {
    clearFeedback();
    editingServer = {
      id: server.id,
      name: server.name,
      command: server.command,
      argsText: server.args.join(" "),
      envLines: Object.entries(server.env)
        .map(([k, v]) => `${k}=${v}`)
        .join("\n"),
      enabled: server.enabled,
    };
  }

  function splitArgs(raw: string): string[] {
    const out: string[] = [];
    let current = "";
    let quote: string | null = null;
    for (const ch of raw.trim()) {
      if (quote) {
        if (ch === quote) quote = null;
        else current += ch;
      } else if (ch === '"' || ch === "'") {
        quote = ch;
      } else if (/\s/.test(ch)) {
        if (current) {
          out.push(current);
          current = "";
        }
      } else {
        current += ch;
      }
    }
    if (current) out.push(current);
    return out;
  }

  function parseEnvLines(raw: string): Record<string, string> {
    const env: Record<string, string> = {};
    for (const line of raw.split("\n")) {
      const trimmed = line.trim();
      if (!trimmed || trimmed.startsWith("#")) continue;
      const eq = trimmed.indexOf("=");
      if (eq > 0) {
        env[trimmed.slice(0, eq).trim()] = trimmed.slice(eq + 1).trim();
      }
    }
    return env;
  }

  async function submitMcpServer() {
    if (!editingServer) return;
    clearFeedback();
    busy = true;
    try {
      const existing = snapshot.state.mcp_servers.find((s) => s.id === editingServer?.id);
      const next = await toolsHubApi.saveMcpServer({
        id: editingServer.id,
        name: editingServer.name.trim(),
        command: editingServer.command.trim(),
        args: splitArgs(editingServer.argsText),
        env: parseEnvLines(editingServer.envLines),
        enabled: editingServer.enabled,
        discovered_tools: existing?.discovered_tools ?? [],
        last_status: existing?.last_status ?? null,
      });
      onUpdate(next);
      editingServer = null;
      statusNotice = "MCP server saved. Click Test & Discover to load its tools.";
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function testMcpServer(serverId: string) {
    clearFeedback();
    testingServerId = serverId;
    try {
      const next = await toolsHubApi.testMcpServer(serverId);
      onUpdate(next);
      statusNotice = "Connected and updated available tools.";
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
      try {
        onUpdate(await toolsHubApi.get());
      } catch {
        // ignore refresh error
      }
    } finally {
      testingServerId = null;
    }
  }

  async function toggleMcpServer(server: McpServerConfig) {
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.saveMcpServer({ ...server, enabled: !server.enabled });
      onUpdate(next);
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function toggleMcpTool(server: McpServerConfig, toolName: string) {
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.saveMcpServer({
        ...server,
        discovered_tools: server.discovered_tools.map((t) =>
          t.name === toolName ? { ...t, enabled: !t.enabled } : t,
        ),
      });
      onUpdate(next);
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function removeMcpServer(serverId: string) {
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.deleteMcpServer(serverId);
      onUpdate(next);
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function scanExternalMcp() {
    clearFeedback();
    busy = true;
    try {
      discoveredExternal = await toolsHubApi.discoverExternalMcp();
      if (discoveredExternal.length === 0) {
        statusNotice = "No Claude Desktop, Cursor, or Antigravity MCP servers found on this device.";
      }
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function importExternalMcp(candidate: ExternalMcpCandidate) {
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.saveMcpServer({
        id: "",
        name: candidate.name,
        command: candidate.command,
        args: candidate.args,
        env: candidate.env,
        enabled: true,
        discovered_tools: [],
        last_status: `Imported from ${candidate.source_app}`,
      });
      onUpdate(next);
      statusNotice = `Imported "${candidate.name}" from ${candidate.source_app}. Click Test & Discover to load its tools.`;
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }
</script>

<div class="hub-backdrop" role="dialog" aria-modal="true" aria-label="Tools, Skills, and MCP">
  <div class="hub-sheet">
    <header class="hub-header">
      <div>
        <h3>Tools &amp; Skills</h3>
        <p class="hub-sub">
          Everything runs locally on this device after Ed25519 receipt verification. Zero JSON editing.
        </p>
      </div>
      <button class="ghost close-x" onclick={onClose} aria-label="Close">Close</button>
    </header>

    <div class="hub-tabs" role="tablist">
      <button
        class="hub-tab"
        class:active={tab === "builtins"}
        onclick={() => {
          clearFeedback();
          tab = "builtins";
        }}
        role="tab"
        aria-selected={tab === "builtins"}
      >
        Built-In Tools
      </button>
      <button
        class="hub-tab"
        class:active={tab === "skills"}
        onclick={() => {
          clearFeedback();
          tab = "skills";
        }}
        role="tab"
        aria-selected={tab === "skills"}
      >
        Skills ({snapshot.state.skills.filter((s) => s.enabled).length}/{snapshot.state.skills.length})
      </button>
      <button
        class="hub-tab"
        class:active={tab === "mcp"}
        onclick={() => {
          clearFeedback();
          tab = "mcp";
        }}
        role="tab"
        aria-selected={tab === "mcp"}
      >
        MCP Servers ({snapshot.state.mcp_servers.length})
      </button>
    </div>

    {#if statusError}
      <div class="hub-banner error">{statusError}</div>
    {/if}
    {#if statusNotice}
      <div class="hub-banner ok">{statusNotice}</div>
    {/if}

    <div class="hub-body">
      {#if tab === "builtins"}
        <div class="card-list">
          <label class="tool-card">
            <div class="tool-info">
              <div class="tool-title">
                <strong>Date &amp; Time</strong>
                <span class="mini-pill">Local</span>
              </div>
              <span class="tool-desc">Lets models check the current UTC date and time.</span>
            </div>
            <input
              type="checkbox"
              checked={snapshot.state.builtins.date_time}
              disabled={busy}
              onchange={(e) => saveBuiltins({ date_time: e.currentTarget.checked })}
            />
          </label>

          <label class="tool-card">
            <div class="tool-info">
              <div class="tool-title">
                <strong>Calculator</strong>
                <span class="mini-pill">Local</span>
              </div>
              <span class="tool-desc">Exact Rust arithmetic evaluator (zero eval or shell access).</span>
            </div>
            <input
              type="checkbox"
              checked={snapshot.state.builtins.calculate}
              disabled={busy}
              onchange={(e) => saveBuiltins({ calculate: e.currentTarget.checked })}
            />
          </label>

          <label class="tool-card">
            <div class="tool-info">
              <div class="tool-title">
                <strong>Web Search (DuckDuckGo)</strong>
                {#if snapshot.tor_active}
                  <span class="mini-pill tor">Tor .onion · socks5h</span>
                {:else}
                  <span class="mini-pill">No API key</span>
                {/if}
              </div>
              <span class="tool-desc">
                {#if snapshot.tor_active}
                  Fail-closed over your Tor SOCKS5h proxy using DuckDuckGo’s official .onion service.
                {:else}
                  Searches DuckDuckGo HTML directly from this device; asks approval before running.
                {/if}
              </span>
            </div>
            <input
              type="checkbox"
              checked={snapshot.state.builtins.web_search}
              disabled={busy}
              onchange={(e) => saveBuiltins({ web_search: e.currentTarget.checked })}
            />
          </label>

          <label class="tool-card">
            <div class="tool-info">
              <div class="tool-title">
                <strong>Web Fetch</strong>
                {#if snapshot.tor_active}
                  <span class="mini-pill tor">Tor · .onion ready</span>
                {:else}
                  <span class="mini-pill">SSRF-protected</span>
                {/if}
              </div>
              <span class="tool-desc">
                Reads public web pages (and .onion pages in Tor mode); blocks loopback and LAN IPs.
              </span>
            </div>
            <input
              type="checkbox"
              checked={snapshot.state.builtins.web_fetch}
              disabled={busy}
              onchange={(e) => saveBuiltins({ web_fetch: e.currentTarget.checked })}
            />
          </label>

          <div class="tool-card column">
            <div class="tool-row">
              <div class="tool-info">
                <div class="tool-title">
                  <strong>Local Folder Reader</strong>
                  <span class="mini-pill">Read-only</span>
                </div>
                <span class="tool-desc">
                  Only folders you explicitly pick below can be listed or read; symlink escapes are blocked.
                </span>
              </div>
              <input
                type="checkbox"
                checked={snapshot.state.builtins.local_files}
                disabled={busy || snapshot.state.builtins.allowed_folders.length === 0}
                onchange={(e) => saveBuiltins({ local_files: e.currentTarget.checked })}
              />
            </div>
            <div class="folder-chips">
              {#each snapshot.state.builtins.allowed_folders as folder}
                <span class="folder-chip">
                  <span class="mono truncate" title={folder}>{folder}</span>
                  <button
                    class="chip-x"
                    onclick={() => removeApprovedFolder(folder)}
                    disabled={busy}
                    aria-label={`Remove ${folder}`}
                  >
                    ×
                  </button>
                </span>
              {/each}
              <button class="ghost small" onclick={addApprovedFolder} disabled={busy}>
                + Pick Folder…
              </button>
            </div>
          </div>

          <label class="tool-card subtle">
            <div class="tool-info">
              <strong>Auto-approve Date &amp; Calculator</strong>
              <span class="tool-desc">
                Web search, page fetches, local file reads, and MCP tools always ask before executing.
              </span>
            </div>
            <input
              type="checkbox"
              checked={snapshot.state.builtins.auto_approve_safe_tools}
              disabled={busy}
              onchange={(e) => saveBuiltins({ auto_approve_safe_tools: e.currentTarget.checked })}
            />
          </label>
        </div>
      {:else if tab === "skills"}
        <div class="section-bar">
          <span class="tool-desc">
            Toggle skills on for every message, or type <code>/trigger</code> at the start of any prompt.
          </span>
          <div class="bar-actions">
            <button class="ghost small" onclick={importSkillMd} disabled={busy}>
              Import SKILL.md…
            </button>
            <button class="primary small" onclick={startNewSkill} disabled={busy}>
              + New Skill
            </button>
          </div>
        </div>

        {#if editingSkill}
          <div class="editor-card">
            <div class="editor-grid">
              <label>
                <span>Name</span>
                <input bind:value={editingSkill.name} placeholder="e.g. Code Reviewer" />
              </label>
              <label>
                <span>Slash trigger</span>
                <input bind:value={editingSkill.trigger} placeholder="e.g. review" />
              </label>
            </div>
            <label>
              <span>Short description</span>
              <input bind:value={editingSkill.description} placeholder="What this skill does" />
            </label>
            <label>
              <span>Instructions</span>
              <textarea
                rows="4"
                bind:value={editingSkill.instructions}
                placeholder="System instructions applied when this skill is active…"
              ></textarea>
            </label>
            <div class="editor-actions">
              <button class="ghost small" onclick={() => (editingSkill = null)}>Cancel</button>
              <button class="primary small" onclick={submitSkill} disabled={busy}>Save Skill</button>
            </div>
          </div>
        {/if}

        <div class="card-list">
          {#each snapshot.state.skills as skill (skill.id)}
            <div class="tool-card">
              <div class="tool-info">
                <div class="tool-title">
                  <strong>{skill.name}</strong>
                  <span class="mini-pill mono">/{skill.trigger}</span>
                </div>
                {#if skill.description}
                  <span class="tool-desc">{skill.description}</span>
                {/if}
              </div>
              <div class="card-controls">
                <button
                  class="ghost small"
                  onclick={() => (editingSkill = { ...skill })}
                  disabled={busy}
                >
                  Edit
                </button>
                <button class="ghost small" onclick={() => removeSkill(skill.id)} disabled={busy}>
                  Delete
                </button>
                <input
                  type="checkbox"
                  checked={skill.enabled}
                  disabled={busy}
                  onchange={() => toggleSkill(skill)}
                />
              </div>
            </div>
          {/each}
        </div>
      {:else}
        {#if snapshot.mcp_locked_by_tor}
          <div class="hub-banner tor">
            External MCP subprocesses are disabled in Tor / TailsOS mode so third-party binaries
            cannot bypass your SOCKS5h proxy. Use Built-In Tools (Tor DuckDuckGo .onion Search &amp;
            Web Fetch) instead.
          </div>
        {/if}

        <div class="section-bar">
          <span class="tool-desc">
            Connect local stdio MCP servers visually—no config files to hand-edit.
          </span>
          <div class="bar-actions">
            <button
              class="ghost small"
              onclick={scanExternalMcp}
              disabled={busy || snapshot.mcp_locked_by_tor}
            >
              Import from Apps
            </button>
            <button
              class="primary small"
              onclick={startNewMcpServer}
              disabled={busy || snapshot.mcp_locked_by_tor}
            >
              + Add Server
            </button>
          </div>
        </div>

        {#if discoveredExternal && discoveredExternal.length > 0}
          <div class="editor-card">
            <div class="tool-title">
              <strong>Detected MCP Servers on This Device</strong>
              <button class="ghost small" onclick={() => (discoveredExternal = null)}>Hide</button>
            </div>
            <div class="card-list">
              {#each discoveredExternal as cand}
                <div class="tool-card subtle">
                  <div class="tool-info">
                    <div class="tool-title">
                      <strong>{cand.name}</strong>
                      <span class="mini-pill">{cand.source_app}</span>
                    </div>
                    <span class="tool-desc mono">
                      {cand.command} {cand.args.join(" ")}
                    </span>
                  </div>
                  <button class="primary small" onclick={() => importExternalMcp(cand)} disabled={busy}>
                    Import
                  </button>
                </div>
              {/each}
            </div>
          </div>
        {/if}

        {#if editingServer}
          <div class="editor-card">
            <div class="editor-grid">
              <label>
                <span>Server Name</span>
                <input bind:value={editingServer.name} placeholder="e.g. GitHub or Filesystem" />
              </label>
              <label>
                <span>Command</span>
                <input bind:value={editingServer.command} placeholder="e.g. npx, uvx, or binary path" />
              </label>
            </div>
            <label>
              <span>Arguments</span>
              <input
                bind:value={editingServer.argsText}
                placeholder="e.g. -y @modelcontextprotocol/server-filesystem /path/to/folder"
              />
            </label>
            <label>
              <span>Environment Variables (optional, KEY=VALUE per line)</span>
              <textarea
                rows="3"
                bind:value={editingServer.envLines}
                placeholder="GITHUB_TOKEN=..."
              ></textarea>
            </label>
            <div class="editor-actions">
              <button class="ghost small" onclick={() => (editingServer = null)}>Cancel</button>
              <button class="primary small" onclick={submitMcpServer} disabled={busy}>Save Server</button>
            </div>
          </div>
        {/if}

        <div class="card-list">
          {#each snapshot.state.mcp_servers as server (server.id)}
            <div class="tool-card column">
              <div class="tool-row">
                <div class="tool-info">
                  <div class="tool-title">
                    <strong>{server.name}</strong>
                    {#if server.last_status}
                      <span class="mini-pill">{server.last_status}</span>
                    {/if}
                  </div>
                  <span class="tool-desc mono">
                    {server.command} {server.args.join(" ")}
                  </span>
                </div>
                <div class="card-controls">
                  <button
                    class="ghost small"
                    onclick={() => testMcpServer(server.id)}
                    disabled={busy || testingServerId === server.id || snapshot.mcp_locked_by_tor}
                  >
                    {testingServerId === server.id ? "Testing…" : "Test & Discover"}
                  </button>
                  <button class="ghost small" onclick={() => startEditMcpServer(server)} disabled={busy}>
                    Edit
                  </button>
                  <button class="ghost small" onclick={() => removeMcpServer(server.id)} disabled={busy}>
                    Delete
                  </button>
                  <input
                    type="checkbox"
                    checked={server.enabled}
                    disabled={busy || snapshot.mcp_locked_by_tor}
                    onchange={() => toggleMcpServer(server)}
                  />
                </div>
              </div>

              {#if server.discovered_tools.length > 0}
                <div class="mcp-tool-list">
                  {#each server.discovered_tools as tool (tool.name)}
                    <label class="mcp-tool-chip">
                      <input
                        type="checkbox"
                        checked={tool.enabled}
                        disabled={busy || !server.enabled}
                        onchange={() => toggleMcpTool(server, tool.name)}
                      />
                      <span class="mono">{tool.name}</span>
                    </label>
                  {/each}
                </div>
              {/if}
            </div>
          {:else}
            <p class="empty-msg">
              No MCP servers connected yet. Click <strong>+ Add Server</strong> or
              <strong>Import from Apps</strong> above.
            </p>
          {/each}
        </div>
      {/if}
    </div>
  </div>
</div>

<style>
  .hub-backdrop {
    position: fixed;
    inset: 0;
    z-index: 60;
    background: rgba(0, 0, 0, 0.45);
    backdrop-filter: blur(4px);
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 20px;
  }

  .hub-sheet {
    width: min(760px, 100%);
    max-height: min(86vh, 720px);
    display: flex;
    flex-direction: column;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    border-radius: 16px;
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.35);
    overflow: hidden;
  }

  .hub-header {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 12px;
    padding: 16px 18px 12px;
    border-bottom: 1px solid var(--border);
  }

  .hub-header h3 {
    margin: 0;
    font-size: 16px;
  }

  .hub-sub {
    margin: 3px 0 0;
    font-size: 12.5px;
    color: var(--text-secondary);
  }

  .hub-tabs {
    display: flex;
    gap: 6px;
    padding: 10px 18px;
    border-bottom: 1px solid var(--border);
    background: var(--bg-subtle);
  }

  .hub-tab {
    padding: 6px 12px;
    font-size: 12.5px;
    font-weight: 600;
    border-radius: 8px;
    border: 1px solid transparent;
    background: transparent;
    color: var(--text-secondary);
    cursor: pointer;
  }

  .hub-tab.active {
    color: var(--text);
    background: var(--bg-elevated);
    border-color: var(--border);
  }

  .hub-banner {
    margin: 10px 18px 0;
    padding: 8px 12px;
    border-radius: 9px;
    font-size: 12.5px;
  }

  .hub-banner.error {
    background: rgba(220, 38, 38, 0.12);
    color: var(--red);
    border: 1px solid rgba(220, 38, 38, 0.3);
  }

  .hub-banner.ok {
    background: rgba(40, 167, 69, 0.12);
    color: var(--green);
    border: 1px solid rgba(40, 167, 69, 0.3);
  }

  .hub-banner.tor {
    background: var(--pop-tor-bg);
    color: var(--pop-tor-text);
    border: 1px solid var(--pop-tor-border);
    margin: 0 0 12px;
  }

  .hub-body {
    flex: 1;
    overflow-y: auto;
    padding: 14px 18px 18px;
  }

  .section-bar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    margin-bottom: 12px;
    flex-wrap: wrap;
  }

  .bar-actions,
  .card-controls,
  .editor-actions {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-shrink: 0;
  }

  .editor-actions {
    justify-content: flex-end;
    margin-top: 8px;
  }

  .card-list {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .tool-card {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 11px 13px;
    border: 1px solid var(--border);
    border-radius: 11px;
    background: var(--bg-subtle);
  }

  .tool-card.column {
    flex-direction: column;
    align-items: stretch;
  }

  .tool-card.subtle {
    background: transparent;
  }

  .tool-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
  }

  .tool-info {
    display: flex;
    flex-direction: column;
    gap: 3px;
    min-width: 0;
  }

  .tool-title {
    display: flex;
    align-items: center;
    gap: 7px;
    flex-wrap: wrap;
    font-size: 13.5px;
  }

  .tool-desc {
    font-size: 12px;
    color: var(--text-secondary);
    overflow-wrap: anywhere;
  }

  .mini-pill {
    padding: 1px 7px;
    border-radius: 999px;
    font-size: 10.5px;
    font-weight: 600;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    color: var(--text-secondary);
  }

  .mini-pill.tor {
    background: var(--pop-tor-bg);
    border-color: var(--pop-tor-border);
    color: var(--pop-tor-text);
  }

  .folder-chips,
  .mcp-tool-list {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin-top: 4px;
  }

  .folder-chip {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    max-width: 100%;
    padding: 3px 8px;
    border-radius: 8px;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    font-size: 11.5px;
  }

  .chip-x {
    border: 0;
    background: transparent;
    color: var(--text-secondary);
    cursor: pointer;
    padding: 0 2px;
    font-size: 14px;
  }

  .mcp-tool-chip {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 3px 8px;
    border-radius: 8px;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    font-size: 11.5px;
    cursor: pointer;
  }

  .editor-card {
    display: flex;
    flex-direction: column;
    gap: 9px;
    padding: 13px;
    margin-bottom: 12px;
    border: 1px solid var(--border);
    border-radius: 11px;
    background: var(--bg-subtle);
  }

  .editor-grid {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 10px;
  }

  .editor-card label {
    display: flex;
    flex-direction: column;
    gap: 4px;
    font-size: 12px;
    color: var(--text-secondary);
  }

  .small {
    padding: 4px 9px;
    font-size: 12px;
  }

  .mono {
    font-family: ui-monospace, "SF Mono", Menlo, Consolas, monospace;
  }

  .truncate {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .empty-msg {
    text-align: center;
    padding: 24px 12px;
    color: var(--text-secondary);
    font-size: 13px;
  }

  input[type="checkbox"] {
    width: auto;
    cursor: pointer;
  }
</style>
