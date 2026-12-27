# Table of Contents: Phase Memory Bank

**Last Updated**: 2026-12-26
**Version**: 1.0

---

## Overview

This Memory Bank contains all project knowledge, decisions, patterns, plans, and progress tracking for Phase development: the November 2025 MVP + Phase Boot, the May 2026 Phase Core extraction + LUCID flagship, security hardening, LUCID v0.1.1, **shipped & notarized LUCID `v0.2.0` / `v0.3.0` / `v0.3.1` stable** (verified one-click LUMEN + Starter Text/Vision downloads, 3-tier Public Pool B1–B4 ephemeral transport default-OFF, Capability Mesh + Racksworth bridge, Day-0 onboarding overhaul, `SECURITY.md` + `docs/RECEIPT-SPEC.md` + `docs/community-infrastructure.md`), and **live dual-region US/EU Web Chat Gateways** (`https://chat.phasebased.net/`, `https://eu.chat.phasebased.net/`) with 12 locales, deterministic verified helpers, post-cutoff web grounding + firm-ack BYOK keys, clickable Receipt Provenance drawers, and server-side `"model": "auto"` cross-model load balancing (`c7e70e8`).

**Navigation**: This TOC is your starting point. Jump to specific files based on what you need.

**Most current shipped and active state lives in** [activeContext.md](./activeContext.md), [progress.md](./progress.md), [plans/public-access-and-open-network-plan.md](./plans/public-access-and-open-network-plan.md), and the `v0.3.0` RFC at [plans/v030-capability-mesh-and-racksworth-bridge.md](./plans/v030-capability-mesh-and-racksworth-bridge.md). Per-month task records are under `tasks/2025-11/`, `tasks/2026-05/`, `tasks/2026-06/`, `tasks/2026-08/`, `tasks/2026-11/`, and `tasks/2026-12/`. Historical release plans are in `releases/phase-core/` and `releases/lucid/`; the active LUCID v0.2 tracker is [`releases/lucid-v0.2/`](./releases/lucid-v0.2/), and the LUMEN release tracker is [`releases/lumen/`](./releases/lumen/). Tracker status is authoritative; implementation existence does not mean a release shipped.

---

## Core Files (Read First)

| File | Purpose | Update Frequency | Last Updated |
|------|---------|------------------|--------------|
| [projectbrief.md](./projectbrief.md) | Vision, goals, MVP scope | Rarely (major pivots) | 2025-11-08 |
| [systemPatterns.md](./systemPatterns.md) | Architecture patterns | Pattern discovery | 2026-08-09 |
| [techContext.md](./techContext.md) | Tech stack decisions | New tech adoption | 2026-11-25 |
| [activeContext.md](./activeContext.md) | Current sprint focus | Weekly | 2026-12-10 |
| [progress.md](./progress.md) | Status, blockers | Weekly | 2026-12-10 |
| [plans/public-access-and-open-network-plan.md](./plans/public-access-and-open-network-plan.md) | 3-Wave Public Access & Open Network Plan | Milestone | 2026-12-08 |
| [plans/v030-capability-mesh-and-racksworth-bridge.md](./plans/v030-capability-mesh-and-racksworth-bridge.md) | `v0.3.0` Capability Mesh, Virtual Cluster & Racksworth Bridge RFC | Milestone | 2026-12-09 |
| [projectRules.md](./projectRules.md) | Coding standards & Cross-Model Audit Protocol | New patterns | 2026-12-08 |
| [decisions.md](./decisions.md) | Architectural decisions (ADRs) | Arch decisions | 2026-12-08 |
| [quick-start.md](./quick-start.md) | Common patterns, session data | Weekly | 2026-11-22 |

---

## File Guide: When to Read Each File

### Starting a New Session
1. **quick-start.md** - Session startup, common patterns, quick commands
2. **activeContext.md** - Current sprint, next actions, active work
3. **progress.md** - Overall status, recent completions, blockers

### Before Implementing a Feature
1. **systemPatterns.md** - Check for existing patterns to follow
2. **projectRules.md** - Review coding standards (error handling, testing, etc.)
3. **techContext.md** - Understand tech stack and dependencies

