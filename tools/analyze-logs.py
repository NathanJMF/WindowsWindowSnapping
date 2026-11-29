#!/usr/bin/env python3
"""Summarize WindowsWindowSnapping (wws) TRACE/FRAME JSONL debug logs.

Usage:
  wws.exe run --debug-log snaps.jsonl
  python tools/analyze-logs.py snaps.jsonl [--json]

Modeled after UbuntuWindowSnapping's tools/analyze-logs.py and extended for
Windows DWM/DirectComposition telemetry:
  - Per-app snap counts and motion lengths (median / p90 / max ms)
  - Handover timing (% of motion), fade length (ms), and post-handover redraws
  - Frame intervals / gaps (median / p90 / worst frame gap ms)
  - Frame handler cost (p50 / p90 / max us)
  - Animation tier usage breakdown (e.g. tier1 / tier2 / instant / fallback)
  - Learned follow-up delays and maximize/state covers
  - Errors, warnings, and cancellations summary

Accepted log line formats:
  1. `wws` / `uws` prefixed text + JSON (matching `src/core/trace.rs`):
       12.345678 wws: TRACE {"phase": "animate", ...}
       12.362345 wws: FRAME {"elapsed": 16.7, ...}
       1732900000.123 TRACE {"phase": "animate", ...}
  2. Pure JSONL objects with a "kind" / "type" / "event" field ("TRACE" or "FRAME")
     and optional timestamp field ("ts", "ts_ms", "ts_us", "timestamp", "time_ms"):
       {"kind": "TRACE", "ts_ms": 12345.6, "phase": "animate", ...}
       {"kind": "FRAME", "ts_ms": 12362.2, "gap_us": 16600, "cost_us": 420, ...}
"""

from __future__ import annotations

import argparse
import collections
import json
import re
import statistics
import sys
from pathlib import Path
from typing import Any

PREFIXED_LINE = re.compile(
    r"^\s*(?:(?P<stamp>\d+(?:\.\d+)?)\s+)?(?:[^\s{]+\s+){0,8}(?P<kind>TRACE|FRAME|ERROR|WARN)\s+(?P<json>\{.*\})\s*$"
)


def percentile(values: list[float], p: float) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    idx = min(len(ordered) - 1, int(p * len(ordered)))
    return ordered[idx]


def fmt_stats(values: list[float], unit: str = "") -> str:
    if not values:
        return "-"
    p50 = statistics.median(values)
    p90 = percentile(values, 0.90)
    mx = max(values)
    return f"p50 {p50:.1f}{unit}, p90 {p90:.1f}{unit}, max {mx:.1f}{unit}"


def extract_timestamp_sec(prefix_stamp: str | None, data: dict[str, Any]) -> float | None:
    if prefix_stamp is not None:
        val = float(prefix_stamp)
        # Heuristic: >1e12 is likely microseconds or milliseconds epoch
        if val > 1e14:
            return val / 1e6
        if val > 1e11:
            return val / 1e3
        return val
    for key, scale in (
        ("ts_us", 1e-6),
        ("timestamp_us", 1e-6),
        ("ts_ms", 1e-3),
        ("timestamp_ms", 1e-3),
        ("time_ms", 1e-3),
        ("elapsed_ms", 1e-3),
        ("ts", 1.0),
        ("timestamp", 1.0),
    ):
        if key in data and isinstance(data[key], (int, float)):
            v = float(data[key])
            if key in ("ts", "timestamp") and v > 1e14:
                return v / 1e6
            if key in ("ts", "timestamp") and v > 1e11:
                return v / 1e3
            return v * scale
    return None


def parse_line(line: str) -> tuple[str, float | None, dict[str, Any]] | None:
    stripped = line.strip()
    if not stripped:
        return None

    m = PREFIXED_LINE.match(stripped)
    if m:
        try:
            data = json.loads(m.group("json"))
        except json.JSONDecodeError:
            return None
        if not isinstance(data, dict):
            return None
        kind = m.group("kind").upper()
        stamp = extract_timestamp_sec(m.group("stamp"), data)
        return kind, stamp, data

    if stripped.startswith("{") and stripped.endswith("}"):
        try:
            data = json.loads(stripped)
        except json.JSONDecodeError:
            return None
        if not isinstance(data, dict):
            return None
        raw_kind = str(
            data.get("kind")
            or data.get("type")
            or data.get("record")
            or data.get("level")
            or ""
        ).upper()
        if raw_kind in ("TRACE", "FRAME", "ERROR", "WARN"):
            kind = raw_kind
        elif "frame_gap_us" in data or "gap_us" in data or "cost_us" in data or "curve" in data:
            kind = "FRAME"
        elif "phase" in data or "error" in data:
            kind = "TRACE"
        else:
            return None
        stamp = extract_timestamp_sec(None, data)
        return kind, stamp, data

    return None


