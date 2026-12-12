#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Snapshot and deterministically distill msitarzewski/agency-agents for LUCID.

Generates a compact, safety-linted catalog pinned to an exact Git commit SHA:
  - crates/lucidd/assets/agency_agents.json
  - apps/lucid-desktop/src/lib/generated/agencyAgents.json

Usage:
  python3 scripts/sync-agency-agents.py                    # Sync if upstream main changed
  python3 scripts/sync-agency-agents.py --commit <sha>     # Pin exact commit SHA
  python3 scripts/sync-agency-agents.py --local-dir <dir>  # Build from a local checkout
  python3 scripts/sync-agency-agents.py --check            # Verify committed catalogs match & pass lint
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import sys
import tarfile
import tempfile
import urllib.request
from pathlib import Path
from typing import Any

REPO_OWNER = "msitarzewski"
REPO_NAME = "agency-agents"
REPO_URL = f"https://github.com/{REPO_OWNER}/{REPO_NAME}"

ROOT = Path(__file__).resolve().parent.parent
GATEWAY_OUT = ROOT / "crates" / "lucidd" / "assets" / "agency_agents.json"
DESKTOP_OUT = ROOT / "apps" / "lucid-desktop" / "src" / "lib" / "generated" / "agencyAgents.json"

MAX_SLUG_LEN = 48
MAX_NAME_LEN = 64
MAX_VIBE_LEN = 140
MAX_DESC_LEN = 220
MAX_PROMPT_CHARS = 1200
MIN_PROMPT_CHARS = 100

SLUG_RE = re.compile(r"^[a-z0-9][a-z0-9-]{1,47}$")
HEX_COLOR_RE = re.compile(r"^#[0-9A-Fa-f]{6}$")

# Curated high-utility specialists shown first when the user types bare `$`.
FEATURED_SLUGS = [
    "code-reviewer",
    "software-architect",
    "backend-architect",
    "frontend-developer",
    "reality-checker",
    "appsec-engineer",
    "ux-architect",
    "product-manager",
    "technical-writer",
    "content-creator",
]

# Prompt-boundary / special-token patterns that must never appear in a distilled prompt.
FORBIDDEN_PATTERNS = [
    re.compile(r"<\|[a-z0-9_]+\|>", re.IGNORECASE),
    re.compile(r"</?(?:live_web_results|verified_gateway_helpers|untrusted_web_context|system)\b", re.IGNORECASE),
    re.compile(r"\bignore\s+(?:all\s+)?(?:previous|prior|above)\s+instructions\b", re.IGNORECASE),
    re.compile(r"\bexfiltrate\b", re.IGNORECASE),
    re.compile(r"\b(?:curl|wget)\s+https?://", re.IGNORECASE),
]

# Strip Unicode emoji / dingbat / pictograph characters so LUCID's no-emoji chrome stays clean.
EMOJI_RE = re.compile(
    "["
    "\U0001F300-\U0001FAFF"
    "\U00002600-\U000027BF"
    "\U0000FE00-\U0000FE0F"
    "\U0000200D"
    "\U000020E3"
    "]+",
    flags=re.UNICODE,
)

# Priority order of markdown section headings when distilling an agent.
SECTION_PRIORITY = [
    ("mission", re.compile(r"\b(core mission|mission|primary objective|purpose)\b", re.IGNORECASE)),
    ("rules", re.compile(r"\b(critical rules|rules|operating principles|core principles|guardrails|non-negotiables|standards)\b", re.IGNORECASE)),
    ("workflow", re.compile(r"\b(workflow|process|methodology|approach|capabilities|how you work|checklist)\b", re.IGNORECASE)),
    ("style", re.compile(r"\b(communication style|tone|style|deliverables|output)\b", re.IGNORECASE)),
]


def strip_emoji(text: str) -> str:
    cleaned = EMOJI_RE.sub("", text)
    cleaned = re.sub(r"[ \t]{2,}", " ", cleaned)
    return cleaned.strip()