### Making an Architectural Decision
1. **decisions.md** - Review past decisions and rationale
2. **projectbrief.md** - Ensure alignment with vision and constraints
3. **systemPatterns.md** - Check for architectural patterns

### Debugging or Investigating
1. **quick-start.md** - Troubleshooting section, common issues
2. **techContext.md** - Technology-specific details
3. **tasks/YYYY-MM/** - Historical task documentation

---

## Document Descriptions

### projectbrief.md
**What**: Vision, goals, MVP scope, constraints, success criteria
**When to Read**: Complex tasks, major pivots, new contributor onboarding
**When to Update**: Major strategic shifts, milestone completion, constraint changes
**Key Sections**:
- Vision & Core Principles
- MVP Scope & Success Criteria
- Core Components
- Release Plan Milestones
- Constraints & Non-Negotiables

### systemPatterns.md
**What**: Architecture patterns, code organization, anti-patterns
**When to Read**: Before implementing features, architecture changes, code reviews
**When to Update**: Pattern discovery, new architectural approaches, pattern violations
**Key Sections**:
- Core Architecture
- WASM Execution Pattern
- Peer Discovery Pattern
- Job Lifecycle Pattern
- Security & Sandboxing
- Data Flow Patterns
- Error Handling
- Testing Patterns

### techContext.md
**What**: Tech stack, dependencies, build tools, deployment
**When to Read**: Session start, dependency questions, build/deployment issues
**When to Update**: New tech adoption, dependency changes, tooling updates
**Key Sections**:
- Technology Stack Overview
- Plasm Daemon (Rust dependencies)
- WASM Runtime (wasm3 vs wasmtime)
- Networking & Transport (libp2p)
- PHP Client SDK
- Build & Deployment
- Development Tools
- Future Technology Roadmap

### activeContext.md
**What**: Current sprint, active work, pending decisions, blockers
**When to Read**: Every session start, daily standup context
**When to Update**: Weekly, milestone shifts, blocker changes
**Key Sections**:
- Current Focus
- Current Sprint Backlog
- Upcoming Milestones
- Key Decisions This Week
- Blockers & Risks
- Recent Achievements
- Next Actions

### progress.md
**What**: Milestone status, task completion, metrics, timeline
**When to Read**: Session start, weekly reviews, progress reporting
**When to Update**: Major feature completion, milestone completion, weekly reviews
**Key Sections**:
- Release Milestones (status for each)
- Overall Progress (percentage complete)
- Recent Completions
- Active Work
- Blockers & Issues
- Key Metrics
- Timeline

### projectRules.md
**What**: Coding standards, naming conventions, error handling, testing, security
**When to Read**: Before writing code, during code review, when uncertain about conventions
**When to Update**: New patterns emerge, team consensus on standards
**Key Sections**:
- General Principles
- Rust Coding Standards
- PHP Coding Standards
- Error Handling
- Testing Standards
- Security Standards
- Documentation Standards
- Git & Version Control
- Code Review Checklist

### decisions.md
**What**: Architectural Decision Records (ADRs) - what, why, alternatives, consequences
**When to Read**: Before architectural changes, understanding past decisions
**When to Update**: Architectural decisions made, alternatives evaluated
**Key Sections**:
- Decision Log (chronological)
- Each decision: Status, Context, Decision, Alternatives, Consequences, References
- Superseded Decisions
- Future Decisions to Make

### quick-start.md
**What**: Session startup, common patterns, code snippets, troubleshooting, quick commands
**When to Read**: Session start, when stuck, looking for examples
**When to Update**: Weekly, new patterns discovered, common issues identified
**Key Sections**:
- Session Startup
- Common Patterns (WASM execution, peer discovery, error handling)
- File Locations
- Code Snippets (Rust, PHP)
- Troubleshooting
- Quick Commands
- Memory Bank Quick Lookup

---

## Task Documentation

### tasks/YYYY-MM/README.md
**What**: Monthly summary of completed tasks, patterns discovered, decisions made
**When to Read**: Investigating historical work, understanding context for legacy code
**When to Update**: End of month, major milestone completion
**Structure**:
```markdown
## Tasks Completed
- 2025-11-08: Task name (brief description)
  - See: [DDMMDD_task.md](./DDMMDD_task.md)

## Patterns Discovered
- Pattern name (link to systemPatterns.md)

## Decisions Made
- Decision (link to decisions.md)
```

### tasks/YYYY-MM/DDMMDD_task-name.md
**What**: Individual task documentation (objective, outcome, files modified, patterns applied)
**When to Read**: Understanding specific feature implementation, debugging related issues
**When to Create**: After task completion AND user approval
**Structure**:
```markdown
## Objective
What was accomplished

## Outcome
- Tests, coverage, build status
- Performance metrics

## Files Modified
- File paths with changes

## Patterns Applied
- Links to systemPatterns.md

## Integration Points
- How it connects to existing code

## Architectural Decisions
- Decisions made, rationale, trade-offs
```

---

## Current Task Documentation (2025-11)

**Status**: ✅ MVP Complete + Phase Boot Implemented

### Major Completions

| Task | Status | File |
|------|--------|------|
| Milestone 1: Local WASM Execution | ✅ DONE | [091109_milestone1_local_wasm_execution.md](./tasks/2025-11/091109_milestone1_local_wasm_execution.md) |
| Milestone 2: Peer Discovery | ✅ DONE | [251109_milestone2_peer_discovery.md](./tasks/2025-11/251109_milestone2_peer_discovery.md) |
| Milestone 3: Remote Execution | ✅ DONE | [091109_milestone3_remote_execution.md](./tasks/2025-11/091109_milestone3_remote_execution.md) |
| Milestone 4: Packaging & Demo | ✅ DONE | [091109_milestone4_packaging_demo.md](./tasks/2025-11/091109_milestone4_packaging_demo.md) |
| Library + Binary Refactor | ✅ DONE | [091109_library_binary_refactor.md](./tasks/2025-11/091109_library_binary_refactor.md) |
| Phase Boot (M1-M7) | ✅ DONE | [261126_phase_boot_implementation.md](./tasks/2025-11/261126_phase_boot_implementation.md) |

**Monthly Summary**: [tasks/2025-11/README.md](./tasks/2025-11/README.md)

---

## Current Task Documentation (2026-12)

**Status**: First live **81 GB `deepseek-v4-flash:0731`** chat sharded across 3 heterogeneous cross-OS, cross-vendor GPUs (`Mac M5 Max Metal 34L + Ubuntu Desktop RTX 5060 Ti CUDA 3L + Mac M1 Max Metal 6L`, `27/27` slices, `121.5 GiB` pool, `94.5 MiB/s` wired CUDA streaming, `2.33 s` warm TTFT / `8.2 tok/s`, live `600s` auto-unload) verified on `main` (`7b0f59a`).

| Task | Status | File |
|---|---|---|
| `v0.3.10`: local-network model loading, GPU order, web chat fixes | ✅ Released (`ad59430`) | [261226_v0310-release-and-web-chat.md](./tasks/2026-12/261226_v0310-release-and-web-chat.md) |
| Scott Converse's PRs merged, hardening, Phase Boot ops | ✅ Merged (`8cf9eeb`) | [261224_prs-merged-and-hardening.md](./tasks/2026-12/261224_prs-merged-and-hardening.md) |
| `v0.3.9` release and live Phase Boot mirrors | ✅ Released (`3054b66`) | [261222_v039-release-and-live-phase-boot-mirrors.md](./tasks/2026-12/261222_v039-release-and-live-phase-boot-mirrors.md) |
| Opt-in "Discover for me" engines and models | ✅ Merged (`34ce844`) | [261221_discover-for-me-engines-models.md](./tasks/2026-12/261221_discover-for-me-engines-models.md) |
| Mistral 5 Nano, keep-warm and pairing wave | ✅ Merged (`ae9d472`) | [261219_v039-mistral5-keepwarm-pairing-wave.md](./tasks/2026-12/261219_v039-mistral5-keepwarm-pairing-wave.md) |
| Phase Boot 2027 wave | ✅ Merged (`993e3d2`) | [261214_phase-boot-2027-wave.md](./tasks/2026-12/261214_phase-boot-2027-wave.md) |
| Phase Boot step 3: kexec, UEFI, DHT | See record | [261213_phase-boot-step3-kexec-uefi-dht.md](./tasks/2026-12/261213_phase-boot-step3-kexec-uefi-dht.md) |
| `v0.3.1` onboarding and web hardening | See record | [261210_v031-onboarding-web-hardening-and-auto-lb.md](./tasks/2026-12/261210_v031-onboarding-web-hardening-and-auto-lb.md) |
| `v0.2.0` hardening and LUMEN downloads | See record | [261208_v020-hardening-lumen-curated-downloads-and-e2e.md](./tasks/2026-12/261208_v020-hardening-lumen-curated-downloads-and-e2e.md) |
| Public access, three waves | See record | [261208_public-access-3waves.md](./tasks/2026-12/261208_public-access-3waves.md) |
| Four lanes: context, LUMEN, PLASM, Phase Boot | See record | [261206_four-lane-context-lumen-plasm-boot.md](./tasks/2026-12/261206_four-lane-context-lumen-plasm-boot.md) |
| First live 81 GB 3-GPU DeepSeek-V4-Flash sharding, pool-aware Desktop UI, idle unload, & transport tuning | ✅ Verified (`Run #16`, `7b0f59a`) | [261201_three-gpu-deepseek-pool-sharding-and-hig.md](./tasks/2026-12/261201_three-gpu-deepseek-pool-sharding-and-hig.md) |

**Monthly Summary**: [tasks/2026-12/README.md](./tasks/2026-12/README.md)

---

## Current Task Documentation (2026-11)

**Status**: Physical 5-node fleet qualification (`v0.2.0-rc8` + `b97f93e`), WAN MLX (`71.3 tok/s` cellular+VPN, `98.0 tok/s` 2-Mac burst), and first real sliced 2-Mac LLM inference (`21.3 tok/s`, `120/120` verified Ed25519 receipts) completed on `feat/lucid-consumer-experience`; parallel [multi-agent sprint plan](./releases/lucid-v0.2/multi-agent-sprint-plan.md) ready for Tracks A, B, and C.

| Task | Status | File |
|---|---|---|
| Physical 5-node fleet qualification (`v0.2.0-rc8`), WAN MLX, & real sliced 2-Mac LLM inference | ✅ Verified (`Runs #1–#12`, `120/120` receipts) | [261126_physical-fleet-qualification-and-real-sliced-inference.md](./tasks/2026-11/261126_physical-fleet-qualification-and-real-sliced-inference.md) |
| Tier-1 `ShardWorker` libp2p transport (`/phase/shard-stage/1.0.0`), GGUF reader, & Cluster UI | ✅ Verified | [261125_shardworker-transport-and-cluster-ui.md](./tasks/2026-11/261125_shardworker-transport-and-cluster-ui.md) |
| Ollama/multi-folder serving, HTTP tests, `lucidd bench`, & `ShardWorker` foundation | ✅ Verified (`b5bcee9`) | [261125_shardworker-foundation-and-bench.md](./tasks/2026-11/261125_shardworker-foundation-and-bench.md) |
| Apple-simple self-configuring `lucidd` & cross-platform Tauri v2 desktop app | ✅ Verified (`v0.2.0-rc3`) | [261123_apple-simple-lucid-desktop.md](./tasks/2026-11/261123_apple-simple-lucid-desktop.md) |
| Workspace, build/CI, and runtime efficiency | ✅ Verified | [261122_workspace-and-runtime-efficiency.md](./tasks/2026-11/261122_workspace-and-runtime-efficiency.md) |

**Monthly Summary**: [tasks/2026-11/README.md](./tasks/2026-11/README.md)

---

## Current Task Documentation (2026-08)

**Status**: LUCID v0.2 implementation checkpoint approved; release acceptance incomplete

| Task | Status | File |
|---|---|---|
| LUCID v0.2 implementation + Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) qualification | ✅ Checkpoint approved | [260809_lucid-v0.2-implementation-linux-qualification.md](./tasks/2026-08/260809_lucid-v0.2-implementation-linux-qualification.md) |

**Monthly Summary**: [tasks/2026-08/README.md](./tasks/2026-08/README.md)

---

## Release Plans and Build Trackers

| Release | Status | Authoritative tracker | Scope |
|---|---|---|---|
| Phase Core | Released | [releases/phase-core/README.md](./releases/phase-core/README.md) | Workload-neutral crate extraction and generic Worker foundation |
| LUCID v0.1 | Released | [releases/lucid/README.md](./releases/lucid/README.md) | First inference flagship and Ollama-compatible local/peer path |
| LUCID v0.2 | Implementation active; unreleased | [releases/lucid-v0.2/README.md](./releases/lucid-v0.2/README.md) | Verified content pull, live relay, NAT reachability, operated network, trust, research-gated sharding, and MLX |
| LUMEN | Development integration merged; release version unassigned | [releases/lumen/README.md](./releases/lumen/README.md) | Distinct diffusion workload using the shared managed engine |
| Phase Boot | Historical implementation; renewal planned | [releases/boot/README.md](./releases/boot/README.md#december-2026-renewal-roadmap) | Dedicated portable privacy-focused operating environment, using the same versioned engine |

### LUCID v0.2 milestone specifications

- [Content Plane](./releases/lucid-v0.2/content-plane.md)
- [Live Relay Plane](./releases/lucid-v0.2/live-relay-plane.md)
- [Reachability Plane](./releases/lucid-v0.2/reachability-plane.md)
- [Network Operations](./releases/lucid-v0.2/network-operations.md)
- [Intended-Stream Vertical Slice](./releases/lucid-v0.2/intended-stream-vertical-slice.md)
- [Reputation and Redundant Verification](./releases/lucid-v0.2/reputation-and-redundant-verification.md)
- [ShardWorker](./releases/lucid-v0.2/shardworker.md)
- [ShardWorker ADR Draft](./releases/lucid-v0.2/shardworker-adr.md)
- [MLX Backend](./releases/lucid-v0.2/mlx-backend.md)
- [Core AI Feasibility Gate](./releases/lucid-v0.2/core-ai-feasibility-gate.md)
- [Release Qualification](./releases/lucid-v0.2/release-qualification.md)
- [Physical Fleet Progress Report](./releases/lucid-v0.2/fleet-progress-report.md)
- [Multi-Agent Divide & Conquer Sprint Plan](./releases/lucid-v0.2/multi-agent-sprint-plan.md)

### Competitive research and next experiments

- [Zero-Install Hash-Fragment Chat UI & `.onion` TailsOS Gateway — 2026-11-30](./research/2026-11-30-zero-install-fragment-chat-and-onion-gateway.md) — ~70-line RAM-only `#fragment` chat pattern for loopback `/chat` and zero-install Tor Browser `.onion` circle chat, plus CSP/hash-scrubbing hardening.
- [CI security and test reliability refresh — 2026-11-09](./progress.md#ci-security-and-test-reliability-refresh-2026-11-09) — dependency security baseline, CI reporting permissions, relay timeout and macOS fixture fixes, and local qualification evidence.
- [Competitive reassessment — 2026-11-07](./research/2026-06-21-ai-sovereignty-and-local-inference-ecosystem.md#competitive-reassessment--2026-11-07) — primary-source ecosystem map, OpenHydra/KwaaiNet overlap and limits on uniqueness claims; June notes retained as unvalidated history.
- [Verification method comparison](./releases/lucid-v0.2/reputation-and-redundant-verification.md#method-comparison--2026-11-07) — TOPLOC, redundant replay, log-probability challenges, TEE assumptions and the method go/no-go experiment.
- [Physical intended-stream runbook](./releases/lucid-v0.2/intended-stream-vertical-slice.md#operator-runbook--2026-11-07) — current host prerequisites, actor commands, acceptance evidence and cleanup.
- [Whole-model control baseline](./releases/lucid-v0.2/shardworker.md#whole-model-independent-job-baseline) — required measurements before introducing tensor sharding.

### LUMEN milestone specifications

- [Product Contract and Compatibility Wedge](./releases/lumen/product-contract-and-compatibility-wedge.md)
- [Protocol Contract](./releases/lumen/protocol-contract.md)
- [Artifact Plane](./releases/lumen/artifact-plane.md)
- [Local Diffusion Worker](./releases/lumen/local-diffusion-worker.md)
- [Client API and Preview Stream](./releases/lumen/client-api-and-preview-stream.md)
- [Discovery, Routing, and Policy](./releases/lumen/discovery-routing-and-policy.md)
- [Intended Image Flow](./releases/lumen/intended-image-flow.md)
- [Distributed Diffusion Research Gate](./releases/lumen/distributed-diffusion-research-gate.md)
- [Release Qualification](./releases/lumen/release-qualification.md)

---

## Memory Bank Workflow (AGENTS.md)

### When to Read Memory Bank Files

**Session Startup**:
- Fast Track: `tasks/YYYY-MM/README.md`, `quick-start.md`
- Standard: Current month README + core files (projectbrief, systemPatterns, techContext, activeContext, progress)
- Deep Dive: Standard + decisions.md + specific month README when investigating legacy

**During Development**:
- Before changes: systemPatterns.md, projectRules.md
- When stuck: quick-start.md, techContext.md
- Making decisions: decisions.md, projectbrief.md

### When to Update Memory Bank Files

**Rarely** (major changes only):
- projectbrief.md: Major pivots, scope changes
- techContext.md: New tech adoption, major dependency changes
- decisions.md: Architectural decisions made

**Regularly** (weekly/milestone):
- activeContext.md: Weekly updates, sprint changes
- progress.md: Weekly status, milestone completion
- quick-start.md: New patterns, common issues

**After Completion** (requires approval):
- tasks/YYYY-MM/DDMMDD_task.md: Individual task documentation
- tasks/YYYY-MM/README.md: Monthly summary
- systemPatterns.md: New patterns discovered
- projectRules.md: New coding standards

---

## Quick Reference: File Priority by Scenario

### Scenario: Starting New Feature
**Read**: systemPatterns.md → projectRules.md → activeContext.md
**Update After Completion**: tasks/YYYY-MM/DDMMDD_task.md + systemPatterns.md (if new pattern)

### Scenario: Fixing Bug
**Read**: quick-start.md (troubleshooting) → systemPatterns.md → relevant task docs
**Update After Completion**: tasks/YYYY-MM/DDMMDD_task.md (if significant fix)

### Scenario: Architectural Change
**Read**: decisions.md → projectbrief.md → systemPatterns.md
**Update After Completion**: decisions.md + systemPatterns.md + tasks/YYYY-MM/DDMMDD_task.md

### Scenario: Weekly Review
**Read**: progress.md → activeContext.md
**Update**: progress.md + activeContext.md

### Scenario: New Contributor Onboarding
**Read**: projectbrief.md → quick-start.md → systemPatterns.md → projectRules.md

---

## Memory Bank Statistics

**Total Files**: Living Memory Bank; use this TOC and `rg --files memory-bank` rather than a stale manual count
**Last Updated**: 2026-12-26
**Coverage**:
- ✅ Project vision and goals (projectbrief.md)
- ✅ Architecture patterns (systemPatterns.md) - updated with Phase Boot patterns
- ✅ Tech stack documentation (techContext.md) - LUCID v0.2 checkpoint and experimental MLX adapter reflected
- ✅ Current focus (activeContext.md) - `v0.2.0` Phase A hardening (`8748f16`), curated LUMEN downloads, 9-job E2E, & 3-Wave Public Access roadmap
- ✅ Progress tracking (progress.md) - shipped releases, Phase A hardening, 3-machine & 9-job live verification
- ✅ Active 3-Wave Public Access & Open Network plan (plans/public-access-and-open-network-plan.md)
- ✅ Coding standards (projectRules.md)
- ✅ Architectural decisions (decisions.md)
- ✅ Quick reference (quick-start.md)
- ✅ Navigation (toc.md - this file)
- ✅ Monthly summaries (2025-11, 2026-05, 2026-06, 2026-08, 2026-11, and 2026-12)
- ✅ Phase Boot documentation (releases/boot/)
- ✅ LUCID v0.2 detailed release tracker (releases/lucid-v0.2/)
- ✅ Independent LUMEN detailed release tracker (releases/lumen/)

---

## External Documentation (Outside Memory Bank)

| File | Location | Purpose |
|------|----------|---------|
| README.md | `/Users/michael/Software/phase/` | Project overview for GitHub |
| CLAUDE.md | `/Users/michael/Software/phase/` | AGENTS.md workflow instructions |
| release_plan.yaml | `/Users/michael/Software/phase/` | Milestone planning and task breakdown |

---

**This TOC is your map. Update it when adding new Memory Bank files.**