def extract_cost_us(frame: dict[str, Any]) -> float | None:
    for key in ("cost_us", "handler_cost_us", "cost"):
        val = frame.get(key)
        if isinstance(val, (int, float)):
            return float(val)
    for key in ("cost_ms", "handler_cost_ms"):
        val = frame.get(key)
        if isinstance(val, (int, float)):
            return float(val) * 1000.0
    return None


def extract_gap_ms(frame: dict[str, Any]) -> float | None:
    for key in ("gap_ms", "frame_gap_ms", "dt_ms"):
        val = frame.get(key)
        if isinstance(val, (int, float)):
            return float(val)
    for key in ("gap_us", "frame_gap_us", "dt_us"):
        val = frame.get(key)
        if isinstance(val, (int, float)):
            return float(val) / 1000.0
    return None


def normalize_tier(raw: Any) -> str | None:
    if raw is None:
        return None
    if isinstance(raw, int):
        return f"tier{raw}"
    text = str(raw).strip().lower()
    return text if text else None


def load_logs(paths: list[Path]) -> dict[str, Any]:
    snaps: list[dict[str, Any]] = []
    covers: list[dict[str, Any]] = []
    follow: dict[tuple[str, str], list[float]] = collections.defaultdict(list)
    tier_counts: collections.Counter[str] = collections.Counter()
    errors: list[dict[str, Any]] = []
    cancellations = 0
    unattached_frames: list[tuple[float | None, dict[str, Any]]] = []
    current: dict[str, Any] | None = None

    for path in paths:
        with path.open("r", encoding="utf-8-sig", errors="replace") as fh:
            for line_no, line in enumerate(fh, start=1):
                parsed = parse_line(line)
                if not parsed:
                    continue
                kind, stamp, data = parsed

                # Error / warning detection
                level = str(data.get("level", "")).lower()
                phase = str(data.get("phase", "")).lower()
                if kind == "ERROR" or level == "error" or phase == "error" or bool(data.get("error")):
                    errors.append({
                        "file": str(path),
                        "line": line_no,
                        "phase": data.get("phase"),
                        "app": data.get("app"),
                        "message": data.get("error") or data.get("message") or data.get("reason") or str(data),
                    })
                    continue

                if kind == "TRACE":
                    if phase in ("animate", "snap", "reveal_start", "animate_start"):
                        tier = normalize_tier(data.get("tier") or data.get("mode"))
                        if tier:
                            tier_counts[tier] += 1
                        current = {
                            "app": str(data.get("app") or data.get("process") or "unknown"),
                            "duration": data.get("duration") if data.get("duration") is not None else data.get("duration_ms"),
                            "from": data.get("from"),
                            "to": data.get("to"),
                            "tier": tier,
                            "frames": [],
                        }
                        snaps.append(current)
                    elif phase in ("cancel", "cancelled", "interrupt"):
                        cancellations += 1
                    elif phase in ("state-cover", "state_cover", "maximize-cover"):
                        covers.append(data)
                    elif phase in ("follow-up", "follow_up"):
                        learned = data.get("learned") if data.get("learned") is not None else data.get("learned_ms")
                        if isinstance(learned, (int, float)):
                            key = (str(data.get("app", "unknown")), str(data.get("id", data.get("hwnd", ""))))
                            follow[key].append(float(learned))
                    elif phase in ("animate_end", "reveal_end", "done"):
                        if current is not None:
                            if current["duration"] is None:
                                dur = data.get("duration") if data.get("duration") is not None else data.get("duration_ms") or data.get("elapsed_ms")
                                if isinstance(dur, (int, float)):
                                    current["duration"] = float(dur)
                            if current["tier"] is None:
                                tier = normalize_tier(data.get("tier") or data.get("mode"))
                                if tier:
                                    current["tier"] = tier
                                    tier_counts[tier] += 1
                    else:
                        tier = normalize_tier(data.get("tier"))
                        if tier and (current is None or current["tier"] is None):
                            tier_counts[tier] += 1
                            if current is not None:
                                current["tier"] = tier

                elif kind == "FRAME":
                    if current is not None:
                        if current["tier"] is None:
                            tier = normalize_tier(data.get("tier") or data.get("mode"))
                            if tier:
                                current["tier"] = tier
                                tier_counts[tier] += 1
                        current["frames"].append((stamp, data))
                    else:
                        tier = normalize_tier(data.get("tier") or data.get("mode"))
                        if tier:
                            tier_counts[tier] += 1
                        unattached_frames.append((stamp, data))

    return {
        "snaps": snaps,
        "covers": covers,
        "follow": follow,
        "tier_counts": tier_counts,
        "errors": errors,
        "cancellations": cancellations,
        "unattached_frames": unattached_frames,
    }


