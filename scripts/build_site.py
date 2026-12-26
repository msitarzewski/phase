#!/usr/bin/env python3
"""Builds the Phase (LUCID · LUMEN · PLASM) GitHub Pages site into _site/.

    python3 scripts/build_site.py           # build and verify into _site/
    python3 -m http.server -d _site 8090    # preview at http://localhost:8090

Sources, all in site/:
- pages/*.html          Hand-written page fragments; leading <!-- key: value --> sets title and description.
- help/registry.json    Single source of truth for docs sidebar, search index, sitemap, llms.txt, and llms-full.txt.
- help/<slug>.md        GitHub-flavoured Markdown rendered via pandoc (including GFM alerts) and mirrored raw to _site/help/<slug>.md.
- static/               Stylesheet, search/theme script, canvas visuals, and icons.
- layout.html           The single page shell.

The build fails closed and writes nothing if:
- any registry entry lacks site/help/<slug>.md, or an unindexed .md exists in site/help/
- any help page's leading # Title differs from registry.json
- any internal href or #anchor fails to resolve
- any IPv4 address outside RFC 5737 / loopback documentation ranges appears in built HTML, raw Markdown mirrors, llms.txt, or llms-full.txt
- any private local path or private fleet identifier appears in built artifacts
- a zero-knowledge handoff page (HANDOFF_PAGES) has inline script using an HTML/eval sink or loads an off-site script
"""
import base64
import hashlib
import html
import json
import os
import re
import shutil
import subprocess
import sys
from datetime import date
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SITE = ROOT / "site"
OUT = ROOT / "_site"
BASE_URL = os.environ.get("PHASE_SITE_BASE_URL", "https://phasebased.net/").rstrip("/") + "/"
CUSTOM_DOMAIN = os.environ.get("PHASE_SITE_CUSTOM_DOMAIN", "phasebased.net").strip()
REPO = "https://github.com/msitarzewski/phase"
# Repository-only specs and operator guides (docs/, not mirrored into site/help).
# Shared by the footer, the docs hub cards, and llms.txt / llms-full.txt.
REPO_GUIDES = [
    (
        f"{REPO}/blob/main/docs/RECEIPT-SPEC.md",
        "Receipt Specification",
        "Receipt Spec",
        "SignedReceipt v1 wire format, signed bytes, LUCID binding checks, a verifiable test vector, "
        "and the Proven / Not Proven verification matrix.",
    ),
    (
        f"{REPO}/blob/main/docs/community-infrastructure.md",
        "Run a Community Relay or Web Gateway",
        "Run a Relay or Gateway",
        "Operator guide for independent Community Relays and mirrored Public Web Gateways: "
        "hardened systemd unit, Caddy TLS with unbuffered SSE, identity-key backup, and zero-PII practice.",
    ),
]

OVERVIEW_MENU = [
    ("index.html", "Overview", "Phase & LUCID AI"),
    ("lumen.html", "LUMEN", "Images · Preview"),
    ("plasm.html", "PLASM", "Shared Compute"),
]
NAV = [
    ("research.html", "Research"),
]
FOOTER_COLUMNS = [
    (
        "Products",
        [
            ("index.html", "Overview"),
            ("releases.html", "Get LUCID"),
            ("lumen.html", "LUMEN"),
            ("plasm.html", "PLASM"),
        ],
    ),
    (
        "Explore",
        [
            ("why.html", "Why Phase"),
            ("research.html", "Research"),
            ("research.html#phase-boot", "Phase Boot"),
            ("security.html", "Security & Trust"),
        ],
    ),
    (
        "Developers",
        [
            ("help/index.html", "Documentation"),
            ("help/http-api.html", "HTTP API"),
            ("help/protocols.html", "Network Protocols"),
            *[(url, short) for url, _, short, _ in REPO_GUIDES],
            ("llms.txt", "llms.txt"),
            ("llms-full.txt", "llms-full.txt"),
            (REPO, "Source on GitHub"),
        ],
    ),
]
DOCUMENTATION_RANGES = (
    "192.0.2.",
    "198.51.100.",
    "203.0.113.",
    "127.0.0.1",
    "0.0.0.0",
    "255.255.255.",
    "1.1.1.1",
)
OPSEC_PATTERNS = [
    (r"/Users/[A-Za-z0-9._-]+", "local macOS user path"),
    (r"100\.(6[4-9]|[7-9]\d|1[01]\d|12[0-7])\.\d+\.\d+", "CGNAT/Tailscale IP"),
    (r"192\.168\.\d+\.\d+", "RFC 1918 LAN IP"),
]
# Zero-knowledge handoff pages carry a secret in the URL #fragment, which browsers never send
# to the server. Each is built at /<name>.html and /<name>/index.html so both /join#… and
# /join.html#… resolve on GitHub Pages, is left out of the sitemap and llms files, and ships
# no-referrer, noindex, and a Content-Security-Policy that pins its inline code by hash.
HANDOFF_PAGES = {"join.html"}
HANDOFF_FORBIDDEN_JS = re.compile(
    r"\b(innerHTML|outerHTML|insertAdjacentHTML|document\.write|eval\s*\(|new\s+Function)"
)