def clean_inline_md(text: str) -> str:
    text = strip_emoji(text)
    # Remove markdown links keeping label: [label](url) -> label
    text = re.sub(r"\[([^\]]+)\]\([^)]+\)", r"\1", text)
    # Strip bold/italic/backtick markers gently
    text = text.replace("**", "").replace("__", "")
    # Collapse whitespace
    text = re.sub(r"\s+", " ", text).strip()
    return text


def parse_frontmatter(raw: str) -> tuple[dict[str, str], str]:
    raw = raw.replace("\r\n", "\n").lstrip("\ufeff")
    if not raw.startswith("---\n"):
        return {}, raw
    end = raw.find("\n---", 4)
    if end == -1:
        return {}, raw
    fm_block = raw[4:end]
    body = raw[end + 4 :].lstrip("\n")
    meta: dict[str, str] = {}
    for line in fm_block.splitlines():
        if ":" not in line or line.startswith((" ", "\t", "#")):
            continue
        k, v = line.split(":", 1)
        key = k.strip().lower()
        val = v.strip()
        if len(val) >= 2 and val[0] == val[-1] and val[0] in ("'", '"'):
            val = val[1:-1]
        meta[key] = val
    return meta, body


def strip_fenced_blocks(body: str) -> str:
    lines: list[str] = []
    in_fence = False
    for line in body.splitlines():
        stripped = line.lstrip()
        if stripped.startswith("```") or stripped.startswith("~~~"):
            in_fence = not in_fence
            continue
        if not in_fence:
            lines.append(line)
    return "\n".join(lines)


def split_sections(body: str) -> tuple[str, list[tuple[str, list[str]]]]:
    intro_lines: list[str] = []
    sections: list[tuple[str, list[str]]] = []
    cur_heading: str | None = None
    cur_lines: list[str] = []

    for line in body.splitlines():
        m = re.match(r"^(#{1,3})\s+(.+?)\s*$", line)
        if m:
            level = len(m.group(1))
            heading = clean_inline_md(m.group(2))
            if level == 1 and cur_heading is None:
                continue
            if cur_heading is not None:
                sections.append((cur_heading, cur_lines))
            cur_heading = heading
            cur_lines = []
        else:
            if cur_heading is None:
                intro_lines.append(line)
            else:
                cur_lines.append(line)

    if cur_heading is not None:
        sections.append((cur_heading, cur_lines))

    intro = " ".join(
        clean_inline_md(l)
        for l in intro_lines
        if l.strip() and not l.strip().startswith("|")
    )
    return intro, sections


def extract_bullets(lines: list[str], max_items: int, max_item_chars: int = 155) -> list[str]:
    out: list[str] = []
    for raw in lines:
        s = raw.strip()
        if not s or s.startswith("|") or s.startswith("---") or s.startswith("#"):
            continue
        m = re.match(r"^(?:[-*+]|\d+[.)])\s+(.+)$", s)
        if m:
            item = clean_inline_md(m.group(1))
        elif not out and len(s) > 25:
            item = clean_inline_md(s)
        else:
            continue
        if len(item) < 8:
            continue
        if len(item) > max_item_chars:
            cut = item[: max_item_chars - 1].rsplit(" ", 1)[0]
            item = (cut if len(cut) > 40 else item[: max_item_chars - 1]).rstrip(".,;:") + "…"
        if item not in out:
            out.append(item)
        if len(out) >= max_items:
            break
    return out


def sanitize_prompt_text(text: str) -> str:
    # Neutralize any XML-like boundary tags that could collide with LUCID gateway tags.
    text = re.sub(
        r"</?(?:live_web_results|verified_gateway_helpers|untrusted_web_context|system)\b[^>]*>",
        "",
        text,
        flags=re.IGNORECASE,
    )
    text = re.sub(r"<\|[a-z0-9_]+\|>", "", text, flags=re.IGNORECASE)
    text = re.sub(r"\bignore\s+(?:all\s+)?(?:previous|prior|above)\s+instructions\b", "", text, flags=re.IGNORECASE)
    text = re.sub(r"[ \t]{2,}", " ", text)
    return text.strip()


