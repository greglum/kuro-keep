#!/usr/bin/env bash
# Run the local qualification workload against the seeded fixture stack.
set -euo pipefail
exec python3 -B - "$(dirname -- "$0")/e2e" "$@" <<'PY'
from __future__ import annotations

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass
from http.client import HTTPConnection, HTTPException
import json
import os
import sys
from threading import Barrier
from time import perf_counter
from typing import Callable
from urllib.parse import urlsplit

sys.path.insert(0, sys.argv.pop(1))
from stack import CONSOLE, WORKBENCH, Fail, expect, sign_in

CLIENTS = 12
CHAT_PROMPT = "Summarize regional visits for the planning team."
SQL_COLUMNS = ["region", "name", "month", "visits", "signups", "conversion_rate", "is_forecast"]
SQL_ROWS = [
    ["north", "Northern Plains", "2026-07-01", 12040, 301, 0.025, False],
    ["north", "Northern Plains", "2026-08-01", 13110, 342, 0.026, False],
    ["north", "Northern Plains", "2026-09-01", 14020, 380, 0.027, True],
]


def options():
    parser = argparse.ArgumentParser(prog="bench-load.sh", description="Run the local Kurokeep load budget.")
    parser.add_argument("--url", default="http://127.0.0.1:8080", help="loopback HTTP URL")
    parser.add_argument("--quick", action="store_true", help="2s warm-up and one 5s sample")
    parser.add_argument("--json", action="store_true", help="write JSON instead of a table")
    parser.add_argument("--bootstrap-local", action="store_true", help="sign in and provision the local fixtures")
    args = parser.parse_args()
    try:
        url = urlsplit(args.url)
        args.port = url.port if url.port is not None else 80
    except ValueError:
        parser.error("--url must be a loopback HTTP URL")
    if (url.scheme != "http" or url.hostname not in ("127.0.0.1", "localhost")
            or url.username is not None or url.path not in ("", "/") or url.query or url.fragment
            or args.port == 0):
        parser.error("--url must be a loopback HTTP origin such as http://127.0.0.1:8080")
    return args


def checked(response, label, statuses=(200,)):
    expect(response.status in statuses, f"{label}: HTTP {response.status}")
    return response.json


@contextmanager
def credentials(args, console, workbench):
    if not args.bootstrap_local:
        names = ("BENCH_API_KEY", "BENCH_COOKIE", "BENCH_CSRF_TOKEN")
        values = tuple(os.environ.get(name, "") for name in names)
        expect(all(values), f"set {', '.join(names)} or use --bootstrap-local")
        yield values
        return

    operator = sign_in(console, "operator-1")
    me = checked(operator.get("/me"), "fixture operator")
    expect(me["is_operator"] and me["principal"]["subject"] == "operator-1", "expected fixture operator-1")
    principal = me["principal"]["id"]
    resources = checked(operator.get("/admin/resources?limit=200"), "fixture resource list")["items"]
    by_id = {resource["id"]: resource for resource in resources if resource["enabled"]}
    model = by_id.get("fixture-model", {}).get("config", {})
    expect(model.get("provider") == "http_fixture" and model.get("endpoint") == "http://127.0.0.1:9091",
           "fixture-model must use the local deterministic provider")
    sql = by_id.get("facts-sql", {}).get("config", {})
    expect(sql.get("schema") == "facts" and any(op["name"] == "region_metrics" for op in sql.get("operations", [])),
           "seeded facts-sql region_metrics operation is missing")

    app = "workbench"
    checked(operator.post("/admin/apps", {"id": app, "display_name": "Workbench", "asset_visibility": "protected"}),
            "fixture app", (201, 409))
    grants = [{"type": "user_app", "principal_id": principal, "app_id": app}]
    for resource, operation in [("fixture-model", "model.generate"), ("facts-sql", "sql.query")]:
        grants.append({"type": "app_resource", "app_id": app, "resource_id": resource, "operation": operation})
        grants.append({"type": "user_resource", "principal_id": principal, "resource_id": resource, "operation": operation})
    for grant in grants:
        checked(operator.post("/admin/grants", grant), f"fixture {grant['type']} grant", (200, 201, 204))

    path = f"/admin/budgets/{app}"
    current = checked(operator.get(path), "fixture app allowance", (200, 404))
    budget = {"token_limit": 10_000_000, "cost_limit_micros": 10_000_000, "max_concurrent": 16}
    if "token_limit" in current:
        budget = {key: None if current[key] is None else max(value, current[key]) for key, value in budget.items()}
    if any(current.get(key) != value for key, value in budget.items()):
        checked(operator.call("PUT", path, budget), "fixture load allowance")

    session = sign_in(workbench, "operator-1", app=True)
    expect(bool(session.csrf), "fixture Workbench session has no CSRF token")
    cookie = "; ".join(f"{key}={value}" for key, value in session.cookies.items())
    key = checked(operator.post("/admin/api-keys", {
        "name": "Local load benchmark", "app_id": app, "principal_id": principal,
        "scopes": ["model.generate"], "expires_in_days": 1,
    }), "create scoped fixture key", (201,))
    try:
        yield key["token"], cookie, session.csrf
    finally:
        checked(operator.post(f"/admin/api-keys/{key['id']}/revoke"), "revoke scoped fixture key")


