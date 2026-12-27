#!/usr/bin/env python3
"""Local diagnostic CLI for RELAY telemetry (packet loss, disconnects, link health).

Reads the plugin's rotating local JSONL log (`relay.jsonl` + `relay.1.jsonl`)
with zero cloud credentials required, and can optionally parse or run a live
`wrangler tail` stream from `apps/relay-web`.
"""

from __future__ import annotations

import argparse
from collections import Counter, defaultdict
from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import time
from typing import Any, Iterator


def default_log_path() -> Path:
    env = os.environ.get("RELAY_LOG_PATH", "").strip()
    if env and env.lower() not in ("off", "none", "0"):
        return Path(env)
    sysname = platform.system()
    if sysname == "Darwin":
        return Path.home() / "Library" / "Logs" / "Matari" / "RELAY" / "relay.jsonl"
    if sysname == "Windows":
        base = os.environ.get("LOCALAPPDATA") or str(Path.home() / "AppData" / "Local")
        return Path(base) / "Matari" / "RELAY" / "relay.jsonl"
    xdg = os.environ.get("XDG_STATE_HOME", "").strip()
    base = Path(xdg) if xdg else Path.home() / ".local" / "state"
    return base / "matari" / "relay" / "relay.jsonl"


def rotated_path(path: Path) -> Path:
    if path.suffix:
        return path.with_name(f"{path.stem}.1{path.suffix}")
    return path.with_name(f"{path.name}.1")


def parse_duration_secs(spec: str) -> float:
    spec = spec.strip().lower()
    if not spec:
        return 0.0
    mult = {"s": 1.0, "m": 60.0, "h": 3600.0, "d": 86400.0}
    if spec[-1] in mult:
        return float(spec[:-1]) * mult[spec[-1]]
    return float(spec)


def fmt_ts(ts_ms: int | float | None) -> str:
    if not ts_ms:
        return "??:??:??"
    dt = datetime.fromtimestamp(float(ts_ms) / 1000.0).astimezone()
    return dt.strftime("%Y-%m-%d %H:%M:%S")


def fmt_hms(ts_ms: int | float | None) -> str:
    if not ts_ms:
        return "??:??:??"
    dt = datetime.fromtimestamp(float(ts_ms) / 1000.0).astimezone()
    return dt.strftime("%H:%M:%S")


def iter_jsonl(path: Path, since_ms: int | None = None) -> Iterator[dict[str, Any]]:
    files = [p for p in (rotated_path(path), path) if p.exists()]
    for fp in files:
        with fp.open("r", encoding="utf-8", errors="replace") as f:
            for line in f:
                line = line.strip()
                if not line or not line.startswith("{"):
                    continue
                try:
                    obj = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if not isinstance(obj, dict):
                    continue
                ts = obj.get("ts")
                if since_ms is not None and isinstance(ts, (int, float)) and ts < since_ms:
                    continue
                yield obj


def iter_wrangler_json(text: str) -> Iterator[dict[str, Any]]:
    """Decode Cloudflare `wrangler tail --format json` concatenated pretty JSON objects."""
    dec = json.JSONDecoder()
    idx = 0
    n = len(text)
    while idx < n:
        start = text.find("{", idx)
        if start == -1:
            break
        try:
            obj, end = dec.raw_decode(text, start)
        except json.JSONDecodeError:
            idx = start + 1
            continue
        if isinstance(obj, dict):
            yield obj
        idx = end


def fmt_ms(v: Any) -> str:
    return f"{v}ms" if v is not None else "-"


def is_issue_event(ev: dict[str, Any]) -> bool:
    kind = ev.get("ev")
    if kind in ("signal_down", "peer_drop", "guest_retry"):
        return ev.get("reason") not in ("stopped", "signal_leave") or ev.get("code") not in (None, 1000, 1001)
    if kind == "ice_state":
        return ev.get("state") == "disconnected"
    if kind == "signal_event":
        return ev.get("kind") in ("no-host", "taken", "denied", "error", "leave_kept_live", "ice_kept_live", "host_kept_live")
    if kind == "link":
        loss_keys = ("underruns", "lostFrames", "lossEvents", "decodeErrs", "iceDrops", "txErrs", "udpSendErrs", "remoteLost", "egressLossPct", "ingressLossPct")
        if any((ev.get(k) or 0) > 0 for k in loss_keys):
            return True
        for p in ev.get("peers") or []:
            if isinstance(p, dict) and any((p.get(k) or 0) > 0 for k in loss_keys):
                return True
    return False