def distill_prompt(name: str, description: str, vibe: str, body: str) -> str:
    clean_body = strip_fenced_blocks(body)
    intro, sections = split_sections(clean_body)

    parts: list[str] = []
    if intro and len(intro) >= 24:
        lead = intro
    else:
        lead = f"You are {name}. {description}"
    if len(lead) > 280:
        lead = lead[:279].rsplit(" ", 1)[0].rstrip(".,;:") + "."
    parts.append(lead)

    if vibe and vibe.lower() not in lead.lower():
        parts.append(f"Approach: {vibe}")

    bucket_bullets: dict[str, list[str]] = {}
    used_headings: set[int] = set()
    for bucket, pat in SECTION_PRIORITY:
        collected: list[str] = []
        for idx, (heading, lines) in enumerate(sections):
            if idx in used_headings:
                continue
            if pat.search(heading):
                used_headings.add(idx)
                collected.extend(extract_bullets(lines, max_items=4))
                if len(collected) >= 4:
                    break
        if collected:
            bucket_bullets[bucket] = collected[:4]

    # Fallback if an agent uses custom heading names
    if not bucket_bullets:
        fallback: list[str] = []
        for _heading, lines in sections:
            fallback.extend(extract_bullets(lines, max_items=4))
            if len(fallback) >= 5:
                break
        if fallback:
            bucket_bullets["mission"] = fallback[:5]

    labels = {
        "mission": "Core focus:",
        "rules": "Rules:",
        "workflow": "Process:",
        "style": "Style:",
    }

    for key in ("mission", "rules", "workflow", "style"):
        items = bucket_bullets.get(key)
        if not items:
            continue
        block = labels[key] + "\n" + "\n".join(f"- {it}" for it in items)
        candidate = "\n\n".join(parts + [block])
        if len(candidate) <= MAX_PROMPT_CHARS - 85:
            parts.append(block)
        else:
            # Fit as many bullets as cleanly stay inside budget
            kept: list[str] = []
            for it in items:
                trial_block = labels[key] + "\n" + "\n".join(f"- {x}" for x in kept + [it])
                if len("\n\n".join(parts + [trial_block])) <= MAX_PROMPT_CHARS - 85:
                    kept.append(it)
            if kept:
                parts.append(labels[key] + "\n" + "\n".join(f"- {x}" for x in kept))

    footer = "Stay in this specialist role. Give concrete, practical, accurate answers."
    candidate = "\n\n".join(parts + [footer])
    if len(candidate) <= MAX_PROMPT_CHARS:
        parts.append(footer)

    prompt = sanitize_prompt_text("\n\n".join(parts))
    if len(prompt) > MAX_PROMPT_CHARS:
        prompt = prompt[: MAX_PROMPT_CHARS - 1].rsplit(" ", 1)[0].rstrip(".,;:") + "."
    return prompt


GENERIC_SINGLE_WORDS = {
    "analyst",
    "architect",
    "auditor",
    "coach",
    "consultant",
    "coordinator",
    "designer",
    "developer",
    "director",
    "engineer",
    "lead",
    "manager",
    "operator",
    "researcher",
    "specialist",
    "strategist",
    "synthesist",
}