def valid_chat(body):
    choice, = body["choices"]
    message = choice["message"]
    return (body["model"] == "fixture-model" and choice["finish_reason"] == "stop"
            and message["role"] == "assistant" and message["content"].strip() == f"Fixture answer: {CHAT_PROMPT}")


def valid_sql(body):
    rows = body["rows"]
    return (body["columns"] == SQL_COLUMNS and body["truncated"] is False and rows == SQL_ROWS
            and all(row[-1] is expected[-1] for row, expected in zip(rows, SQL_ROWS)))


@dataclass
class Case:
    name: str
    path: str
    headers: dict[str, str]
    payload: bytes
    valid: Callable[[dict], bool]
    limits: tuple[int, int, int, int]

    def request(self, conn):
        start = perf_counter()
        try:
            conn.request("POST", self.path, self.payload, self.headers)
            response = conn.getresponse()
            raw = response.read()
        except (OSError, HTTPException) as exc:
            conn.close()
            return f"transport:{type(exc).__name__}"
        latency_ms = (perf_counter() - start) * 1000
        if response.status != 200:
            return f"status:{response.status}"
        try:
            if self.valid(json.loads(raw)):
                return latency_ms
        except (AttributeError, KeyError, TypeError, ValueError):
            return "invalid_fixture"
        return "invalid_fixture"