errors = []


def fail(message: str) -> None:
    errors.append(message)


def front_matter(text: str):
    match = re.match(r"\s*<!--(.*?)-->", text, re.S)
    meta = {}
    if match:
        for line in match.group(1).strip().splitlines():
            key, _, value = line.partition(":")
            meta[key.strip()] = value.strip()
        text = text[match.end():]
    return meta, text


def pandoc(markdown_text: str) -> str:
    return subprocess.run(
        ["pandoc", "--from=gfm+alerts", "--to=html5", "--wrap=none"],
        input=markdown_text,
        check=True,
        capture_output=True,
        text=True,
    ).stdout


def plain(fragment: str) -> str:
    fragment = re.sub(r'<a class="anchor"[^>]*>#</a>', "", fragment)
    text = re.sub(r"<[^>]+>", " ", fragment)
    return re.sub(r"\s+", " ", html.unescape(text)).strip()


def nav_html(current: str, root: str) -> str:
    overview_targets = {target for target, _, _ in OVERVIEW_MENU}
    overview_here = ' aria-current="page"' if current in overview_targets else ""
    caret = (
        '<svg class="nav-caret" width="12" height="12" viewBox="0 0 24 24" fill="none" '
        'stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" '
        'aria-hidden="true"><path d="m6 9 6 6 6-6"/></svg>'
    )
    sub_items = []
    for target, label, subtitle in OVERVIEW_MENU:
        here = ' aria-current="page"' if target == current else ""
        sub_items.append(
            f'          <a href="{root}{target}" role="menuitem"{here}>'
            f'<strong>{html.escape(label)}</strong><span>{html.escape(subtitle)}</span></a>'
        )
    items = [
        '      <div class="nav-dropdown" data-nav-dropdown>',
        f'        <button class="nav-trigger" type="button" aria-expanded="false" aria-haspopup="menu"{overview_here}>Overview {caret}</button>',
        '        <div class="nav-submenu" role="menu">',
        *sub_items,
        '        </div>',
        '      </div>',
    ]
    for target, label in NAV:
        here = ' aria-current="page"' if target == current else ""
        items.append(f'      <a href="{root}{target}"{here}>{html.escape(label)}</a>')
    return "\n".join(items)


def footer_html(root: str) -> str:
    cols = []
    for heading, entries in FOOTER_COLUMNS:
        items = []
        for target, label in entries:
            href = target if target.startswith("http") else root + target
            items.append(f'          <li><a href="{href}">{html.escape(label)}</a></li>')
        cols.append(
            '      <div class="footer-col">\n'
            f'        <h3>{html.escape(heading)}</h3>\n'
            '        <ul>\n'
            + "\n".join(items)
            + "\n        </ul>\n"
            "      </div>"
        )
    return "\n".join(cols)


def csp_hashes(page: str, tag: str) -> str:
    """CSP source list pinning every attribute-less inline <script> or <style> block by SHA-256."""
    blocks = re.findall(rf"<{tag}>(.*?)</{tag}>", page, re.S)
    return " ".join(
        "'sha256-" + base64.b64encode(hashlib.sha256(block.encode()).digest()).decode() + "'"
        for block in blocks
    )


def harden_handoff(page: str, output: str) -> str:
    """Add no-referrer, noindex, and a hash-pinned CSP to a zero-knowledge handoff page."""
    for script in re.findall(r"<script>(.*?)</script>", page, re.S):
        sink = HANDOFF_FORBIDDEN_JS.search(script)
        if sink:
            fail(f"{output}: handoff page inline script uses forbidden sink '{sink.group(1)}'")
    for src in re.findall(r'<script\b[^>]*\bsrc="([^"]+)"', page):
        if re.match(r"[a-z]+:|//", src):
            fail(f"{output}: handoff page loads off-site script {src}")
    csp = (
        "default-src 'none'; "
        f"script-src 'self' {csp_hashes(page, 'script')}; "
        f"style-src 'self' {csp_hashes(page, 'style')}; "
        "img-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'"
    )
    head = (
        f'<meta http-equiv="Content-Security-Policy" content="{csp}">\n'
        '<meta name="referrer" content="no-referrer">\n'
        '<meta name="robots" content="noindex">'
    )
    marker = '<meta charset="utf-8">'
    if marker not in page:
        fail(f"{output}: layout has no {marker} to anchor handoff security headers")
        return page
    return page.replace(marker, f"{marker}\n{head}", 1)