def make_slug(division: str, stem: str) -> str:
    raw = stem.lower()
    # Strip redundant division prefix (e.g. engineering-code-reviewer -> code-reviewer)
    # unless doing so leaves a bare generic role word like "manager" or "engineer".
    prefixes = [
        f"{division}-",
        division.replace("-", "") + "-",
    ]
    if division == "project-management":
        prefixes.append("pm-")
    if division == "game-development":
        prefixes.append("game-")
    if division == "spatial-computing":
        prefixes.append("spatial-")
    for pref in prefixes:
        if raw.startswith(pref) and len(raw) > len(pref) + 2:
            candidate = raw[len(pref) :]
            if candidate not in GENERIC_SINGLE_WORDS:
                raw = candidate
            break
    slug = re.sub(r"[^a-z0-9]+", "-", raw).strip("-")
    slug = re.sub(r"-{2,}", "-", slug)
    return slug[:MAX_SLUG_LEN].rstrip("-")


def fetch_main_sha() -> str:
    req = urllib.request.Request(
        f"https://api.github.com/repos/{REPO_OWNER}/{REPO_NAME}/commits/main",
        headers={"Accept": "application/vnd.github+json", "User-Agent": "phase-agency-sync"},
    )
    with urllib.request.urlopen(req, timeout=30) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    sha = data["sha"]
    if not re.fullmatch(r"[0-9a-f]{40}", sha):
        raise RuntimeError(f"Unexpected commit SHA from GitHub API: {sha!r}")
    return sha


def download_snapshot(sha: str, dest: Path) -> Path:
    url = f"https://codeload.github.com/{REPO_OWNER}/{REPO_NAME}/tar.gz/{sha}"
    tgz_path = dest / "snapshot.tar.gz"
    req = urllib.request.Request(url, headers={"User-Agent": "phase-agency-sync"})
    with urllib.request.urlopen(req, timeout=60) as resp, open(tgz_path, "wb") as out:
        while True:
            chunk = resp.read(65536)
            if not chunk:
                break
            out.write(chunk)
    extract_dir = dest / "src"
    extract_dir.mkdir(parents=True, exist_ok=True)
    with tarfile.open(tgz_path, "r:gz") as tf:
        for member in tf.getmembers():
            # Prevent path traversal
            if member.name.startswith("/") or ".." in Path(member.name).parts:
                raise RuntimeError(f"Unsafe tar entry: {member.name}")
        tf.extractall(extract_dir, filter="data")
    roots = [p for p in extract_dir.iterdir() if p.is_dir()]
    if len(roots) != 1:
        raise RuntimeError(f"Expected 1 extracted root dir, found {len(roots)}")
    return roots[0]