def format_local_event(ev: dict[str, Any]) -> str:
    ts = fmt_hms(ev.get("ts"))
    inst = ev.get("inst", "?")
    kind = ev.get("ev", "?")
    if kind == "session_open":
        return f"[{ts}] #{inst} OPEN role={ev.get('role')} auto={ev.get('auto')} room={ev.get('room')} v={ev.get('ver')} os={ev.get('os')}"
    if kind == "signal_up":
        return f"[{ts}] #{inst} SIGNAL_UP site={ev.get('site')}"
    if kind == "signal_down":
        return (
            f"[{ts}] #{inst} SIGNAL_DOWN reason={ev.get('reason')} code={ev.get('code')} "
            f"upMs={ev.get('upMs')} eintr={ev.get('eintr')} err={ev.get('err') or ev.get('closeReason') or ''}"
        ).rstrip()
    if kind == "ice_state":
        who = ev.get("id") or ev.get("role") or "?"
        return f"[{ts}] #{inst} ICE who={who} kind={ev.get('kind', '')} state={ev.get('state')}"
    if kind in ("peer_drop", "guest_retry"):
        return (
            f"[{ts}] #{inst} {kind.upper()} id={ev.get('id', 'guest')} reason={ev.get('reason')} "
            f"code={ev.get('code')} tx={ev.get('txPkts')} rx={ev.get('rxPkts')} "
            f"iceDrops={ev.get('iceDrops')} txErrs={ev.get('txErrs')}"
        )
    if kind == "signal_event":
        extra = {k: v for k, v in ev.items() if k not in ("ts", "pid", "inst", "ev", "kind")}
        return f"[{ts}] #{inst} SIGNAL_EVENT {ev.get('kind')} {extra}"
    if kind == "link":
        peers = ev.get("peers")
        if isinstance(peers, list):
            parts = []
            for p in peers:
                if not isinstance(p, dict):
                    continue
                parts.append(
                    f"{p.get('kind')}:{p.get('id')}(opus={p.get('opusKbps')}k red={p.get('red')} "
                    f"rtt={fmt_ms(p.get('rttMs'))} tx={p.get('txPkts')} rx={p.get('rxPkts')} "
                    f"remLost={p.get('remoteLost')} plc={p.get('lostFrames')} "
                    f"ur={p.get('underruns')} iceDrops={p.get('iceDrops')})"
                )
            return (
                f"[{ts}] #{inst} HOST_LINK cap={ev.get('capKbps')}k live={ev.get('live')} "
                f"ur={ev.get('underruns')} udpErr={ev.get('udpSendErrs')} peers=[{', '.join(parts)}]"
            )
        return (
            f"[{ts}] #{inst} GUEST_LINK cap={ev.get('capKbps')}k est={ev.get('estKbps')}k "
            f"opus={ev.get('opusKbps')}k red={ev.get('red')} rtt={fmt_ms(ev.get('rttMs'))} "
            f"tx={ev.get('txPkts')} rx={ev.get('rxPkts')} remLost={ev.get('remoteLost')} "
            f"plc={ev.get('lostFrames')}({ev.get('lossEvents')}ev) late={ev.get('lateDrops')} "
            f"decErr={ev.get('decodeErrs')} buf={fmt_ms(ev.get('bufMs'))} ur={ev.get('underruns')} "
            f"iceDrops={ev.get('iceDrops')} udpErr={ev.get('udpSendErrs')}"
        )
    return f"[{ts}] #{inst} {kind} {json.dumps(ev, separators=(',', ':'))}"