def render(
    layout: str,
    output: str,
    *,
    title: str,
    description: str,
    body: str,
    og_type: str = "website",
    jsonld=None,
    canonical: str | None = None,
    handoff: bool = False,
) -> str:
    depth = output.count("/")
    root = "../" * depth
    canonical = canonical or BASE_URL + ("" if output == "index.html" else output)
    graph = jsonld or {
        "@context": "https://schema.org",
        "@type": "WebPage",
        "name": title,
        "description": description,
        "url": canonical,
    }
    page = (
        layout.replace("{{title}}", html.escape(title))
        .replace("{{og_title}}", html.escape(title))
        .replace("{{description}}", html.escape(description, quote=True))
        .replace("{{canonical}}", canonical)
        .replace("{{base_url}}", BASE_URL)
        .replace("{{og_type}}", og_type)
        .replace("{{jsonld}}", json.dumps(graph, ensure_ascii=False).replace("</", "<\\/"))
        .replace("{{nav}}", nav_html(output, root))
        .replace("{{footer}}", footer_html(root))
        .replace("{{body}}", body)
        .replace("{{root}}", root)
    )
    if handoff:
        page = harden_handoff(page, output)
    path = OUT / output
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(page)
    return page


def link_help(fragment: str) -> str:
    """Convert intra-help `.md` links to `.html` and attach section anchors to h2/h3."""
    fragment = re.sub(
        r'href="([a-z0-9-]+)\.md(#[^"]*)?"',
        lambda m: f'href="{m.group(1)}.html{m.group(2) or ""}"',
        fragment,
    )
    fragment = re.sub(
        r'<(h[23]) id="([^"]+)">(.*?)</\1>',
        lambda m: f'<{m.group(1)} id="{m.group(2)}">{m.group(3)}<a class="anchor" href="#{m.group(2)}" aria-label="Link to this section">#</a></{m.group(1)}>',
        fragment,
    )
    return fragment