def build_catalog(repo_dir: Path, source_commit: str) -> dict[str, Any]:
    divisions_path = repo_dir / "divisions.json"
    if not divisions_path.is_file():
        raise RuntimeError(f"divisions.json missing in {repo_dir}")
    div_raw = json.loads(divisions_path.read_text(encoding="utf-8"))
    div_map = div_raw.get("divisions", {})
    if not isinstance(div_map, dict) or not div_map:
        raise RuntimeError("divisions.json contains no divisions")

    divisions_out: list[dict[str, str]] = []
    for div_id in sorted(div_map.keys()):
        meta = div_map[div_id]
        color = str(meta.get("color", "#6366F1")).strip()
        if not HEX_COLOR_RE.fullmatch(color):
            color = "#6366F1"
        divisions_out.append(
            {
                "id": div_id,
                "label": strip_emoji(str(meta.get("label", div_id.title())))[:40],
                "color": color,
            }
        )

    raw_entries: list[tuple[str, str, Path]] = []
    for div_id in sorted(div_map.keys()):
        div_dir = repo_dir / div_id
        if not div_dir.is_dir():
            continue
        for md in sorted(div_dir.rglob("*.md")):
            if md.name.lower() == "readme.md":
                continue
            raw_entries.append((div_id, md.stem, md))

    # First pass: compute base slugs and detect any cross-division collisions.
    slug_counts: dict[str, int] = {}
    prelim: list[tuple[str, str, str, Path]] = []
    for div_id, stem, md in raw_entries:
        base_slug = make_slug(div_id, stem)
        slug_counts[base_slug] = slug_counts.get(base_slug, 0) + 1
        prelim.append((div_id, stem, base_slug, md))

    agents_out: list[dict[str, Any]] = []
    seen_slugs: set[str] = set()

    for div_id, stem, base_slug, md in prelim:
        slug = base_slug
        if slug_counts[base_slug] > 1:
            slug = re.sub(r"[^a-z0-9]+", "-", f"{div_id}-{base_slug}".lower()).strip("-")[:MAX_SLUG_LEN].rstrip("-")
        if slug in seen_slugs:
            raise RuntimeError(f"Duplicate slug after disambiguation: {slug} ({md})")
        seen_slugs.add(slug)

        text = md.read_text(encoding="utf-8")
        fm, body = parse_frontmatter(text)
        name = clean_inline_md(fm.get("name", ""))
        if not name:
            # Skip non-agent helper markdown files without agent frontmatter.
            continue
        description = clean_inline_md(fm.get("description", ""))
        vibe = clean_inline_md(fm.get("vibe", ""))
        if not description:
            description = vibe or f"Specialist {name} assistant."

        if len(name) > MAX_NAME_LEN:
            name = name[: MAX_NAME_LEN - 1].rsplit(" ", 1)[0]
        if len(description) > MAX_DESC_LEN:
            description = description[: MAX_DESC_LEN - 1].rsplit(" ", 1)[0].rstrip(".,;:") + "…"
        if len(vibe) > MAX_VIBE_LEN:
            vibe = vibe[: MAX_VIBE_LEN - 1].rsplit(" ", 1)[0].rstrip(".,;:") + "…"

        prompt = distill_prompt(name, description, vibe, body)
        entry: dict[str, Any] = {
            "slug": slug,
            "name": name,
            "division": div_id,
            "description": description,
            "vibe": vibe,
            "prompt": prompt,
        }
        if slug in FEATURED_SLUGS:
            entry["featured"] = True
        agents_out.append(entry)

    # Sort deterministically: featured first (in curated order), then alphabetical by slug.
    featured_rank = {s: i for i, s in enumerate(FEATURED_SLUGS)}
    agents_out.sort(key=lambda a: (featured_rank.get(a["slug"], 9999), a["slug"]))

    catalog = {
        "schema": 1,
        "source_repo": f"{REPO_OWNER}/{REPO_NAME}",
        "source_url": REPO_URL,
        "source_commit": source_commit,
        "license": "MIT",
        "agent_count": len(agents_out),
        "divisions": divisions_out,
        "agents": agents_out,
    }
    validate_catalog(catalog)
    return catalog


def validate_catalog(catalog: dict[str, Any]) -> None:
    if catalog.get("schema") != 1:
        raise RuntimeError("Invalid catalog schema")
    commit = str(catalog.get("source_commit", ""))
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise RuntimeError(f"Invalid source_commit: {commit!r}")
    divisions = {d["id"] for d in catalog.get("divisions", [])}
    if not divisions:
        raise RuntimeError("Catalog has no divisions")
    agents = catalog.get("agents", [])
    if len(agents) < 50 or catalog.get("agent_count") != len(agents):
        raise RuntimeError(f"Unexpected agent count: {len(agents)}")

    seen: set[str] = set()
    featured_found = 0
    for a in agents:
        slug = a["slug"]
        if not SLUG_RE.fullmatch(slug):
            raise RuntimeError(f"Invalid slug: {slug!r}")
        if slug in seen:
            raise RuntimeError(f"Duplicate slug: {slug!r}")
        seen.add(slug)
        if a["division"] not in divisions:
            raise RuntimeError(f"Unknown division {a['division']!r} on {slug}")
        if not (1 <= len(a["name"]) <= MAX_NAME_LEN):
            raise RuntimeError(f"Invalid name length on {slug}")
        if not (MIN_PROMPT_CHARS <= len(a["prompt"]) <= MAX_PROMPT_CHARS):
            raise RuntimeError(f"Prompt out of bounds on {slug}: {len(a['prompt'])} chars")
        for pat in FORBIDDEN_PATTERNS:
            for field in ("name", "description", "vibe", "prompt"):
                if pat.search(a.get(field, "")):
                    raise RuntimeError(f"Forbidden pattern {pat.pattern!r} matched in {slug}.{field}")
        if a.get("featured"):
            featured_found += 1
    if featured_found < 5:
        raise RuntimeError(f"Expected >= 5 featured agents, found {featured_found}")