def cmd_status(path: Path, since_ms: int | None) -> int:
    events = list(iter_jsonl(path, since_ms))
    print(f"Log file: {path} ({'exists' if path.exists() else 'not created yet'})")
    if not events:
        print("No local RELAY telemetry events recorded yet. Load/restart RELAY in your DAW and connect to a room.")
        return 0

    print(f"Events: {len(events)} ({fmt_ts(events[0].get('ts'))} -> {fmt_ts(events[-1].get('ts'))})")
    counts = Counter(e.get("ev", "?") for e in events)
    print("Breakdown:", ", ".join(f"{k}={v}" for k, v in counts.most_common()))

    sessions: dict[tuple[Any, Any], list[dict[str, Any]]] = defaultdict(list)
    for e in events:
        sessions[(e.get("pid"), e.get("inst"))].append(e)

    print(f"\nSessions ({len(sessions)}):")
    for (pid, inst), evs in list(sessions.items())[-10:]:
        opened = next((e for e in evs if e.get("ev") == "session_open"), {})
        sig_downs = [e for e in evs if e.get("ev") == "signal_down" and e.get("reason") != "stopped"]
        ice_drops = [e for e in evs if e.get("ev") == "ice_state" and e.get("state") == "disconnected"]
        peer_drops = [e for e in evs if e.get("ev") in ("peer_drop", "guest_retry")]
        kept_live = [e for e in evs if e.get("ev") == "signal_event" and str(e.get("kind", "")).endswith("kept_live")]
        last_link = next((e for e in reversed(evs) if e.get("ev") == "link"), None)
        room = opened.get("room", "?")
        role = opened.get("role", "?")
        t0, t1 = fmt_hms(evs[0].get("ts")), fmt_hms(evs[-1].get("ts"))
        print(
            f"  pid={pid} #{inst} [{t0}..{t1}] room={room} role={role} "
            f"sigDrops={len(sig_downs)} iceDrops={len(ice_drops)} drops={len(peer_drops)} keptLive={len(kept_live)}"
        )
        if last_link:
            print(f"    last: {format_local_event(last_link)}")
        if sig_downs:
            reasons = Counter(f"{e.get('reason')}:{e.get('code') or ''}" for e in sig_downs)
            print(f"    sigDrop reasons: {dict(reasons)}")

    issues = [e for e in events if is_issue_event(e)]
    if issues:
        print(f"\nRecent issues ({len(issues)} total, showing last 15):")
        for e in issues[-15:]:
            print(" ", format_local_event(e))
    else:
        print("\nNo disconnects, packet loss, or underruns recorded in this window.")
    return 0


def cmd_issues(path: Path, since_ms: int | None, limit: int) -> int:
    events = [e for e in iter_jsonl(path, since_ms) if is_issue_event(e)]
    print(f"Log file: {path} | issues found: {len(events)}")
    for e in events[-limit:]:
        print(format_local_event(e))
    return 0


def cmd_tail(path: Path) -> int:
    print(f"Tailing {path} (Ctrl-C to stop)...")
    pos = path.stat().st_size if path.exists() else 0
    try:
        while True:
            if path.exists():
                size = path.stat().st_size
                if size < pos:
                    pos = 0
                if size > pos:
                    with path.open("r", encoding="utf-8", errors="replace") as f:
                        f.seek(pos)
                        for line in f:
                            line = line.strip()
                            if not line.startswith("{"):
                                continue
                            try:
                                ev = json.loads(line)
                            except json.JSONDecodeError:
                                continue
                            if isinstance(ev, dict):
                                print(format_local_event(ev), flush=True)
                        pos = f.tell()
            time.sleep(0.25)
    except KeyboardInterrupt:
        return 0


def summarize_cloud_events(objs: list[dict[str, Any]], room_filter: str | None) -> int:
    rows: list[tuple[int, dict[str, Any]]] = []
    for o in objs:
        ts = int(o.get("eventTimestamp") or 0)
        for lg in o.get("logs") or []:
            for msg in lg.get("message") or []:
                if not isinstance(msg, str) or not msg.startswith("{"):
                    continue
                try:
                    d = json.loads(msg)
                except json.JSONDecodeError:
                    continue
                if not isinstance(d, dict):
                    continue
                if room_filter and d.get("name") != room_filter and d.get("room") != room_filter:
                    continue
                rows.append((ts, d))
    rows.sort(key=lambda x: x[0])
    if not rows:
        print("No matching signaling log events found.")
        return 0

    print(f"Cloud events: {len(rows)} ({fmt_ts(rows[0][0])} -> {fmt_ts(rows[-1][0])})")
    counts = Counter(d.get("ev", "?") for _, d in rows)
    print("Breakdown:", ", ".join(f"{k}={v}" for k, v in counts.most_common()))

    leaves = Counter()
    issues: list[str] = []
    for ts, d in rows:
        ev = d.get("ev")
        hms = fmt_hms(ts)
        rm = d.get("name") or d.get("room") or "?"
        if ev == "leave":
            code = d.get("code")
            leaves[f"{d.get('role')}:{d.get('kind') or ''}:{code}"] += 1
            if code in (1005, 1006, 1008, 4002, None):
                issues.append(f"[{hms}] LEAVE rm={rm} role={d.get('role')} kind={d.get('kind')} id={d.get('id')} code={code} who={d.get('who')}")
        elif ev == "client":
            seen = d.get("seen") or {}
            step = seen.get("step")
            lost = seen.get("lost") or 0
            pat = seen.get("patched") or 0
            stun_err = seen.get("stunErrors") or 0
            if step in ("fail", "socket-closed", "pong-timeout", "ice-failed-retry") or lost > 0 or pat >= 2 or stun_err > 0:
                issues.append(
                    f"[{hms}] CLIENT rm={rm} {d.get('country')}/{d.get('region')} step={step} "
                    f"sid={seen.get('sid')} code={seen.get('code')} keptLive={seen.get('keptLive')} "
                    f"kbps={seen.get('kbps')} lost={lost} pat={pat}% rtt={fmt_ms(seen.get('rttMs'))} "
                    f"volDb={seen.get('volDb')} muted={seen.get('muted')} stunErr={stun_err} reason={seen.get('reason')}"
                )
        elif ev == "link":
            issues.append(f"[{hms}] LINK rm={rm} role={d.get('role')} who={d.get('who')} cap={d.get('capKbps')}k ur={d.get('underruns')} peers={d.get('peers')}")

    if leaves:
        print("Disconnect codes:", dict(leaves))
    if issues:
        print(f"\nNotable cloud events ({len(issues)} total, showing last 40):")
        for line in issues[-40:]:
            print(" ", line)
    return 0


