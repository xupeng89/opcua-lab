#!/usr/bin/env python3
"""对比两份 T6.4 performance.json，输出跨 commit 的指标差值。

用法：
    python3 scripts/compare_perf.py <baseline.json> <candidate.json>

匹配键为 (points, clients)；任一文件中缺失对应场景时会在末尾列出并以非 0 退出。
脚本只负责展示数据，不自动判定回归阈值。
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any, Callable

Metric = tuple[str, tuple[str, ...], str]

# (展示名, JSON 路径, 更优方向)
METRICS: list[Metric] = [
    ("startup_to_connect_ms", ("startup_to_connect_ms",), "lower"),
    ("namespace_resolve_ms", ("namespace_resolve_ms",), "lower"),
    ("browse_only_ms", ("browse_only_ms",), "lower"),
    ("browse_discovery_ms", ("browse_discovery_ms",), "lower"),
    ("single_read avg_ms", ("single_read", "avg_ms"), "lower"),
    ("single_read p95_ms", ("single_read", "p95_ms"), "lower"),
    ("single_write avg_ms", ("single_write", "avg_ms"), "lower"),
    ("single_write p95_ms", ("single_write", "p95_ms"), "lower"),
    ("batch_read avg_ms", ("batch_read", "latency", "avg_ms"), "lower"),
    ("batch_read p95_ms", ("batch_read", "latency", "p95_ms"), "lower"),
    ("batch_read points_per_sec", ("batch_read", "points_per_sec"), "higher"),
    ("batch_write avg_ms", ("batch_write", "latency", "avg_ms"), "lower"),
    ("batch_write p95_ms", ("batch_write", "latency", "p95_ms"), "lower"),
    ("batch_write points_per_sec", ("batch_write", "points_per_sec"), "higher"),
    ("subscription_create_ms", ("subscription_create_ms",), "lower"),
    ("subscription_first_notify_ms", ("subscription_first_notify_ms",), "lower"),
    (
        "subscription_change avg_ms",
        ("subscription_change_notify", "avg_ms"),
        "lower",
    ),
    (
        "subscription_change p95_ms",
        ("subscription_change_notify", "p95_ms"),
        "lower",
    ),
    ("load error_rate", ("multi_client_load", "error_rate"), "lower"),
    ("load read_ops_per_sec", ("multi_client_load", "read_ops_per_sec"), "higher"),
    ("load write_ops_per_sec", ("multi_client_load", "write_ops_per_sec"), "higher"),
    ("load read_points_per_sec", ("multi_client_load", "read_points_per_sec"), "higher"),
    ("load write_points_per_sec", ("multi_client_load", "write_points_per_sec"), "higher"),
    ("load read avg_ms", ("multi_client_load", "read_latency", "avg_ms"), "lower"),
    ("load read p95_ms", ("multi_client_load", "read_latency", "p95_ms"), "lower"),
    ("load write avg_ms", ("multi_client_load", "write_latency", "avg_ms"), "lower"),
    ("load write p95_ms", ("multi_client_load", "write_latency", "p95_ms"), "lower"),
]


def get_path(data: dict[str, Any], path: tuple[str, ...]) -> float | None:
    current: Any = data
    for key in path:
        if not isinstance(current, dict) or key not in current:
            return None
        current = current[key]
    if isinstance(current, bool) or not isinstance(current, (int, float)):
        return None
    return float(current)


def read_report(path: Path) -> dict[str, Any]:
    with path.open(encoding="utf-8") as handle:
        report = json.load(handle)
    if not isinstance(report, dict):
        raise ValueError(f"{path} 顶层不是 JSON 对象")
    if report.get("schema_version") != 1:
        raise ValueError(
            f"{path} schema_version={report.get('schema_version')!r}，脚本只支持 1"
        )
    scenarios = report.get("scenarios")
    if not isinstance(scenarios, list):
        raise ValueError(f"{path} 缺少 scenarios 数组")
    return report


def index_scenarios(
    report: dict[str, Any], label: str, path: Path
) -> dict[tuple[int, int], dict[str, Any]]:
    indexed: dict[tuple[int, int], dict[str, Any]] = {}
    for scenario in report["scenarios"]:
        if not isinstance(scenario, dict):
            raise ValueError(f"{path} 的 scenario 不是对象")
        points = scenario.get("points")
        clients = scenario.get("clients")
        if not isinstance(points, int) or not isinstance(clients, int):
            raise ValueError(f"{path} 的 scenario 缺少整数 points/clients")
        key = (points, clients)
        if key in indexed:
            raise ValueError(f"{path} 存在重复场景 points={points} clients={clients}")
        indexed[key] = scenario
    if not indexed:
        raise ValueError(f"{path} 没有任何场景")
    print(f"{label}: {path} scenarios={len(indexed)}")
    return indexed


def print_metadata(label: str, report: dict[str, Any]) -> None:
    metadata = report.get("metadata") or {}
    print(
        f"  {label}: commit={metadata.get('commit', '?')} "
        f"dirty={metadata.get('dirty', '?')} "
        f"time={metadata.get('generated_at_unix_s', '?')} "
        f"os={metadata.get('os', '?')}/{metadata.get('arch', '?')} "
        f"profile={metadata.get('profile', '?')} rustc={metadata.get('rustc', '?')}"
    )


def format_value(value: float | None) -> str:
    if value is None:
        return "n/a"
    if value != 0.0 and abs(value) < 0.001:
        return f"{value:.6f}"
    return f"{value:.3f}"


def format_delta(baseline: float | None, candidate: float | None) -> str:
    if baseline is None or candidate is None:
        return "n/a"
    if baseline == 0.0:
        return "0.0%" if candidate == 0.0 else "n/a"
    delta = (candidate - baseline) / abs(baseline) * 100.0
    return f"{delta:+.1f}%"


def main() -> int:
    parser = argparse.ArgumentParser(description="对比两份 T6.4 performance.json")
    parser.add_argument("baseline", type=Path, help="基线 JSON")
    parser.add_argument("candidate", type=Path, help="待比较 JSON")
    args = parser.parse_args()

    try:
        baseline_report = read_report(args.baseline)
        candidate_report = read_report(args.candidate)
        baseline = index_scenarios(baseline_report, "baseline", args.baseline)
        candidate = index_scenarios(candidate_report, "candidate", args.candidate)
    except (OSError, ValueError, json.JSONDecodeError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 2

    print_metadata("baseline", baseline_report)
    print_metadata("candidate", candidate_report)

    missing_in_baseline = sorted(set(candidate) - set(baseline))
    missing_in_candidate = sorted(set(baseline) - set(candidate))
    if missing_in_baseline:
        print(f"\n[missing] baseline 缺少场景: {missing_in_baseline}")
    if missing_in_candidate:
        print(f"\n[missing] candidate 缺少场景: {missing_in_candidate}")

    for key in sorted(set(baseline) & set(candidate)):
        points, clients = key
        base_scenario = baseline[key]
        cand_scenario = candidate[key]
        print(f"\n=== points={points} clients={clients} ===")
        print(f"{'metric':<30} {'baseline':>14} {'candidate':>14} {'delta':>10} {'prefer':>7}")
        for label, path, direction in METRICS:
            base_value = get_path(base_scenario, path)
            cand_value = get_path(cand_scenario, path)
            print(
                f"{label:<30} {format_value(base_value):>14} "
                f"{format_value(cand_value):>14} "
                f"{format_delta(base_value, cand_value):>10} {direction:>7}"
            )

    return 1 if (missing_in_baseline or missing_in_candidate) else 0


if __name__ == "__main__":
    raise SystemExit(main())