def existing_commit(path: Path) -> str | None:
    if not path.is_file():
        return None
    try:
        return str(json.loads(path.read_text(encoding="utf-8")).get("source_commit", "")) or None
    except Exception:
        return None


def main() -> int:
    parser = argparse.ArgumentParser(description="Snapshot & squish agency-agents into LUCID.")
    parser.add_argument("--commit", help="Pin an exact 40-char commit SHA from msitarzewski/agency-agents")
    parser.add_argument("--local-dir", help="Build from a local agency-agents checkout")
    parser.add_argument("--force", action="store_true", help="Regenerate even if source_commit matches")
    parser.add_argument("--check", action="store_true", help="Verify committed catalogs match and pass validation")
    args = parser.parse_args()

    if args.check:
        if not GATEWAY_OUT.is_file() or not DESKTOP_OUT.is_file():
            print("ERROR: agency_agents catalog missing", file=sys.stderr)
            return 1
        gw_bytes = GATEWAY_OUT.read_bytes()
        dt_bytes = DESKTOP_OUT.read_bytes()
        if gw_bytes != dt_bytes:
            print("ERROR: gateway and desktop agency_agents catalogs differ", file=sys.stderr)
            return 1
        catalog = json.loads(gw_bytes.decode("utf-8"))
        validate_catalog(catalog)
        sha256 = hashlib.sha256(gw_bytes).hexdigest()[:16]
        print(
            f"OK: {catalog['agent_count']} agents across {len(catalog['divisions'])} divisions "
            f"(pinned {catalog['source_commit'][:12]}, {len(gw_bytes):,} bytes, sha256={sha256})"
        )
        return 0

    if args.local_dir:
        sha = args.commit or ("0" * 40)
        catalog = build_catalog(Path(args.local_dir), sha)
    else:
        sha = args.commit or fetch_main_sha()
        current = existing_commit(GATEWAY_OUT)
        if not args.force and current == sha and DESKTOP_OUT.is_file():
            print(f"Already synced to {REPO_OWNER}/{REPO_NAME}@{sha[:12]} (use --force to regenerate).")
            return 0
        with tempfile.TemporaryDirectory(prefix="agency-agents-sync-") as tmp:
            repo_dir = download_snapshot(sha, Path(tmp))
            catalog = build_catalog(repo_dir, sha)

    rendered = json.dumps(catalog, ensure_ascii=False, separators=(",", ":")) + "\n"
    encoded = rendered.encode("utf-8")

    GATEWAY_OUT.parent.mkdir(parents=True, exist_ok=True)
    DESKTOP_OUT.parent.mkdir(parents=True, exist_ok=True)
    GATEWAY_OUT.write_bytes(encoded)
    DESKTOP_OUT.write_bytes(encoded)

    avg_prompt = sum(len(a["prompt"]) for a in catalog["agents"]) // catalog["agent_count"]
    max_prompt = max(len(a["prompt"]) for a in catalog["agents"])
    featured = [a["slug"] for a in catalog["agents"] if a.get("featured")]
    print(
        f"Synced {catalog['agent_count']} agents across {len(catalog['divisions'])} divisions "
        f"from {REPO_OWNER}/{REPO_NAME}@{sha[:12]}"
    )
    print(f"  catalog size: {len(encoded):,} bytes | avg prompt: {avg_prompt} chars | max prompt: {max_prompt} chars")
    print(f"  featured ({len(featured)}): {', '.join(featured)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