def build_help(layout: str, registry: dict):
    pages = [(group["name"], page) for group in registry["groups"] for page in group["pages"]]
    slugs = [page["slug"] for _, page in pages]
    on_disk = {p.stem for p in (SITE / "help").glob("*.md")}
    for missing in sorted(set(slugs) - on_disk):
        fail(f"help: registry names '{missing}', which has no site/help/{missing}.md")
    for extra in sorted(on_disk - set(slugs)):
        fail(f"help: site/help/{extra}.md is not in site/help/registry.json")

    index = []
    built_pages = []
    sidebar_groups = []
    for group in registry["groups"]:
        items = "".join(
            f'<li><a href="{{ROOTH}}{p["slug"]}.html" data-slug="{p["slug"]}">{html.escape(p["title"])}</a></li>'
            for p in group["pages"]
        )
        sidebar_groups.append(f'<h4>{html.escape(group["name"])}</h4><ul>{items}</ul>')
    sidebar = "".join(sidebar_groups)

    help_out = OUT / "help"
    help_out.mkdir(parents=True, exist_ok=True)

    for position, (group, page) in enumerate(pages):
        slug = page["slug"]
        source = SITE / "help" / f"{slug}.md"
        if not source.exists():
            continue
        text = source.read_text()
        heading = re.match(r"#\s+(.+)", text)
        if not heading or heading.group(1).strip() != page["title"]:
            found = heading.group(1).strip() if heading else "<none>"
            fail(f"help/{slug}: leading H1 '{found}' differs from registry title '{page['title']}'")

        # Publish pure raw Markdown mirror for AI agents and crawlers
        (help_out / f"{slug}.md").write_text(text)
        built_pages.append((group, page, text))

        body = link_help(pandoc(text))

        for section in re.split(r"(?=<h2 id=)", body):
            match = re.match(r'<h2 id="([^"]+)">(.*?)<a class="anchor"', section)
            entry = {"title": page["title"], "group": group, "body": plain(section)[:2000]}
            if match:
                entry.update(heading=plain(match.group(2)), url=f"help/{slug}.html#{match.group(1)}")
            else:
                entry.update(url=f"help/{slug}.html")
            index.append(entry)

        previous = pages[position - 1][1] if position > 0 else None
        following = pages[position + 1][1] if position + 1 < len(pages) else None
        pager = '<nav class="pager" aria-label="Previous and next">'
        pager += (
            f'<a class="prev" href="{previous["slug"]}.html"><span>← Previous</span>{html.escape(previous["title"])}</a>'
            if previous
            else "<span></span>"
        )
        pager += (
            f'<a class="next" href="{following["slug"]}.html"><span>Next →</span>{html.escape(following["title"])}</a>'
            if following
            else ""
        )
        pager += "</nav>"

        side = sidebar.replace("{ROOTH}", "").replace(
            f'data-slug="{slug}"', f'data-slug="{slug}" aria-current="page"'
        )
        main = (
            f'<div class="docs"><aside class="sidebar" aria-label="Documentation">{side}</aside>'
            f'<main class="doc" id="content">'
            f'<details class="mobile-nav"><summary>Browse documentation</summary>'
            f'<div class="sidebar-body sidebar" style="display:block;position:static;height:auto;width:auto">{side}</div></details>'
            f'<div class="crumbs"><a href="index.html">Docs</a> / {html.escape(group)}</div>'
            f'<article class="prose">{body}</article><hr class="rule">{pager}'
            f'<p class="contrib">Written directly from the Phase, LUCID, LUMEN &amp; PLASM source code. '
            f'<a href="{slug}.md">Raw Markdown</a> · '
            f'<a href="{REPO}/blob/main/site/help/{slug}.md">Edit or report an inaccuracy on GitHub</a>.</p>'
            f"</main></div>"
        )
        jsonld = {
            "@context": "https://schema.org",
            "@graph": [
                {
                    "@type": "TechArticle",
                    "headline": page["title"],
                    "description": page["summary"],
                    "url": f"{BASE_URL}help/{slug}.html",
                    "inLanguage": "en",
                    "about": {
                        "@type": "SoftwareApplication",
                        "name": "Phase (LUCID · LUMEN · PLASM)",
                        "operatingSystem": "macOS, Windows, Linux",
                        "applicationCategory": "DeveloperApplication",
                    },
                },
                {
                    "@type": "BreadcrumbList",
                    "itemListElement": [
                        {"@type": "ListItem", "position": 1, "name": "Docs", "item": f"{BASE_URL}help/"},
                        {"@type": "ListItem", "position": 2, "name": page["title"], "item": f"{BASE_URL}help/{slug}.html"},
                    ],
                },
            ],
        }
        render(
            layout,
            f"help/{slug}.html",
            title=f'{page["title"]} · Phase Docs',
            description=page["summary"],
            body=main,
            og_type="article",
            jsonld=jsonld,
        )

    hub = [
        '<div class="docs"><aside class="sidebar" aria-label="Documentation">' + sidebar.replace("{ROOTH}", "") + "</aside>",
        '<main class="doc prose" id="content"><h1>Docs &amp; Technical Reference</h1>'
        '<p class="doc-summary">Plain-English setup guides at the top; full HTTP API, CLI, libp2p protocol, LUMEN, and PLASM specifications underneath. '
        'Press <kbd>⌘K</kbd> or <kbd>/</kbd> to search every section, or fetch raw Markdown via <a href="../llms.txt">llms.txt</a> and <a href="../llms-full.txt">llms-full.txt</a>.</p>',
    ]
    for group in registry["groups"]:
        hub.append(f'<div class="hub-group"><h2>{html.escape(group["name"])}</h2><div class="grid">')
        for p in group["pages"]:
            hub.append(
                f'<a class="card" href="{p["slug"]}.html">'
                f'<h3>{html.escape(p["title"])}</h3>'
                f'<p>{html.escape(p["summary"])}</p></a>'
            )
        hub.append("</div></div>")
    hub.append('<div class="hub-group"><h2>Specifications &amp; Operator Guides</h2><div class="grid">')
    for url, title, _, summary in REPO_GUIDES:
        hub.append(
            f'<a class="card" href="{url}">'
            f"<h3>{html.escape(title)}</h3>"
            f"<p>{html.escape(summary)}</p></a>"
        )
    hub.append("</div></div>")
    hub.append("</main></div>")
    render(
        layout,
        "help/index.html",
        title="Docs & Reference · Phase",
        description="Setup tutorials, operator policy, GPU pooling, LUMEN image generation, PLASM WebAssembly compute, HTTP APIs, CLI flags, and Phase libp2p protocol specs.",
        body="".join(hub),
    )
    (help_out / "search-index.json").write_text(json.dumps(index, ensure_ascii=False))
    return built_pages