def cmd_cloud(file_path: str | None, seconds: int, room_filter: str | None) -> int:
    if file_path:
        raw = Path(file_path).read_text(encoding="utf-8", errors="replace")
        return summarize_cloud_events(list(iter_wrangler_json(raw)), room_filter)

    web_dir = Path(__file__).resolve().parent.parent / "apps" / "relay-web"
    if not web_dir.exists():
        print(f"relay-web directory not found at {web_dir}", file=sys.stderr)
        return 1
    print(f"Capturing live wrangler tail for {seconds}s from {web_dir}...")
    try:
        proc = subprocess.run(
            ["bunx", "wrangler", "tail", "relay-link", "--format", "json"],
            cwd=str(web_dir),
            capture_output=True,
            text=True,
            timeout=seconds,
        )
        stdout, stderr = proc.stdout, proc.stderr
    except subprocess.TimeoutExpired as exc:
        stdout = (exc.stdout or b"").decode("utf-8", errors="replace") if isinstance(exc.stdout, bytes) else (exc.stdout or "")
        stderr = (exc.stderr or b"").decode("utf-8", errors="replace") if isinstance(exc.stderr, bytes) else (exc.stderr or "")
    objs = list(iter_wrangler_json(stdout))
    if not objs:
        print(f"No live events arrived in {seconds}s.")
        if stderr.strip():
            print("wrangler stderr:", stderr.strip()[:400])
        return 0
    return summarize_cloud_events(objs, room_filter)


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description="Inspect local RELAY telemetry and disconnects.")
    p.add_argument("--path", type=Path, default=default_log_path(), help="Path to local relay.jsonl")
    p.add_argument("--since", type=str, default="", help="Time window (e.g. 30m, 2h, 1d)")
    sub = p.add_subparsers(dest="cmd")

    sub.add_parser("status", help="Summarize recent local RELAY sessions and issues (default)")
    pi = sub.add_parser("issues", help="Show disconnects, packet loss, ICE drops, and underruns")
    pi.add_argument("--limit", type=int, default=50)
    sub.add_parser("tail", help="Live-tail local relay.jsonl")
    pc = sub.add_parser("cloud", help="Inspect a saved or live wrangler tail JSON stream")
    pc.add_argument("--file", type=str, default=None, help="Parse a saved wrangler tail --format json file")
    pc.add_argument("--seconds", type=int, default=30, help="Live tail duration in seconds")
    pc.add_argument("--room", type=str, default=None, help="Filter to a single room slug or hash")

    args = p.parse_args(argv)
    since_ms = None
    if args.since:
        secs = parse_duration_secs(args.since)
        since_ms = int((datetime.now(timezone.utc) - timedelta(seconds=secs)).timestamp() * 1000)

    cmd = args.cmd or "status"
    if cmd == "status":
        return cmd_status(args.path, since_ms)
    if cmd == "issues":
        return cmd_issues(args.path, since_ms, args.limit)
    if cmd == "tail":
        return cmd_tail(args.path)
    if cmd == "cloud":
        return cmd_cloud(args.file, args.seconds, args.room)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
