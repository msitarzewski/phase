#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Benchmark any LUCID stateless Web Chat Gateway (`lucidd --web-gateway-listen`).

Zero dependencies (Python 3.8+ standard library only). Sends concurrent text
chats to `POST <url>/api/gateway/chat`, parses the Server-Sent Events stream,
and prints completion rate, verification breakdown, served-model distribution
(which shows `auto` spreading turns across models), and p50 / p95 / p99 for
queue wait, time to first token, generation time, and total latency.

    python3 scripts/bench-gateway.py --url http://127.0.0.1:8788 --requests 6
    python3 scripts/bench-gateway.py --url https://chat.example.org --model auto
    python3 scripts/bench-gateway.py --dry-run     # offline self-test, no network

Timing sources: gateways that report `queue_wait_ms`, `ttft_ms` and
`generation_ms` in the terminal frame are measured server-side. Older gateways
that only report `latency_ms` fall back to a client-measured time to first
token; queue wait and generation time are then marked unavailable.

Gateway rate limits apply per client IP (defaults: 2 concurrent streams, a burst
of 6 chats refilling at 1 per 10 s). Requests beyond that are answered with
HTTP 429 and counted as rate-limited, unless --honor-retry-after is set.

A gateway started with `--web-gateway-trusted-proxy 127.0.0.1` rejects chats
that arrive on loopback without `X-Forwarded-For`; benchmark it through its
HTTPS proxy, or pass --forwarded-for with a documentation IP when calling
127.0.0.1 directly on the gateway host.

Each request uses real volunteer GPU time. Benchmark your own gateway, or ask
the operator before benchmarking someone else's.