def llms_core_sections() -> list[str]:
    """Canonical machine-readable facts shared by /llms.txt and /llms-full.txt."""
    return [
        "# Phase — Open Verifiable Peer-to-Peer Compute (LUCID · LUMEN · PLASM)",
        "",
        "> Phase is an open, workload-neutral peer-to-peer verifiable compute substrate (Apache-2.0) with no accounts, no billing, and no vendor lock-in. It drives three cross-platform flagships running across macOS, Windows, and Linux from day one: LUCID (private, peer-to-peer AI inference and GPU pooling, AGPL-3.0-or-later), LUMEN (decentralized image generation and editing, in active qualification/preview), and PLASM (globally distributed, sandboxed WebAssembly compute, Apache-2.0).",
        "",
        "## Architecture & Workloads",
        "",
        "- **Phase Substrate** (`Apache-2.0`, `#![deny(unsafe_code)]`, Rust edition 2021 / MSRV 1.89): Six publishable crates — `phase-identity` (persistent `0600` Ed25519 keys & PeerId binding), `phase-net` (`libp2p 0.57`, QUIC/TCP, Kademlia DHT, Circuit Relay v2, DCUtR, AutoNAT, optional fail-closed Tor SOCKS5), `phase-manifest` (generic `SignedManifest<T>` with Ed25519 `verify_strict` + weak-key rejection), `phase-receipt` (generic `SignedReceipt<T>` with `verify_strict`), `phase-protocol` (`Worker` trait, `JobSpec` including `Wasm`/`Inference`/`Embedding`/`ImageGen`, streaming `CommitmentAccumulator`), and `phase-artifact-server` (content-addressed HTTP Range server). The substrate is strictly workload-neutral; model, token, diffusion, and Ollama specifics stay out of `phase-*` crates.",
        "- **LUCID** (`AGPL-3.0-or-later`, `crates/lucidd` + `apps/lucid-desktop` Tauri v2 / Svelte 5): Primary managed engine, Desktop app, and live hosted zero-login Web Chat (`https://chat.phasebased.net/` & `https://eu.chat.phasebased.net/`) for personal, Trusted-Circle, and opt-in Public Community Pool AI inference. Offers one-click SHA-256-verified Starter Text & Vision GGUF downloads (`starter_models.rs`), opt-in **Discover for me** read-only local engine & GGUF auto-discovery, zero-copy APFS/reflink imports, runs open-weight GGUF and Apple Silicon MLX models locally or pooled across invited peers (`llama.cpp b13526` with Mistral 5 Nano + non-breaking `b12977` legacy compatibility, Discrete Slice Quorum, Pinned Keep-Warm `pinned_cluster_models`, `slice-cache-v2` wire deduplication, `/phase/shard-rpc/2.0.0`, native Windows Job Object RPC supervision), provides drop-in Ollama (`/api/*`) and OpenAI (`/v1/*`) APIs, stateless 12-language Public Web Chat Gateways (`--web-gateway-listen` with SSE `/api/gateway/events`, `Auto` server-side load balancer, `Verify` independent cross-model fact-check audit, 283 Agency Agents `$typeahead`, opt-in CSP-isolated WebGPU co-pilot + Gradium Phonon 31M voice, SSRF-hardened opt-in `web_search`/`web_fetch` + BYOK Brave/Tavily keys, and opt-in browser IndexedDB history), Chat context management (`/compact`, live token gauge, `1K–16K` local / `8192` remote reply limits), Multimodal Vision, full MCP `2026-07-28` host (OAuth 2.1 PKCE/PRM/CIMD/DCR, Resources, Prompts, interactive MRTR Elicitation, Chromium/Edge auto-launcher, optional SHA-256-pinned managed Node.js `v24.23.0` LTS), compact Pin-able Activity Monitor with round-trip time charting, verified Phase Boot USB creator (**File → Create Boot Image…**), and native Tor SOCKS5 / v3 `.onion` (`tor-identity.key`) + TailsOS mode. Consuming capacity never requires contributing capacity; providing any workload is explicitly opt-in, workload-scoped, default-deny, and immediately preemptable (`Local > Trusted Circle > Public Pool`).",
        "- **LUMEN** (`crates/lumend`, shipping opt-in in `v0.3.10`): Decentralized, verifiable image generation and editing workload built on Phase (embedded in `lucidd` with default `share_images = false` while retaining the standalone `lumend` executable). Includes compile-time SHA-256-pinned managed `sd-cli` runtime distribution (`managed-runtimes.json`: 3 distributions / 70 verified member digests) and one-click SHA-256-verified downloads inside LUCID Desktop's unified `Models (Text | Images)` modal for `SD 1.5` (3.97 GiB), `FLUX.3 Klein` (6.35 GiB, txt2img + PNG reference editing), and `Qwen-Image 2.1 Turbo` (9.34 GiB), plus leased GPU diffusion (`/phase/shard-rpc/leased/1.0.0`, `SlotQueue::acquire_preempting_public`).",
        "- **PLASM** (`Apache-2.0`, `crates/plasm`, `#![deny(unsafe_code)]`): Reference WebAssembly compute node (`plasmd` daemon with `plasmd compute`, `plasmd circle`, `plasmd serve`, and `WasmtimeWorker` on Wasmtime 36 LTS `36.0.25` + `phase-discover`, `phase-verify`, `phase-fetch` boot helpers), also embedded in `lucidd` with default-deny Trusted Circle WASM sharing (`share_wasm = false`, workload-scoped peer grants, pre-approved local CID allowlist, revocation-aware output publication, Ed25519 `verify_strict` receipts, independent CPU pool, and Tor/unidentified-Linux/Windows fail-closed guards; verified 7/7 live across two physical Macs via `scripts/plasm-circle-two-host.sh`).",
        "- **Phase Boot** (`boot/`, live signed US/EU mirrors at `https://boot.phasebased.net` & `https://eu.boot.phasebased.net` + one-click verified USB creator in LUCID Desktop `v0.3.10`): Portable, read-only RAM-backed Debian 13 operating environment using an offline Ed25519 root → delegated release key chain, 2-of-2 signed `/v1/time` UTC quorum, RAM-only Wi-Fi TUI across `kexec`, and an interactive LUCID Console TUI (live-verified on physical x86_64 UEFI hardware with 0 internal disk writes; Secure Boot UKI signing enrollment and bare-metal ARM64 remain active tracks).",
        "",
        "## Cross-Platform Support (Day One)",
        "",
        "- **macOS Apple Silicon (`aarch64`)**: Apple Developer ID notarized & stapled Desktop installer (`LUCID_0.3.10_aarch64.dmg`) + CLI (`scripts/install-lucid.sh --app` or CLI-only). GPU backends: Apple Silicon Metal (`llama.cpp b13526` / legacy `b12977`) and native `MLX`.",
        "- **macOS Intel (`x86_64`)**: Apple Developer ID notarized & stapled Consumer-First Desktop installer (`LUCID_0.3.10_x64.dmg`) + CLI (`scripts/install-lucid.sh --app` auto-detects architecture) for Chat, Trusted Circle, and Public Pool access.",
        "- **Windows (`x86_64`)**: Azure Artifact Signed per-user Desktop installer (`LUCID-0.3.10-x86_64-pc-windows-msvc-setup.exe`, zero UAC prompt, registers `lucid://` & `.lucidinvite`) + PowerShell CLI (`scripts/install-lucid.ps1`, compatible with Windows PowerShell 5.1 & PowerShell 7). GPU backends: NVIDIA CUDA and AMD Radeon / Intel Arc Vulkan with native Win32 Job Object RPC supervision.",
        "- **Linux (`x86_64` & `aarch64`)**: Desktop `.deb` packages + baseline `x86-64` CLI tarball (zero AVX2/BMI2 requirements; verified on 2012 Ivy Bridge) via `scripts/install-lucid.sh`. GPU backends: NVIDIA CUDA, AMD ROCm, Vulkan, and CPU. Unprivileged Cloud Relay (+ opt-in Web Gateway & Phase Boot mirror) setup via `scripts/setup-cloud-relay.sh`.",
        "- **Release Integrity**: Every GitHub Release publishes a unified `SHA256SUMS.txt` verified fail-closed before unpacking; in-app Software Updates and `lucidd update` verify SHA-256 and OS signatures.",
        "",
        "## Current Maturity & Verification Boundaries",
        "",
        "- **Shipping today (`v0.3.10` stable — Apple-notarized Apple Silicon & Intel Mac, Azure-signed Windows, verified Linux, dual-region US+EU relays, 12-language Web Chat Gateways & live signed Phase Boot mirrors)**: All 6 Phase substrate crates, `plasm` (`plasmd`, Wasmtime `36.0.25`), `lumend` + `lucidd` multi-workload integration, `llama.cpp b13526` (Mistral 5 Nano + legacy `b12977`), Pinned Keep-Warm, opt-in Discover for me, full MCP `2026-07-28` (OAuth 2.1, Resources, Prompts, MRTR), Capability Mesh & bridged studios, Phase B4 ephemeral Public Pool transport, 12-language Web Chat Gateways (`https://chat.phasebased.net/` & `https://eu.chat.phasebased.net/` with `Auto` balancer, `Verify` cross-model audit, `$agent` typeahead, opt-in WebGPU co-pilot & Phonon 31M voice), live signed Phase Boot mirrors (`https://boot.phasebased.net` & `https://eu.boot.phasebased.net`) + Desktop verified USB creator, multi-model adversarial security hardening (3 independent frontier model families, **1,450+ passing automated tests** across workspace + Desktop, 0 failures), and LUCID Desktop + CLI across macOS, Windows, and Linux.",
        "- **Active post-`v0.3.10` qualification tracks**: Cross-gateway load heartbeats; native Windows & Linux LUMEN ACL qualification; Phase Boot Secure Boot UKI signing enrollment & bare-metal ARM64 qualification; independent correctness-evidence validator seam; Tier-2 `UntrustedSpotChecked` sharding (fail-closed); Linux ARM64 VM qualification.",
        "- **Exact cryptographic guarantees**: Signed Ed25519 receipts (`SignedReceipt` + streaming `CommitmentAccumulator` replay) prove **attributable transcript integrity** — that a specific `PeerId` signed the exact streamed bytes for a `SignedManifest`.",
        "- **Explicit non-claims & privacy limits**: Receipts do **not** prove absence of hidden weight quantization, model substitution, or hardware TEE/enclave isolation. Serving peers see plaintext prompts; callers requiring strict local secrecy must run locally (`X-Lucid-Local-Only: true`). Tier-1 Trusted-Circle GPU pooling carries SSH-equivalent trust among explicitly invited peers.",
        "",
        "## Key Endpoints & Wire Protocols",
        "",
        "- **Local Loopback HTTP API**: `http://127.0.0.1:11435` (LUCID Desktop managed daemon default) or `http://127.0.0.1:11434` (standalone `lucidd` CLI default). Loopback-only by default.",
        "- **Ollama-Compatible Endpoints**: `/api/chat`, `/api/generate`, `/api/embed`, `/api/tags`, `/api/show`, `/api/ps`, `/api/version`.",
        "- **OpenAI-Compatible Endpoints**: `/v1/chat/completions` (streaming + native tool calling + vision), `/v1/embeddings`, `/v1/models`.",
        "- **Control, Telemetry & Web Gateway APIs**: Bearer-authenticated `/api/lucid/*` (status, cluster rebalance & telemetry, peers, invites, policy, starter/image model downloads), loopback PII-free `/api/lucid/public-pool-stats`, `X-Lucid-Public-Only` / `X-Lucid-No-Public-Fallback` / `X-Lucid-Route` / `X-Lucid-Verification` / `X-Lucid-Trust-Label` headers, and optional stateless `/api/gateway/{health,models,chat}` web chat gateway.",
        "- **MCP & Local Tools**: Visual Stdio MCP host implementing MCP `2026-07-28`, receipt-verified inline Tool Approval Cards, built-in Tor `.onion` DuckDuckGo Search & Fetch, Chromium/Edge CDP browser auto-launcher, and optional compile-time SHA-256-pinned Node.js `v24.23.0` LTS (disabled in Tor mode).",
        "- **Phase libp2p Wire Protocols** (Noise-encrypted over QUIC, TCP, Circuit Relay v2, DCUtR, or fail-closed Tor SOCKS5): `/phase/reachability/1.0.0`, `/phase/job-offer/1.0.0`, `/phase/job-relay/1.0.0`, `/phase/job-relay/2.0.0`, `/phase/blob/1.0.0`, `/phase/capacity-offer/1.0.0`, `/phase/shard-stage/1.0.0`, `/phase/shard-rpc/1.0.0`, `/phase/shard-rpc/2.0.0`, `/phase/shard-hydrate/1.0.0`.",
        "",
        "## Specifications & Operator Guides",
        "",
        *[f"- [{title}]({url}): {summary}" for url, title, _, summary in REPO_GUIDES],
    ]