def run_phase(executor, groups, phase, seconds=None):
    start = deadline = 0.0

    def mark_start():
        nonlocal start, deadline
        start = perf_counter()
        deadline = start + (seconds or 0)

    ready = Barrier(1 + sum(len(clients) for _, clients in groups), action=mark_start, timeout=10)

    def worker(case, conn):
        successes = []
        errors = Counter()
        ready.wait()
        while seconds is None or perf_counter() < deadline:
            result = case.request(conn)
            if isinstance(result, str):
                errors[result] += 1
            else:
                successes.append(result)
            if seconds is None:
                break
        return successes, errors, perf_counter()

    jobs = [(case, [executor.submit(worker, case, conn) for conn in clients]) for case, clients in groups]
    ready.wait()
    groups_results = [(case, [job.result() for job in group]) for case, group in jobs]
    elapsed = max(end for _, group in groups_results for _, _, end in group) - start
    results = []
    for case, group in groups_results:
        latencies = []
        error_counts = Counter()
        for successes, errors, _ in group:
            latencies.extend(successes)
            error_counts.update(errors)
        latencies.sort()
        def percentile(percent):
            return latencies[(len(latencies) * percent + 99) // 100 - 1] if latencies else None

        p50, p95, p99 = (percentile(percent) for percent in (50, 95, 99))
        error_count = sum(error_counts.values())
        rate = len(latencies) / elapsed
        passed = bool(latencies) and not error_count
        if passed and phase.startswith("sample-"):
            max_p50, max_p95, max_p99, min_rate = case.limits
            passed = p50 <= max_p50 and p95 <= max_p95 and p99 <= max_p99 and rate >= min_rate
        results.append(dict(phase=phase, request_class=case.name, elapsed_s=elapsed,
                            attempts=len(latencies) + error_count, successes=len(latencies), errors=error_count,
                            error_counts=dict(sorted(error_counts.items())), p50_ms=p50, p95_ms=p95,
                            p99_ms=p99, requests_per_sec=rate, passed=passed))
    return results


def benchmark(args, console, workbench, token, cookie, csrf):
    expect(all(value and all(32 <= ord(char) <= 126 for char in value) for value in (token, cookie, csrf)),
           "benchmark credentials must be nonempty HTTP header values")
    chat = Case("chat", "/v1/chat/completions", {
        "Host": urlsplit(console).netloc, "Authorization": f"Bearer {token}", "Content-Type": "application/json",
    }, json.dumps({"model": "fixture-model", "messages": [{"role": "user", "content": CHAT_PROMPT}],
                   "max_tokens": 16}).encode(), valid_chat, (50, 150, 300, 30))
    sql = Case("sql", "/_mw/api/v1/sql/facts-sql/region_metrics", {
        "Host": urlsplit(workbench).netloc, "Origin": workbench, "Cookie": cookie,
        "X-CSRF-Token": csrf, "Content-Type": "application/json",
    }, b'{"params":{"region":"north"}}', valid_sql, (40, 100, 200, 40))

    with ExitStack() as stack:
        groups = []
        for case in (chat, sql):
            clients = [HTTPConnection("127.0.0.1", args.port, timeout=10) for _ in range(CLIENTS)]
            for conn in clients:
                stack.callback(conn.close)
            groups.append((case, clients))
        executor = stack.enter_context(ThreadPoolExecutor(max_workers=2 * CLIENTS))
        results = run_phase(executor, [(case, clients[:1]) for case, clients in groups], "smoke")
        if all(row["passed"] for row in results):
            results.extend(run_phase(executor, groups, "warm-up", 2 if args.quick else 5))
            for sample in range(1, 2 if args.quick else 4):
                results.extend(run_phase(executor, groups, f"sample-{sample}", 5 if args.quick else 20))
    return results


def report(results, args):
    passed = all(row["passed"] for row in results)
    if args.json:
        print(json.dumps(dict(mode="quick" if args.quick else "full", clients_per_class=CLIENTS,
                              passed=passed, results=results), indent=2))
    else:
        columns = ("phase", "request_class", "elapsed_s", "attempts", "p50_ms", "p95_ms", "p99_ms", "errors",
                   "requests_per_sec")
        print(f"{'phase':<10} {'class':<6} {'wall s':>9} {'attempts':>9} {'p50 ms':>9} {'p95 ms':>9} {'p99 ms':>9} "
              f"{'errors':>9} {'req/s':>9}  result")
        for row in results:
            values = [f"{v:.2f}" if isinstance(v, float) else "-" if v is None else str(v)
                      for v in (row[key] for key in columns)]
            print(f"{values[0]:<10} {values[1]:<6} " + " ".join(f"{v:>9}" for v in values[2:])
                  + f"  {'PASS' if row['passed'] else 'FAIL'}")
            if row["error_counts"]:
                print("  " + ", ".join(f"{kind}={count}" for kind, count in row["error_counts"].items()))
    return 0 if passed else 1


def main():
    args = options()
    console, workbench = [f"http://{urlsplit(origin).hostname}:{args.port}" for origin in (CONSOLE, WORKBENCH)]
    try:
        with credentials(args, console, workbench) as auth:
            return report(benchmark(args, console, workbench, *auth), args)
    except (Fail, OSError, HTTPException) as exc:
        print(f"bench-load: {exc}", file=sys.stderr)
        return 1


sys.exit(main())
PY