def summarize(loaded: dict[str, Any]) -> dict[str, Any]:
    snaps = loaded["snaps"]
    by_app: dict[str, list[dict[str, Any]]] = collections.defaultdict(list)
    for snap in snaps:
        if len(snap["frames"]) > 0 or snap.get("duration") is not None:
            by_app[snap["app"]].append(snap)

    all_durations: list[float] = []
    all_gaps_ms: list[float] = []
    all_costs_us: list[float] = []
    app_reports: dict[str, dict[str, Any]] = {}

    for app, group in sorted(by_app.items()):
        durations: list[float] = []
        handovers: list[float] = []
        fades: list[float] = []
        gaps_ms: list[float] = []
        costs_us: list[float] = []
        redrew_after = 0

        for snap in group:
            dur = snap.get("duration")
            if isinstance(dur, (int, float)) and dur > 0:
                durations.append(float(dur))
                all_durations.append(float(dur))

            frames_raw = snap["frames"]
            frames = [d for _, d in frames_raw]
            stamps = [t for t, _ in frames_raw]

            # Prefer explicit per-frame gap fields if logged; otherwise compute from timestamps.
            explicit_gaps = [g for g in (extract_gap_ms(d) for d in frames) if g is not None]
            if explicit_gaps:
                gaps_ms.extend(explicit_gaps)
                all_gaps_ms.extend(explicit_gaps)
            else:
                for i in range(1, len(stamps)):
                    if stamps[i] is not None and stamps[i - 1] is not None:
                        delta_ms = (stamps[i] - stamps[i - 1]) * 1000.0
                        if delta_ms >= 0:
                            gaps_ms.append(delta_ms)
                            all_gaps_ms.append(delta_ms)

            for d in frames:
                c = extract_cost_us(d)
                if c is not None:
                    costs_us.append(c)
                    all_costs_us.append(c)

            fade_start = next((i for i, d in enumerate(frames) if d.get("fadeFrom") is not None or d.get("fade_from") is not None), None)
            if fade_start is not None and isinstance(dur, (int, float)) and dur > 0:
                fade_from = frames[fade_start].get("fadeFrom")
                if fade_from is None:
                    fade_from = frames[fade_start].get("fade_from")
                handovers.append(float(fade_from) / float(dur))
                fade_ms = frames[fade_start].get("fadeMs", frames[fade_start].get("fade_ms", 0))
                fades.append(float(fade_ms))
                def since_damage(frame: dict[str, Any]) -> float | None:
                    val = frame.get("sinceDamage")
                    if val is None:
                        val = frame.get("since_damage")
                    return float(val) if isinstance(val, (int, float)) else None

                for i in range(fade_start + 1, len(frames)):
                    cur_sd = since_damage(frames[i])
                    prev_sd = since_damage(frames[i - 1])
                    if cur_sd is not None and prev_sd is not None and cur_sd < prev_sd:
                        redrew_after += 1
                        break

        app_reports[app] = {
            "snaps": len(group),
            "durations_ms": durations,
            "handover_pct": [100.0 * h for h in handovers],
            "fades_ms": fades,
            "redrew_after": redrew_after,
            "gaps_ms": gaps_ms,
            "costs_us": costs_us,
        }

    # Include any standalone FRAME records without an enclosing TRACE animate header
    unattached = loaded["unattached_frames"]
    if unattached:
        u_frames = [d for _, d in unattached]
        u_stamps = [t for t, _ in unattached]
        explicit_gaps = [g for g in (extract_gap_ms(d) for d in u_frames) if g is not None]
        if explicit_gaps:
            all_gaps_ms.extend(explicit_gaps)
        else:
            for i in range(1, len(u_stamps)):
                if u_stamps[i] is not None and u_stamps[i - 1] is not None:
                    delta_ms = (u_stamps[i] - u_stamps[i - 1]) * 1000.0
                    if delta_ms >= 0:
                        all_gaps_ms.append(delta_ms)
        for d in u_frames:
            c = extract_cost_us(d)
            if c is not None:
                all_costs_us.append(c)

    return {
        "total_snaps": len(snaps),
        "apps": app_reports,
        "all_durations_ms": all_durations,
        "all_gaps_ms": all_gaps_ms,
        "worst_frame_gap_ms": max(all_gaps_ms) if all_gaps_ms else None,
        "all_costs_us": all_costs_us,
        "tier_usage": dict(loaded["tier_counts"]),
        "cancellations": loaded["cancellations"],
        "errors": loaded["errors"],
        "follow": {f"{app}:{wid}": vals for (app, wid), vals in sorted(loaded["follow"].items())},
        "covers": loaded["covers"],
    }