def build_llms_files(outputs: list, help_pages: list) -> None:
    """Write /llms.txt (llmstxt.org index) and /llms-full.txt (complete Markdown bundle)."""
    core = llms_core_sections()

    # /llms.txt
    llms = list(core) + [
        "",
        "## Full Documentation Bundle",
        "",
        f"- [Complete Documentation Bundle (llms-full.txt)]({BASE_URL}llms-full.txt): Single concatenated Markdown file combining canonical architecture/maturity facts, top-level page summaries, and the full raw Markdown of every documentation guide and protocol specification.",
        "",
        "## Top-Level Pages",
        "",
    ]
    for o, title, desc in outputs:
        url = BASE_URL + ("" if o == "index.html" else o)
        llms.append(f"- [{title}]({url}): {desc}")
    llms.append(
        f"- [Docs & Technical Reference]({BASE_URL}help/): Searchable hub for all guides, API references, LUMEN, PLASM, and Phase wire protocols."
    )

    llms += [
        "",
        "## Documentation (Raw Markdown & HTML)",
        "",
        "Each link below points directly to its pure raw Markdown mirror (`.md`) for zero-chrome ingestion; replace `.md` with `.html` for the rendered web page.",
    ]
    group_name = None
    for name, page, _ in help_pages:
        if name != group_name:
            llms += ["", f"### {name}", ""]
            group_name = name
        slug = page["slug"]
        llms.append(
            f"- [{page['title']}]({BASE_URL}help/{slug}.md): {page['summary']} (HTML: {BASE_URL}help/{slug}.html)"
        )
    (OUT / "llms.txt").write_text("\n".join(llms) + "\n")

    # /llms-full.txt
    full = list(core) + [
        "",
        "## Top-Level Page Summaries",
        "",
    ]
    for o, title, desc in outputs:
        url = BASE_URL + ("" if o == "index.html" else o)
        full += [
            f"### {title}",
            f"URL: {url}",
            "",
            desc,
            "",
        ]

    full += [
        "## Complete Technical Documentation (Raw Markdown)",
        "",
        "Ordered by `site/help/registry.json`.",
        "",
    ]
    for name, page, raw_md in help_pages:
        slug = page["slug"]
        full += [
            "---",
            "",
            f"Source: {BASE_URL}help/{slug}.md",
            f"HTML: {BASE_URL}help/{slug}.html",
            f"Section: {name}",
            "",
            raw_md.strip(),
            "",
        ]
    (OUT / "llms-full.txt").write_text("\n".join(full) + "\n")