Exit status: 0 if at least one chat completed, 1 if none did, 2 on usage errors.
"""
from __future__ import annotations

import argparse
import io
import ipaddress
import json
import random
import statistics
import sys
import threading
import time
import urllib.error
import urllib.request
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from typing import Callable, Dict, Iterator, List, Optional, Tuple

CHAT_PATH = "/api/gateway/chat"
USER_AGENT = "lucid-bench-gateway/1.0"
DEFAULT_PROMPT = "In one short sentence, why is the sky blue?"
MAX_RETRY_AFTER_S = 60.0
PERCENTILES = (50, 95, 99)
METRICS = ("queue_wait_ms", "ttft_ms", "generation_ms", "total_ms")


# ---------------------------------------------------------------------------
# Per-request record
# ---------------------------------------------------------------------------


@dataclass
class ChatResult:
    ok: bool = False
    http_status: Optional[int] = None
    rate_limited: bool = False
    error: Optional[str] = None
    attempts: int = 1
    # Terminal-frame fields reported by the gateway.
    done: bool = False
    model: Optional[str] = None
    route: Optional[str] = None
    verification: Optional[str] = None
    queue_wait_ms: Optional[float] = None
    ttft_ms: Optional[float] = None
    generation_ms: Optional[float] = None
    latency_ms: Optional[float] = None
    reports_stage_timings: bool = False
    # Client-side observations.
    client_ttft_ms: Optional[float] = None
    client_total_ms: Optional[float] = None
    tokens: int = 0
    statuses: List[str] = field(default_factory=list)

    def metric(self, name: str) -> Tuple[Optional[float], str]:
        """Value for a summary metric plus its source: server, client or n/a."""
        if name == "total_ms":
            if self.latency_ms is not None:
                return self.latency_ms, "server"
            return self.client_total_ms, "client" if self.client_total_ms is not None else "n/a"
        if name == "ttft_ms":
            if self.reports_stage_timings:
                return self.ttft_ms, "server" if self.ttft_ms is not None else "n/a"
            return self.client_ttft_ms, "client" if self.client_ttft_ms is not None else "n/a"
        if not self.reports_stage_timings:
            return None, "n/a"
        value = getattr(self, name)
        return value, "server" if value is not None else "n/a"


# ---------------------------------------------------------------------------
# SSE parsing
# ---------------------------------------------------------------------------


def iter_sse(readable) -> Iterator[Tuple[str, str]]:
    """Yield (event, data) for each dispatched Server-Sent Event.

    `readable` is anything with a bytes `readline()` (an HTTP response or
    io.BytesIO). Follows the WHATWG event-stream rules used by the gateway:
    `:` comments are ignored, repeated `data:` lines are joined with a
    newline, a blank line dispatches, and a trailing unterminated event is
    discarded.
    """
    event, data = "", []
    while True:
        raw = readable.readline()
        if not raw:
            return
        line = raw.decode("utf-8", errors="replace").rstrip("\r\n")
        if line == "":
            if data:
                yield event or "message", "\n".join(data)
            event, data = "", []
            continue
        if line.startswith(":"):
            continue
        name, sep, value = line.partition(":")
        if sep and value.startswith(" "):
            value = value[1:]
        if name == "data":
            data.append(value)
        elif name == "event":
            event = value


def _number(value) -> Optional[float]:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    return float(value)


def consume_chat_stream(
    readable,
    started: float,
    clock: Callable[[], float] = time.monotonic,
    deadline: Optional[float] = None,
) -> ChatResult:
    """Read one gateway chat SSE stream into a ChatResult."""
    result = ChatResult()
    for _event, payload in iter_sse(readable):
        now = clock()
        if deadline is not None and now > deadline:
            result.error = "client timeout while streaming"
            break
        try:
            frame = json.loads(payload)
        except json.JSONDecodeError:
            continue
        if not isinstance(frame, dict):
            continue
        status = frame.get("status")
        if isinstance(status, str):
            result.statuses.append(status)
        token = frame.get("token")
        if isinstance(token, str) and token:
            result.tokens += 1
            if result.client_ttft_ms is None:
                result.client_ttft_ms = (now - started) * 1000.0
        if frame.get("done") is True:
            result.done = True
            result.client_total_ms = (now - started) * 1000.0
            model = frame.get("model")
            result.model = model if isinstance(model, str) and model else None
            route = frame.get("route")
            result.route = route if isinstance(route, str) else None
            verification = frame.get("verification")
            result.verification = verification if isinstance(verification, str) else None
            result.latency_ms = _number(frame.get("latency_ms"))
            # Gateways with stage timings always send all three keys
            # (`ttft_ms` is null when no token arrived).
            result.reports_stage_timings = all(
                key in frame for key in ("queue_wait_ms", "ttft_ms", "generation_ms")
            )
            result.queue_wait_ms = _number(frame.get("queue_wait_ms"))
            result.ttft_ms = _number(frame.get("ttft_ms"))
            result.generation_ms = _number(frame.get("generation_ms"))
            error = frame.get("error")
            if error:
                result.error = str(error)
            result.ok = result.error is None
            break
    if not result.done and result.error is None:
        result.error = "stream ended without a terminal frame"
    if result.client_total_ms is None:
        result.client_total_ms = (clock() - started) * 1000.0
    return result


# ---------------------------------------------------------------------------
# Statistics
# ---------------------------------------------------------------------------


def percentile(values: List[float], pct: int) -> Optional[float]:
    """Linear-interpolated percentile (statistics.quantiles, inclusive method)."""
    data = sorted(values)
    if not data:
        return None
    if len(data) == 1:
        return float(data[0])
    return statistics.quantiles(data, n=100, method="inclusive")[pct - 1]


def summarize(results: List[ChatResult], requested_model: str) -> Dict:
    total = len(results)
    ok = [r for r in results if r.ok]
    rate_limited = sum(1 for r in results if r.rate_limited)
    failed = total - len(ok) - rate_limited
    verification = Counter(r.verification or "unverified" for r in results if r.done)
    served_reported = all(r.model for r in ok)
    models = Counter((r.model or requested_model) for r in ok)
    routes = Counter(r.route or "unknown" for r in results if r.done)
    metrics = {}
    for name in METRICS:
        values, sources = [], Counter()
        for r in ok:
            value, source = r.metric(name)
            sources[source] += 1
            if value is not None:
                values.append(value)
        metrics[name] = {
            "n": len(values),
            **{f"p{p}": percentile(values, p) for p in PERCENTILES},
            "sources": dict(sources),
        }
    errors = Counter(r.error for r in results if r.error and not r.rate_limited)
    return {
        "requests": total,
        "completed": len(ok),
        "completion_rate": (len(ok) / total) if total else 0.0,
        "failed": failed,
        "rate_limited": rate_limited,
        "verification": dict(verification),
        "models": dict(models),
        "served_model_reported": served_reported,
        "routes": dict(routes),
        "metrics": metrics,
        "errors": dict(errors),
    }


def _fmt_ms(value: Optional[float]) -> str:
    return "-" if value is None else f"{value:,.0f}"


def _breakdown(counter: Dict[str, int], denominator: int) -> str:
    if not counter:
        return "-"
    parts = []
    for key, count in sorted(counter.items(), key=lambda kv: (-kv[1], kv[0])):
        share = f" ({count / denominator * 100:.1f}%)" if denominator else ""
        parts.append(f"{key} {count}{share}")
    return " · ".join(parts)


def render_summary(summary: Dict, target: str, args, wall_s: float) -> str:
    lines = [
        "LUCID Web Gateway benchmark",
        f"  target        {target}",
        f"  load          model={args.model} concurrency={args.concurrency} "
        f"requests={args.requests} max_tokens={args.max_tokens}",
        f"  completed     {summary['completed']}/{summary['requests']} "
        f"({summary['completion_rate'] * 100:.1f}%) · failed {summary['failed']} · "
        f"rate-limited {summary['rate_limited']} · wall {wall_s:.1f} s",
        f"  verification  {_breakdown(summary['verification'], sum(summary['verification'].values()))}",
    ]
    model_note = "" if summary["served_model_reported"] else "  (requested; gateway did not report the served model)"
    lines.append(f"  models        {_breakdown(summary['models'], summary['completed'])}{model_note}")
    lines.append(f"  routes        {_breakdown(summary['routes'], 0)}")
    lines.append("")
    lines.append(f"  {'latency (ms)':<15}{'n':>5}{'p50':>10}{'p95':>10}{'p99':>10}  source")
    for name in METRICS:
        m = summary["metrics"][name]
        source = ", ".join(f"{k} {v}" for k, v in sorted(m["sources"].items())) or "-"
        lines.append(
            f"  {name:<15}{m['n']:>5}{_fmt_ms(m['p50']):>10}{_fmt_ms(m['p95']):>10}{_fmt_ms(m['p99']):>10}  {source}"
        )
    if summary["errors"]:
        lines.append("")
        lines.append("  errors")
        for message, count in sorted(summary["errors"].items(), key=lambda kv: -kv[1]):
            lines.append(f"    {count:>4} × {message}")
    return "\n".join(lines)


# ---------------------------------------------------------------------------
# Network
# ---------------------------------------------------------------------------


def _error_message(body: bytes) -> str:
    try:
        parsed = json.loads(body.decode("utf-8", errors="replace"))
        if isinstance(parsed, dict) and isinstance(parsed.get("error"), str):
            return parsed["error"]
    except (json.JSONDecodeError, UnicodeDecodeError):
        pass
    return body.decode("utf-8", errors="replace").strip()[:200] or "empty error body"


def run_one(args, endpoint: str, body: bytes) -> ChatResult:
    headers = {
        "Content-Type": "application/json",
        "Accept": "text/event-stream",
        "Cache-Control": "no-store",
        "User-Agent": USER_AGENT,
    }
    if args.forwarded_for:
        headers["X-Forwarded-For"] = args.forwarded_for
    attempts = 0
    while True:
        attempts += 1
        request = urllib.request.Request(endpoint, data=body, method="POST", headers=headers)
        started = time.monotonic()
        try:
            with urllib.request.urlopen(request, timeout=args.timeout) as response:
                result = consume_chat_stream(response, started, deadline=started + args.timeout)
                result.http_status = response.status
        except urllib.error.HTTPError as exc:
            result = ChatResult(http_status=exc.code, error=f"HTTP {exc.code}: {_error_message(exc.read())}")
            result.client_total_ms = (time.monotonic() - started) * 1000.0
            if exc.code == 429:
                result.rate_limited = True
                retry_after = exc.headers.get("Retry-After", "")
                if args.honor_retry_after and attempts <= args.max_retries:
                    try:
                        wait = float(retry_after)
                    except ValueError:
                        wait = 1.0
                    time.sleep(min(max(wait, 1.0), MAX_RETRY_AFTER_S) + random.uniform(0, 0.25))
                    continue
        except (urllib.error.URLError, OSError, TimeoutError) as exc:
            reason = getattr(exc, "reason", exc)
            result = ChatResult(error=f"connection error: {reason}")
            result.client_total_ms = (time.monotonic() - started) * 1000.0
        result.attempts = attempts
        return result


def run_benchmark(args) -> int:
    base = args.url.rstrip("/")
    endpoint = base + CHAT_PATH
    body = json.dumps(
        {
            "model": args.model,
            "messages": [{"role": "user", "content": args.prompt}],
            "max_tokens": args.max_tokens,
        }
    ).encode("utf-8")
    if args.concurrency > 2 and not args.honor_retry_after:
        print(
            "note: gateways allow 2 concurrent streams per client IP by default; "
            "extra streams return HTTP 429 (use --honor-retry-after to wait and retry).",
            file=sys.stderr,
        )
    done = [0]
    lock = threading.Lock()

    def task(_index: int) -> ChatResult:
        result = run_one(args, endpoint, body)
        if not args.quiet:
            with lock:
                done[0] += 1
                mark = "ok" if result.ok else ("429" if result.rate_limited else "fail")
                print(f"\r  {done[0]}/{args.requests} ({mark})   ", end="", file=sys.stderr, flush=True)
        return result

    wall_started = time.monotonic()
    with ThreadPoolExecutor(max_workers=args.concurrency) as pool:
        results = list(pool.map(task, range(args.requests)))
    wall_s = time.monotonic() - wall_started
    if not args.quiet:
        print(file=sys.stderr)

    summary = summarize(results, args.model)
    if args.json:
        print(json.dumps({"target": base, "wall_s": wall_s, **summary}, indent=2))
    else:
        print(render_summary(summary, base, args, wall_s))
    sys.stdout.flush()
    if args.model.lower() == "auto" and any(
        r.http_status == 400 and r.error and "not available" in r.error for r in results
    ):
        print(
            "hint: this gateway predates server-side Auto selection; pass a concrete "
            f"--model (GET {base}/api/gateway/models lists them).",
            file=sys.stderr,
        )
    return 0 if summary["completed"] else 1


# ---------------------------------------------------------------------------
# Offline self-test
# ---------------------------------------------------------------------------


class _FakeClock:
    def __init__(self, ticks: List[float]):
        self._ticks = list(ticks)
        self._last = self._ticks[-1] if self._ticks else 0.0

    def __call__(self) -> float:
        if self._ticks:
            self._last = self._ticks.pop(0)
        return self._last


def _sse(*frames: str, crlf: bool = False) -> io.BytesIO:
    newline = "\r\n" if crlf else "\n"
    return io.BytesIO((newline.join(frames) + newline).encode("utf-8"))


def _reference_percentile(values: List[float], pct: int) -> float:
    data = sorted(values)
    if len(data) == 1:
        return float(data[0])
    position = (len(data) - 1) * pct / 100.0
    low = int(position)
    high = min(low + 1, len(data) - 1)
    return data[low] + (data[high] - data[low]) * (position - low)


def self_test() -> int:
    checks = 0

    def check(condition: bool, label: str) -> None:
        nonlocal checks
        if not condition:
            raise AssertionError(label)
        checks += 1

    def close(a: Optional[float], b: float) -> bool:
        return a is not None and abs(a - b) < 1e-9

    # Percentile math.
    one_to_hundred = [float(v) for v in range(1, 101)]
    check(close(percentile(one_to_hundred, 50), 50.5), "p50 of 1..100")
    check(close(percentile(one_to_hundred, 95), 95.05), "p95 of 1..100")
    check(close(percentile(one_to_hundred, 99), 99.01), "p99 of 1..100")
    check(close(percentile([20.0, 10.0], 50), 15.0), "p50 of two values")
    check(close(percentile([10.0, 20.0], 95), 19.5), "p95 of two values")
    check(close(percentile([10.0, 20.0], 99), 19.9), "p99 of two values")
    check(close(percentile([42.0], 99), 42.0), "single value")
    check(percentile([], 50) is None, "empty input")
    rng = random.Random(7)
    for _ in range(200):
        sample = [rng.uniform(0, 5000) for _ in range(rng.randint(2, 60))]
        for p in PERCENTILES:
            check(close(percentile(sample, p), _reference_percentile(sample, p)), f"random p{p}")

    # SSE framing: comments, CRLF, multi-line data, named events, trailing junk.
    events = list(
        iter_sse(
            _sse(": keepalive", "event: catalog", "data: {\"a\":", "data: 1}", "", "data: x", "", "data: dropped", crlf=True)
        )
    )
    check(events == [("catalog", "{\"a\":\n1}"), ("message", "x")], "SSE framing")

    # Current gateway: server stage timings + served model.
    stream = _sse(
        'data: {"helpers":[{"kind":"calc"}]}', "",
        ": keep-alive", "",
        'data: {"status":"queued","position":2,"depth":3}', "",
        'data: {"status":"loading"}', "",
        'data: {"token":"The"}', "",
        'data: {"token":" sky"}', "",
        'data: {"done":true,"model":"qwen3-8b","route":"public_pool","verification":"receipt_verified",'
        '"latency_ms":2400,"queue_wait_ms":900,"ttft_ms":1300,"generation_ms":1100}', "",
    )
    r = consume_chat_stream(stream, 0.0, clock=_FakeClock([0.1, 0.2, 0.3, 1.25, 1.4, 2.5]))
    check(r.ok and r.done and r.error is None, "current: ok")
    check(r.model == "qwen3-8b" and r.route == "public_pool", "current: model + route")
    check(r.verification == "receipt_verified", "current: verification")
    check(r.tokens == 2 and r.statuses == ["queued", "loading"], "current: tokens + statuses")
    check(r.metric("queue_wait_ms") == (900.0, "server"), "current: queue wait")
    check(r.metric("ttft_ms") == (1300.0, "server"), "current: server ttft wins")
    check(r.metric("generation_ms") == (1100.0, "server"), "current: generation")
    check(r.metric("total_ms") == (2400.0, "server"), "current: total")
    check(close(r.client_ttft_ms, 1250.0), "current: client ttft recorded")

    # Older gateway: only latency_ms -> client TTFT fallback, stages unavailable.
    stream = _sse(
        'data: {"token":"Hi"}', "",
        'data: {"done":true,"route":"public_pool","verification":"canary_qualified","latency_ms":3000}', "",
    )
    r = consume_chat_stream(stream, 10.0, clock=_FakeClock([10.8, 13.0]))
    check(r.ok and not r.reports_stage_timings, "older: ok without stage timings")
    check(r.metric("ttft_ms")[1] == "client" and close(r.metric("ttft_ms")[0], 800.0), "older: client ttft")
    check(r.metric("queue_wait_ms") == (None, "n/a"), "older: queue wait n/a")
    check(r.metric("generation_ms") == (None, "n/a"), "older: generation n/a")
    check(r.metric("total_ms") == (3000.0, "server"), "older: total from latency_ms")

    # Terminal error; null ttft when no token arrived.
    stream = _sse(
        'data: {"done":true,"model":"gemma-4-12b","route":"public_pool","verification":"unverified",'
        '"latency_ms":120000,"queue_wait_ms":0,"ttft_ms":null,"generation_ms":0,"error":"Request timed out."}', "",
    )
    r = consume_chat_stream(stream, 0.0, clock=_FakeClock([120.0]))
    check(not r.ok and r.error == "Request timed out.", "error: terminal error")
    check(r.reports_stage_timings and r.ttft_ms is None, "error: null ttft parsed")
    check(r.metric("ttft_ms") == (None, "n/a"), "error: ttft n/a")

    # Stream cut before the terminal frame; client total falls back to the clock.
    r = consume_chat_stream(_sse('data: {"token":"a"}', ""), 0.0, clock=_FakeClock([0.5, 0.9]))
    check(not r.ok and r.error == "stream ended without a terminal frame", "cut: error")
    check(r.metric("total_ms") == (900.0, "client"), "cut: client total fallback")

    # Aggregation: completion rate, verification, model distribution.
    def done(model: str, verification: str, total: float) -> ChatResult:
        return ChatResult(ok=True, done=True, model=model, route="public_pool", verification=verification,
                          latency_ms=total, queue_wait_ms=0.0, ttft_ms=total / 2, generation_ms=total / 2,
                          reports_stage_timings=True)

    results = [
        done("qwen3-8b", "receipt_verified", 1000.0),
        done("qwen3-8b", "receipt_verified", 2000.0),
        done("gemma-4-12b", "canary_qualified", 3000.0),
        ChatResult(done=True, route="public_pool", verification="unverified", error="Public pool stream interrupted."),
        ChatResult(http_status=429, rate_limited=True, error="HTTP 429: Please try again later."),
    ]
    s = summarize(results, "auto")
    check(s["requests"] == 5 and s["completed"] == 3 and close(s["completion_rate"], 0.6), "agg: completion")
    check(s["failed"] == 1 and s["rate_limited"] == 1, "agg: failed vs rate-limited")
    check(s["verification"] == {"receipt_verified": 2, "canary_qualified": 1, "unverified": 1}, "agg: verification")
    check(s["models"] == {"qwen3-8b": 2, "gemma-4-12b": 1} and s["served_model_reported"], "agg: models")
    check(close(s["metrics"]["total_ms"]["p50"], 2000.0), "agg: total p50")
    check(s["errors"] == {"Public pool stream interrupted.": 1}, "agg: errors exclude 429")
    rendered = render_summary(s, "http://127.0.0.1:8788", argparse.Namespace(
        model="auto", concurrency=2, requests=5, max_tokens=64), 1.0)
    check("qwen3-8b 2 (66.7%)" in rendered and "3/5 (60.0%)" in rendered, "render: summary text")

    print(f"bench-gateway dry-run: {checks} checks passed (percentiles, SSE parser, fallbacks, aggregation)")
    return 0


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def positive_int(text: str) -> int:
    value = int(text)
    if value < 1:
        raise argparse.ArgumentTypeError("must be >= 1")
    return value


def positive_float(text: str) -> float:
    value = float(text)
    if value <= 0:
        raise argparse.ArgumentTypeError("must be > 0")
    return value


def ip_address(text: str) -> str:
    try:
        return str(ipaddress.ip_address(text))
    except ValueError as exc:
        raise argparse.ArgumentTypeError(str(exc)) from exc


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(
        description="Benchmark a LUCID Web Chat Gateway (POST /api/gateway/chat, SSE).",
        formatter_class=argparse.ArgumentDefaultsHelpFormatter,
    )
    parser.add_argument("--url", help="gateway base URL, e.g. http://127.0.0.1:8788 or https://chat.example.org")
    parser.add_argument("--concurrency", type=positive_int, default=2, help="parallel chats")
    parser.add_argument("--requests", type=positive_int, default=6, help="total chats to send")
    parser.add_argument("--model", default="auto", help="public model ID, or 'auto' for gateway-side selection")
    parser.add_argument("--prompt", default=DEFAULT_PROMPT, help="user message sent with every chat")
    parser.add_argument("--max-tokens", type=positive_int, default=128, help="reply cap (gateways clamp to 2048)")
    parser.add_argument("--timeout", type=positive_float, default=180.0, help="per-chat client timeout in seconds")
    parser.add_argument("--forwarded-for", type=ip_address, metavar="IP",
                        help="send X-Forwarded-For (only for loopback calls behind --web-gateway-trusted-proxy)")
    parser.add_argument("--honor-retry-after", action="store_true", help="on HTTP 429, wait Retry-After and retry")
    parser.add_argument("--max-retries", type=int, default=5, help="429 retries per chat with --honor-retry-after")
    parser.add_argument("--json", action="store_true", help="print the summary as JSON")
    parser.add_argument("--quiet", action="store_true", help="no progress line on stderr")
    parser.add_argument("--dry-run", action="store_true", help="offline self-test of the parser and percentile math")
    args = parser.parse_args(argv)

    if args.dry_run:
        return self_test()
    if not args.url:
        parser.error("--url is required (or use --dry-run)")
    if not args.url.startswith(("http://", "https://")):
        parser.error("--url must start with http:// or https://")
    return run_benchmark(args)


if __name__ == "__main__":
    sys.exit(main())
