# 261226_v0310-release-and-web-chat

## Objective
Make shared models load over the local network, let the user order their GPUs, make the web chat and desktop chat answer sensibly, and ship it all as `v0.3.10`.

## Outcome
- **`LUCID v0.3.10` (`ad59430`) released 2026-12-26** with 13 assets. CI is green on the release commit (`51886711348`) and on `main` at `4639964` (`51893691054`).
- **Deployed** to the US and EU web chat gateways, this Mac, the iMac, the M1 Max and the RTX 5060 Ti machine.
- **13 PRs merged** (`#30`–`#42`). Gemini 4 Neon and GPT-6.3 Astra reviewed the fixes and features alongside Claude.

| PR | Commit | What changed |
|---|---|---|
| `#30` | `5d8261f` | Helpers fetch their model slices from the coordinator over the local network (`/phase/blob/1.0.0`), not from the internet. Access is per helper, model and byte range, only while a load is prepared. Helpers on 0.3.8 get slices pushed and keep nothing. |
| `#31` | `da21d89` | A helper serving another computer is shown as "in use" and is not counted as a failure. |
| `#32` | `afb595e` | MTP draft heads (a GGUF whose lowest layer is not 0) are no longer offered as chat models. A separate draft model that starts at layer 0 is not detected. |
| `#33` | `ec29396` | Turning the thermal limit off now lasts (saved as `inf`). |
| `#34` | `52f24d4` | `ngram-simple` drafting for models split over RPC. |
| `#35` | `3894b13` | `cluster_gpu_order`: the user drags GPUs into the order they fill. "Local First" is now "Fill in Order". |
| `#36` | `b4984a6` | Linux bundles build on Ubuntu 22.04, so they start on Debian 12 (Scott Converse). |
| `#37` | `f362217` | Web chat searches for what a follow-up is about. Both requests of a turn go to the same volunteer. |
| `#38` | `03defdd` | Desktop loads MCP tools only when a chat needs them. |
| `#39` | `d8f4b52` | Every chat knows what LUCID is, where it runs and who can read it. |
| `#40` | `cfa98c6` | Release build jobs lose write access; the build fails above glibc 2.35. |
| `#41`, `#42` | `ad59430`, `4639964` | Version bump; release notes and download links. |

## Operations (2026-12-26)
- **Gateway logs:** Caddy's connection-error lines on both gateways no longer include the visitor's address or request headers. Access logs for the other sites are unchanged. The previous Caddyfiles are kept beside the live ones as `*-prelogprivacy`.
- **This Mac's thermal limit** is 90 °C instead of 75 °C, so it stays in the Public Pool more reliably.

## Patterns Applied
- **Same network first:** never download from the internet what a computer on the local network already has.
- **Never share a drafting store between requests:** `ngram-mod` and `--spec-default` keep one across requests, so a repeated prompt is measurably faster for a second user. A test keeps them out.
- **A turn never reaches two volunteers:** requests of one turn carry the same random ID and are refused if that volunteer is gone.

## Checked, not built
- **Apps on the Public Pool (live test, 0.3.10):** with `public_consume_enabled = true`, the ordinary OpenAI and Ollama APIs list Public Pool models, and plain chat works with no key.
  - Requests with tools are refused (`router/mod.rs`, `public_fallback_possible` and `is_public_text_job`), so coding agents cannot use the pool.
  - An app that sends no `X-Lucid-No-Public-Fallback` header can reach a volunteer without saying so, including with `"model": "auto"`. LUCID Desktop sends that header; other apps do not.
  - The ordinary `/v1/models` list reported 8,192 tokens of context for a model that the public-only list reported as 32,768 (`ollama/openai.rs` falls back to 8,192 because it never looks up Public Pool models).
- **Freenet:** a neighbour, not a part of the family. It shares small data that stays in sync; Phase shares computing. No dependency planned.
- **Pictures in web chat:** parked by the user. See [decisions.md](../../decisions.md).

## Open
- PR `#21` (install to `/Applications`): changes requested 2026-12-10, no reply; conflicts with `main` in `scripts/install-lucid.sh` and `site/pages/security.html`.
- Issue `#22`: managed Node.js is `24.23.0`; security release `24.24.0` came out 2026-12-07.
- Scott Converse's private report arrived 2026-12-25 and is in triage. Details stay in GitHub's private advisory.
- Web chat search refuses follow-ups with long product or event names, because of `MAX_BORROWED_WORDS` in `web_gateway.rs`.
- `docs/community-infrastructure.md`, `scripts/setup-cloud-relay.sh` and the web chat's key note still need the gateway log settings and matching wording.