def check_links() -> None:
    """Every internal href resolves to a built file, and every #anchor matches an id."""
    ids = {}
    for page in OUT.rglob("*.html"):
        ids[page] = set(re.findall(r'id="([^"]+)"', page.read_text()))
    for page in OUT.rglob("*.html"):
        for href in re.findall(r'href="([^"]+)"', page.read_text()):
            if re.match(r"[a-z]+:|//", href) or href.startswith("mailto:"):
                continue
            target, _, anchor = href.partition("#")
            path = (page.parent / target).resolve() if target else page
            if target.endswith("/"):
                path = path / "index.html"
            if not path.exists():
                fail(f"{page.relative_to(OUT)}: broken link -> {href}")
            elif anchor and path.suffix == ".html" and anchor not in ids.get(path, set()):
                fail(f"{page.relative_to(OUT)}: missing anchor #{anchor} in {target or 'same page'}")


def check_addresses_and_opsec() -> None:
    """Fail if non-documentation IPv4s or private local identifiers appear in built pages or Markdown/LLM artifacts."""
    targets = sorted(
        list(OUT.rglob("*.html"))
        + list(OUT.rglob("*.md"))
        + [p for p in (OUT / "llms.txt", OUT / "llms-full.txt") if p.exists()]
    )
    for page in targets:
        raw = page.read_text()
        text = plain(raw) if page.suffix == ".html" else raw
        for address in re.findall(r"(?<![\d.])(\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3})(?![\d.])", text):
            # Ignore semantic version strings like 10.0.28000.2705 (segments > 255)
            octets = [int(x) for x in address.split(".")]
            if any(o > 255 for o in octets):
                continue
            if not address.startswith(DOCUMENTATION_RANGES):
                fail(f"{page.relative_to(OUT)}: IPv4 address {address} is outside RFC 5737 / loopback documentation ranges")
        for pat, label in OPSEC_PATTERNS:
            matches = re.findall(pat, raw, flags=re.IGNORECASE)
            if matches:
                fail(f"{page.relative_to(OUT)}: opsec check flagged {label}: {matches[:3]}")