def print_report(summary: dict[str, Any]) -> None:
    print(f"Total snaps: {summary['total_snaps']} (cancellations: {summary['cancellations']}, errors: {len(summary['errors'])})")

    if summary["all_durations_ms"]:
        print(f"Overall motion length : {fmt_stats(summary['all_durations_ms'], ' ms')}")
    if summary["all_gaps_ms"]:
        print(f"Overall frame gaps    : {fmt_stats(summary['all_gaps_ms'], ' ms')} (worst: {summary['worst_frame_gap_ms']:.1f} ms)")
    if summary["all_costs_us"]:
        print(f"Overall handler cost  : {fmt_stats(summary['all_costs_us'], ' us')}")

    tiers = summary["tier_usage"]
    if tiers:
        total_t = sum(tiers.values())
        tier_str = ", ".join(f"{k}={v} ({100.0 * v / total_t:.0f}%)" for k, v in sorted(tiers.items()))
        print(f"Tier usage            : {tier_str}")

    if summary["apps"]:
        print("")
        for app, rep in summary["apps"].items():
            print(f"{app}: {rep['snaps']} snaps, motion {fmt_stats(rep['durations_ms'], ' ms')}")
            if rep["handover_pct"]:
                print(f"  handover at {fmt_stats(rep['handover_pct'], '%')} of motion; fade {fmt_stats(rep['fades_ms'], ' ms')}")
                print(f"  app redrew after handover in {rep['redrew_after']} of {len(rep['handover_pct'])} snaps")
            if rep["gaps_ms"]:
                print(f"  frame gaps {fmt_stats(rep['gaps_ms'], ' ms')} (worst {max(rep['gaps_ms']):.1f} ms)")
            if rep["costs_us"]:
                print(f"  handler cost {fmt_stats(rep['costs_us'], ' us')}")

    for key, values in summary["follow"].items():
        print(f"follow-up learned for {key}: last {values[-1]:.1f} ms over {len(values)} samples")

    covers = summary["covers"]
    if covers:
        times = [float(c["ms"]) for c in covers if isinstance(c.get("ms"), (int, float))]
        settled = sum(1 for c in covers if c.get("settled"))
        print(f"maximize covers: {len(covers)}, settled {settled}, held {fmt_stats(times, ' ms')}")

    if summary["errors"]:
        print("")
        print(f"Errors ({len(summary['errors'])}):")
        for err in summary["errors"][:20]:
            print(f"  {err['file']}:{err['line']} [{err.get('phase') or 'error'}] {err['message']}")
        if len(summary["errors"]) > 20:
            print(f"  ... and {len(summary['errors']) - 20} more")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Summarize WindowsWindowSnapping TRACE/FRAME JSONL debug logs.")
    parser.add_argument("logfiles", nargs="+", type=Path, help="Path(s) to TRACE/FRAME JSONL log file(s)")
    parser.add_argument("--json", action="store_true", dest="as_json", help="Output summary as JSON")
    args = parser.parse_args(argv)

    missing = [str(p) for p in args.logfiles if not p.is_file()]
    if missing:
        print(f"Error: log file(s) not found: {', '.join(missing)}", file=sys.stderr)
        return 2

    loaded = load_logs(args.logfiles)
    summary = summarize(loaded)

    if args.as_json:
        out = {
            "total_snaps": summary["total_snaps"],
            "cancellations": summary["cancellations"],
            "error_count": len(summary["errors"]),
            "worst_frame_gap_ms": summary["worst_frame_gap_ms"],
            "tier_usage": summary["tier_usage"],
            "motion_ms": {
                "p50": statistics.median(summary["all_durations_ms"]) if summary["all_durations_ms"] else None,
                "p90": percentile(summary["all_durations_ms"], 0.90),
                "max": max(summary["all_durations_ms"]) if summary["all_durations_ms"] else None,
            },
            "frame_gap_ms": {
                "p50": statistics.median(summary["all_gaps_ms"]) if summary["all_gaps_ms"] else None,
                "p90": percentile(summary["all_gaps_ms"], 0.90),
                "max": max(summary["all_gaps_ms"]) if summary["all_gaps_ms"] else None,
            },
            "handler_cost_us": {
                "p50": statistics.median(summary["all_costs_us"]) if summary["all_costs_us"] else None,
                "p90": percentile(summary["all_costs_us"], 0.90),
                "max": max(summary["all_costs_us"]) if summary["all_costs_us"] else None,
            },
            "errors": summary["errors"],
        }
        print(json.dumps(out, indent=2))
    else:
        print_report(summary)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
