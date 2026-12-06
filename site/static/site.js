// Phase & LUCID — theme switch and ⌘K documentation search. Zero dependencies, zero third-party network calls.
(() => {
  const root = document.documentElement;
  const saved = (() => { try { return localStorage.getItem("theme"); } catch { return null; } })();
  if (saved === "light" || saved === "dark") root.dataset.theme = saved;
  const themeButton = document.querySelector("[data-theme-toggle]");
  const themeIcons = {
    dark: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M21.752 15.002A9.72 9.72 0 0 1 18 15.75c-5.385 0-9.75-4.365-9.75-9.75 0-1.33.266-2.597.748-3.752A9.753 9.753 0 0 0 3 11.25C3 16.635 7.365 21 12.75 21a9.753 9.753 0 0 0 9.002-5.998Z"/></svg>',
    light: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3v2.25m6.364.386-1.591 1.591M21 12h-2.25m-.386 6.364-1.591-1.591M12 18.75V21m-4.773-4.227-1.591 1.591M5.25 12H3m4.227-4.773L5.636 5.636M15.75 12a3.75 3.75 0 1 1-7.5 0 3.75 3.75 0 0 1 7.5 0Z"/></svg>',
    system: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M9 17.25v1.007a3 3 0 0 1-.879 2.122L7.5 21h9l-.621-.621A3 3 0 0 1 15 18.257V17.25m6-12V15a2.25 2.25 0 0 1-2.25 2.25H5.25A2.25 2.25 0 0 1 3 15V5.25m18 0A2.25 2.25 0 0 0 18.75 3H5.25A2.25 2.25 0 0 0 3 5.25m18 0V12a2.25 2.25 0 0 1-2.25 2.25H5.25A2.25 2.25 0 0 1 3 12V5.25"/></svg>',
  };
  const label = () => {
    if (!themeButton) return;
    const t = root.dataset.theme || "system";
    themeButton.innerHTML = themeIcons[t] || themeIcons.system;
    themeButton.title = `Appearance: ${t}`;
    themeButton.setAttribute("aria-label", `Appearance: ${t}`);
  };
  label();
  themeButton?.addEventListener("click", () => {
    const next = { system: "light", light: "dark", dark: "system" }[root.dataset.theme || "system"];
    if (next === "system") delete root.dataset.theme; else root.dataset.theme = next;
    try { next === "system" ? localStorage.removeItem("theme") : localStorage.setItem("theme", next); } catch {}
    label();
  });

  // Top navigation dropdown (Overview -> Overview, LUMEN, PLASM)
  const dropdowns = Array.from(document.querySelectorAll("[data-nav-dropdown]"));
  const closeDropdowns = () => {
    for (const d of dropdowns) {
      d.classList.remove("open");
      d.querySelector(".nav-trigger")?.setAttribute("aria-expanded", "false");
    }
  };
  for (const d of dropdowns) {
    const trigger = d.querySelector(".nav-trigger");
    trigger?.addEventListener("click", (e) => {
      e.stopPropagation();
      const willOpen = !d.classList.contains("open");
      closeDropdowns();
      if (willOpen) {
        d.classList.add("open");
        trigger.setAttribute("aria-expanded", "true");
      }
    });
  }
  document.addEventListener("click", (e) => {
    if (!e.target.closest?.("[data-nav-dropdown]")) closeDropdowns();
  });
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") closeDropdowns();
  });

  const palette = document.querySelector(".palette");
  if (!palette) return;
  const input = palette.querySelector("input");
  const list = palette.querySelector("ul");
  const status = palette.querySelector(".status");
  const base = document.body.dataset.root || "";
  let index = null, results = [], active = 0;

  const load = async () => {
    if (index) return;
    try { index = await (await fetch(`${base}help/search-index.json`)).json(); } catch { index = []; }
  };
  const open = async () => { await load(); palette.classList.add("open"); input.value = ""; render(); input.focus(); };
  const close = () => palette.classList.remove("open");
  const esc = (s) => s.replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));

  const search = (q) => {
    const terms = q.toLowerCase().split(/\s+/).filter(Boolean);
    if (!terms.length || q.trim().length < 2) return [];
    const scored = [];
    for (const r of index) {
      const title = `${r.title} ${r.heading || ""}`.toLowerCase();
      const hay = `${title} ${r.group} ${r.body}`.toLowerCase();
      if (!terms.every((t) => hay.includes(t))) continue;
      let score = 0;
      for (const t of terms) score += (title.includes(t) ? 5 : 0) + 1;
      if (!r.heading) score += 1;
      const at = r.body.toLowerCase().indexOf(terms[0]);
      const snippet = at >= 0 ? `…${r.body.slice(Math.max(0, at - 30), at + 95)}…` : r.body.slice(0, 115);
      scored.push({ ...r, score, snippet });
    }
    return scored.sort((a, b) => b.score - a.score).slice(0, 12);
  };

  const render = () => {
    const q = input.value.trim();
    results = index ? search(q) : [];
    active = 0;
    list.innerHTML = results.map((r, i) =>
      `<li><a href="${base}${r.url}" class="${i === 0 ? "active" : ""}"><span class="group">${esc(r.group)}</span>` +
      `${esc(r.heading || r.title)}<span class="snippet">${esc(r.snippet)}</span></a></li>`
    ).join("");
    status.textContent = !q ? "Search setup, APIs, CLI flags, and protocols · ↑↓ to move · ↵ to open"
      : results.length ? "" : `No results for “${q}”.`;
  };

  const move = (d) => {
    if (!results.length) return;
    const links = list.querySelectorAll("a");
    links[active]?.classList.remove("active");
    active = (active + d + results.length) % results.length;
    links[active]?.classList.add("active");
    links[active]?.scrollIntoView({ block: "nearest" });
  };

  input.addEventListener("input", render);
  input.addEventListener("keydown", (e) => {
    if (e.key === "ArrowDown") { e.preventDefault(); move(1); }
    else if (e.key === "ArrowUp") { e.preventDefault(); move(-1); }
    else if (e.key === "Enter") { const r = results[active]; if (r) location.href = `${base}${r.url}`; }
    else if (e.key === "Escape") close();
  });
  palette.querySelector(".scrim").addEventListener("click", close);
  document.querySelectorAll("[data-search]").forEach((b) => b.addEventListener("click", open));
  document.addEventListener("keydown", (e) => {
    const typing = /INPUT|TEXTAREA/.test(e.target.tagName) || e.target.isContentEditable;
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") { e.preventDefault(); open(); }
    else if (e.key === "/" && !typing && !palette.classList.contains("open")) { e.preventDefault(); open(); }
  });
})();