def main() -> None:
    if OUT.exists():
        shutil.rmtree(OUT)
    OUT.mkdir()
    shutil.copytree(SITE / "static", OUT / "static")
    # The OAuth client ID is the document's exact public URL, outside /static/.
    (OUT / "oauth").mkdir()
    shutil.copyfile(SITE / "static/oauth/lucid-client.json", OUT / "oauth/lucid-client.json")
    (OUT / ".nojekyll").write_text("")
    layout = (SITE / "layout.html").read_text()

    outputs = []
    for fragment in sorted((SITE / "pages").glob("*.html")):
        meta, body = front_matter(fragment.read_text())
        output = fragment.name
        title = meta.get("title", "Phase")
        description = meta.get("description", "")
        if output in HANDOFF_PAGES:
            stem = output.removesuffix(".html")
            for target in (output, f"{stem}/index.html"):
                render(
                    layout,
                    target,
                    title=title,
                    description=description,
                    body=body,
                    canonical=BASE_URL + stem,
                    handoff=True,
                )
            continue
        jsonld = None
        if output == "index.html":
            jsonld = {
                "@context": "https://schema.org",
                "@type": "SoftwareApplication",
                "name": "Phase (LUCID · LUMEN · PLASM)",
                "operatingSystem": "macOS, Windows, Linux",
                "applicationCategory": "DeveloperApplication",
                "description": description,
                "url": BASE_URL,
                "license": "https://www.apache.org/licenses/LICENSE-2.0",
            }
        render(layout, output, title=title, description=description, body=body, jsonld=jsonld)
        outputs.append((output, title, description))

    registry = json.loads((SITE / "help" / "registry.json").read_text())
    help_pages = build_help(layout, registry)

    build_llms_files(outputs, help_pages)

    urls = (
        [BASE_URL]
        + [BASE_URL + o for o, _, _ in outputs if o != "index.html"]
        + [BASE_URL + "help/"]
        + [f"{BASE_URL}help/{p['slug']}.html" for _, p, _ in help_pages]
        + [BASE_URL + "llms.txt", BASE_URL + "llms-full.txt"]
    )
    today = date.today().isoformat()
    (OUT / "sitemap.xml").write_text(
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n'
        + "".join(f"  <url><loc>{u}</loc><lastmod>{today}</lastmod></url>\n" for u in urls)
        + "</urlset>\n"
    )
    (OUT / "robots.txt").write_text(f"User-agent: *\nAllow: /\nSitemap: {BASE_URL}sitemap.xml\n")
    if CUSTOM_DOMAIN:
        (OUT / "CNAME").write_text(f"{CUSTOM_DOMAIN}\n")

    check_links()
    check_addresses_and_opsec()
    if errors:
        print("build_site: the site was NOT built:", file=sys.stderr)
        for message in errors:
            print(f"  - {message}", file=sys.stderr)
        shutil.rmtree(OUT)
        sys.exit(1)

    print(
        f"build_site: {len(outputs)} top-level pages, {len(help_pages)} docs (+ raw .md mirrors), "
        f"llms.txt & llms-full.txt -> {OUT.relative_to(ROOT)}/"
    )


if __name__ == "__main__":
    main()
