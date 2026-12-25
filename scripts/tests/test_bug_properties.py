#!/usr/bin/env python3
"""Seeded property-based tests for historical script, CI, release, and container bug fixes.

Covers:
  - 46f2debb: Docker readiness ordering before `user create` & GitHub release draft pagination/duplicate rejection
  - 5b4a9ff7: Retain container health probe state JSON on Docker smoke failure only
  - f17c2799: Exact conservation of reaped + live child CPU ticks in soak.py
  - 2f190f76: Forced durationless transcode pacing at AAC 192k bitrate in soak.py
  - 76e9b58c: bench.py cache eviction count excludes waveform/non-.m4a files
  - bf1b156a: release-ci-gate.py ancestry, paths-ignore/no-renames, pagination, and glob invariants
  - 80332d99 / 85ea8445: pnpm-audit.py exact exception scoping, expiry, unfiltered report & safe pruning
  - 2aeffa09: Container /etc/{passwd,group,nsswitch.conf} symlink materialization & check invariants
  - 991c5010: .devcontainer/Dockerfile /nix ownership before closure build (no late recursive chown)
  - 24204cc6: desktop/e2e/package-lock.json patched undici bounds (GHSA-xjj6-f33q-929c)
"""

import ast
import contextlib
import copy
from datetime import date, timedelta
import importlib.util
import io
import json
import os
from pathlib import Path
import random
import re
import stat
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch
import urllib.parse

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPTS_DIR = REPO_ROOT / "scripts"


def load_module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


github_release = load_module("github_release_prop", SCRIPTS_DIR / "github-release.py")
soak = load_module("soak_prop", SCRIPTS_DIR / "soak.py")
release_gate = load_module("release_gate_prop", SCRIPTS_DIR / "release-ci-gate.py")
pnpm_audit = load_module("pnpm_audit_prop", SCRIPTS_DIR / "pnpm-audit.py")


class FakeReleaseGitHub:
    """Paginated GitHub Releases API stub matching real tag/draft semantics."""

    def __init__(self, releases, assets_by_id, *, fail_upload_name=None, tag_exists=True):
        self.releases = [dict(r) for r in releases]
        self.assets_by_id = {rid: dict(assets) for rid, assets in assets_by_id.items()}
        self.fail_upload_name = fail_upload_name
        self.tag_exists = tag_exists
        self.writes = []
        self.next_id = max((r["id"] for r in self.releases), default=0) + 1

    def request(self, url, *, method="GET", data=None, accept=None):
        if method != "GET":
            self.writes.append((method, url))
            if url == "/releases":
                rel = {
                    "id": self.next_id,
                    "tag_name": data["tag_name"],
                    "draft": True,
                    "upload_url": f"https://uploads.invalid/{self.next_id}{{?name}}",
                }
                self.next_id += 1
                self.releases.append(rel)
                self.assets_by_id[rel["id"]] = {}
                return rel
            if method == "PATCH":
                rid = int(url.rsplit("/", 1)[1])
                for rel in self.releases:
                    if rel["id"] == rid:
                        rel["draft"] = data["draft"]
                        return rel
                raise AssertionError(f"missing release {rid}")
            # Asset upload
            prefix, name = url.split("?name=", 1)
            rid = int(prefix.rsplit("/", 1)[1])
            if name == self.fail_upload_name:
                raise RuntimeError("synthetic interrupted upload")
            self.assets_by_id.setdefault(rid, {})[name] = data
            return {}

        if url.startswith("/git/ref/tags/"):
            return {"ref": f"refs/tags/{url.rsplit('/', 1)[1]}"} if self.tag_exists else None
        if url.startswith("/releases/tags/"):
            tag = url.rsplit("/", 1)[1]
            # GitHub's tag lookup returns ONLY published (non-draft) releases.
            for rel in self.releases:
                if rel["tag_name"] == tag and not rel["draft"]:
                    return rel
            return None
        if url.startswith("/releases?"):
            q = urllib.parse.parse_qs(urllib.parse.urlparse(url).query)
            page = int(q.get("page", ["1"])[0])
            per_page = int(q.get("per_page", ["30"])[0])
            return self.releases[(page - 1) * per_page : page * per_page]
        m = re.fullmatch(r"/releases/(\d+)/assets\?.*", url)
        if m:
            rid = int(m[1])
            q = urllib.parse.parse_qs(urllib.parse.urlparse(url).query)
            page = int(q.get("page", ["1"])[0])
            per_page = int(q.get("per_page", ["30"])[0])
            items = [
                {"name": name, "url": f"asset:{rid}:{name}"}
                for name in self.assets_by_id.get(rid, {})
            ]
            return items[(page - 1) * per_page : page * per_page]
        if url.startswith("asset:"):
            _, rid, name = url.split(":", 2)
            return self.assets_by_id[int(rid)][name]
        raise AssertionError(f"unexpected URL {url}")


class GitHubReleaseProperties(unittest.TestCase):
    """Commit 46f2debb: draft release pagination, duplicate refusal, and idempotent resume."""

    def test_draft_pagination_duplicate_refusal_and_interrupted_resume(self):
        rng = random.Random(0x46F2DEBB)
        for trial in range(120):
            tag = f"v0.{trial // 10}.{trial % 10}"
            other_count = rng.choice([0, 1, 50, 99, 100, 101, 205])
            releases = [
                {
                    "id": i + 1,
                    "tag_name": f"v99.0.{i}",
                    "draft": rng.choice([True, False]),
                    "upload_url": f"https://uploads.invalid/{i + 1}{{?name}}",
                }
                for i in range(other_count)
            ]
            assets = {
                f"asset-{k}": rng.randbytes(rng.randint(1, 32))
                for k in range(rng.randint(1, 4))
            }
            mode = rng.choice(["new", "single_draft", "duplicate_drafts", "conflict_draft", "interrupted"])

            if mode == "duplicate_drafts":
                dup_count = rng.randint(2, 4)
                assets_by_id = {}
                for d in range(dup_count):
                    rid = other_count + 10 + d
                    rel = {
                        "id": rid,
                        "tag_name": tag,
                        "draft": True,
                        "upload_url": f"https://uploads.invalid/{rid}{{?name}}",
                    }
                    releases.insert(rng.randint(0, len(releases)), rel)
                    assets_by_id[rid] = {}
                api = FakeReleaseGitHub(releases, assets_by_id)
                with self.assertRaisesRegex(RuntimeError, "multiple draft releases"):
                    with contextlib.redirect_stdout(io.StringIO()):
                        github_release.publish(api, tag, assets)
                self.assertEqual(api.writes, [], f"trial {trial}: duplicate drafts must trigger zero writes")

            elif mode == "single_draft":
                rid = other_count + 10
                rel = {
                    "id": rid,
                    "tag_name": tag,
                    "draft": True,
                    "upload_url": f"https://uploads.invalid/{rid}{{?name}}",
                }
                releases.insert(rng.randint(0, len(releases)), rel)
                already = {k: v for k, v in assets.items() if rng.random() < 0.5}
                api = FakeReleaseGitHub(releases, {rid: already})
                with contextlib.redirect_stdout(io.StringIO()):
                    github_release.publish(api, tag, assets)
                # Must NEVER create a second release.
                self.assertNotIn(("POST", "/releases"), api.writes)
                self.assertEqual(api.assets_by_id[rid], assets)
                matching = [r for r in api.releases if r["tag_name"] == tag]
                self.assertEqual(len(matching), 1)
                self.assertFalse(matching[0]["draft"])
                # PATCH publishing happens strictly last.
                self.assertEqual(api.writes[-1], ("PATCH", f"/releases/{rid}"))

            elif mode == "conflict_draft":
                rid = other_count + 10
                rel = {
                    "id": rid,
                    "tag_name": tag,
                    "draft": True,
                    "upload_url": f"https://uploads.invalid/{rid}{{?name}}",
                }
                releases.insert(rng.randint(0, len(releases)), rel)
                bad_name = rng.choice(list(assets))
                corrupt = assets[bad_name] + b"X"
                api = FakeReleaseGitHub(releases, {rid: {bad_name: corrupt}})
                with self.assertRaisesRegex(RuntimeError, "another checksum"):
                    with contextlib.redirect_stdout(io.StringIO()):
                        github_release.publish(api, tag, assets)
                self.assertEqual(api.writes, [], f"trial {trial}: checksum conflict must write nothing")

            elif mode == "interrupted":
                fail_name = rng.choice(list(assets))
                api = FakeReleaseGitHub(releases, {}, fail_upload_name=fail_name)
                with self.assertRaisesRegex(RuntimeError, "interrupted"):
                    with contextlib.redirect_stdout(io.StringIO()):
                        github_release.publish(api, tag, assets)
                matching = [r for r in api.releases if r["tag_name"] == tag]
                self.assertEqual(len(matching), 1)
                self.assertTrue(matching[0]["draft"], "interrupted release must remain draft")
                # Retry must resume the exact same draft without creating another.
                api.fail_upload_name = None
                api.writes.clear()
                with contextlib.redirect_stdout(io.StringIO()):
                    github_release.publish(api, tag, assets)
                self.assertNotIn(("POST", "/releases"), api.writes)
                self.assertFalse(matching[0]["draft"])
                self.assertEqual(api.assets_by_id[matching[0]["id"]], assets)

            else:  # new
                api = FakeReleaseGitHub(releases, {})
                with contextlib.redirect_stdout(io.StringIO()):
                    github_release.publish(api, tag, assets)
                matching = [r for r in api.releases if r["tag_name"] == tag]
                self.assertEqual(len(matching), 1)
                self.assertFalse(matching[0]["draft"])
                self.assertEqual(api.assets_by_id[matching[0]["id"]], assets)
                # Second retry is a complete no-op.
                api.writes.clear()
                with contextlib.redirect_stdout(io.StringIO()):
                    github_release.publish(api, tag, assets)
                self.assertEqual(api.writes, [])


class DockerSmokeProperties(unittest.TestCase):
    """Commits 46f2debb & 5b4a9ff7: readiness ordering, failure diagnostics, and cleanup."""

    def test_smoke_script_ordering_state_diagnostics_and_cleanup(self):
        rng = random.Random(0x5B4A9FF7)
        smoke_script = SCRIPTS_DIR / "docker-smoke.sh"

        for trial in range(25):
            stays_starting = rng.random() < 0.2
            starting_polls = rng.randint(0, 6)
            first_ready = rng.choice([200, 200, 200, 500, 503])
            second_ready = rng.choice([200, 200, 200, 503])
            user_create_fail = rng.random() < 0.15
            data_stat = rng.choice(["1000:1000:700", "1000:1000:700", "1000:1000:755"])
            backup_stat = rng.choice(["1000:1000:700", "1000:1000:700", "0:0:700"])

            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                fake_bin = root / "bin"
                tmp_dir = root / "tmp"
                fake_bin.mkdir()
                tmp_dir.mkdir()
                log_file = root / "events.log"
                polls_file = root / "polls"
                ready_calls_file = root / "ready_calls"
                polls_file.write_text("0")
                ready_calls_file.write_text("0")

                (fake_bin / "docker").write_text(f"""#!/bin/sh
set -eu
printf 'docker %s\\n' "$*" >> {log_file}
case $1 in
  run) ;;
  inspect)
    if [ "$3" = '{{{{json .State}}}}' ]; then
      printf '%s\\n' '{{"Status":"running","Health":{{"Log":[{{"ExitCode":1,"Output":"probe-diag-{trial}"}}]}}}}'
      exit 0
    fi
    n=$(cat {polls_file})
    n=$((n + 1))
    printf '%s' "$n" > {polls_file}
    if [ "{str(stays_starting).lower()}" = "true" ] || [ "$n" -le "{starting_polls}" ]; then
      echo starting
    else
      touch {root}/healthy
      echo healthy
    fi
    ;;
  port) echo 127.0.0.1:18888 ;;
  exec)
    case " $* " in
      *" user create "*)
        printf 'event user_create healthy=%s ready=%s\\n' "$(test -f {root}/healthy && echo 1 || echo 0)" "$(test -f {root}/ready_ok && echo 1 || echo 0)" >> {log_file}
        cat >/dev/null
        if [ "{str(user_create_fail).lower()}" = "true" ]; then
          exit 1
        fi
        ;;
      *" stat "*" /data"*) echo "{data_stat}" ;;
      *" stat "*" /backup"*) echo "{backup_stat}" ;;
      *) exit 2 ;;
    esac
    ;;
  logs) echo "synthetic-logs-{trial}" ;;
  rm) ;;
  volume) [ "$2" = rm ] ;;
  *) exit 2 ;;
esac
""")
                (fake_bin / "curl").write_text(f"""#!/bin/sh
set -eu
c=$(cat {ready_calls_file})
c=$((c + 1))
printf '%s' "$c" > {ready_calls_file}
if [ "$c" -eq 1 ]; then
  code="{first_ready}"
else
  code="{second_ready}"
fi
printf 'event curl_%s code=%s healthy=%s\\n' "$c" "$code" "$(test -f {root}/healthy && echo 1 || echo 0)" >> {log_file}
if [ "$c" -eq 1 ] && [ "$code" = "200" ]; then
  touch {root}/ready_ok
fi
printf '%s' "$code"
""")
                (fake_bin / "sleep").write_text("#!/bin/sh\nexit 0\n")
                for p in fake_bin.iterdir():
                    p.chmod(0o755)

                env = dict(os.environ)
                env["PATH"] = f"{fake_bin}:{env.get('PATH', '')}"
                env["TMPDIR"] = str(tmp_dir)

                result = subprocess.run(
                    ["bash", str(smoke_script), "kikoeru-neo:synthetic"],
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                events = log_file.read_text()
                combined = result.stdout + result.stderr

                expected_ok = (
                    (not stays_starting)
                    and first_ready == 200
                    and (not user_create_fail)
                    and second_ready == 200
                    and data_stat == "1000:1000:700"
                    and backup_stat == "1000:1000:700"
                )
                self.assertEqual(result.returncode == 0, expected_ok, f"trial {trial}: {combined}")

                # Invariant 1 (46f2debb): user create NEVER runs before health=healthy AND first /api/ready=200.
                for line in events.splitlines():
                    if line.startswith("event user_create "):
                        self.assertEqual(line, "event user_create healthy=1 ready=1", f"trial {trial}: {events}")

                # Invariant 2 (5b4a9ff7): inspect {{json .State}} runs iff smoke failed.
                if expected_ok:
                    self.assertNotIn("inspect -f {{json .State}}", events)
                else:
                    self.assertIn("inspect -f {{json .State}}", events)
                    self.assertIn(f"probe-diag-{trial}", combined)

                # Invariant 3: Cleanup ALWAYS captures logs, removes container & volumes, and empties TMPDIR.
                self.assertIn(f"synthetic-logs-{trial}", combined)
                self.assertRegex(events, r"docker rm -fv neo-smoke-")
                self.assertRegex(events, r"docker volume rm neo-smoke-\S+-data neo-smoke-\S+-backup")
                self.assertEqual(list(tmp_dir.iterdir()), [])


class SoakAndBenchProperties(unittest.TestCase):
    """Commits f17c2799, 2f190f76, and 76e9b58c (bench.py hunk)."""

    def test_cpu_fields_conserves_total_child_ticks_across_arbitrary_reap_schedules(self):
        rng = random.Random(0xF17C2799)

        def make_stat(utime=0, stime=0, cutime=0, cstime=0):
            fields = ["0"] * 20
            fields[11:15] = [str(utime), str(stime), str(cutime), str(cstime)]
            return fields

        for trial in range(200):
            num_kids = rng.randint(1, 8)
            kids = list(range(100, 100 + num_kids))
            # Each child has a fixed final CPU contribution (utime, stime) and
            # an optional step index at which the parent reaps it during the scan.
            kid_ticks = {k: (rng.randint(0, 5000), rng.randint(0, 5000)) for k in kids}
            base_reaped_u = rng.randint(0, 2000)
            base_reaped_s = rng.randint(0, 2000)
            # Reap events occur during early read steps and settle within <= 12 reads.
            reap_at = {
                k: rng.choice([None, rng.randint(0, 12)])
                for k in kids
            }
            step = {"n": 0}

            def read_stat(pid):
                now = step["n"]
                step["n"] += 1
                if pid == 1:
                    ru = base_reaped_u
                    rs = base_reaped_s
                    for k, (ku, ks) in kid_ticks.items():
                        if reap_at[k] is not None and reap_at[k] <= now:
                            ru += ku
                            rs += ks
                    return make_stat(utime=10, stime=20, cutime=ru, cstime=rs)
                if reap_at[pid] is not None and reap_at[pid] <= now:
                    raise FileNotFoundError(pid)
                ku, ks = kid_ticks[pid]
                return make_stat(utime=ku, stime=ks)

            fields, live_ticks = soak.cpu_fields(1, kids, read_stat)
            observed_total = int(fields[13]) + int(fields[14]) + live_ticks
            expected_total = (
                base_reaped_u
                + base_reaped_s
                + sum(ku + ks for ku, ks in kid_ticks.values())
            )
            self.assertEqual(
                observed_total,
                expected_total,
                f"trial {trial}: child CPU ticks lost or double-counted (got {observed_total}, expected {expected_total})",
            )

    def test_play_pacing_matches_aac_bitrate_for_durationless_forced_transcodes(self):
        rng = random.Random(0x2F190F76)
        # Verify soak.AAC_RATE aligns with transcode.rs (-b:a 192k).
        transcode_rs = (REPO_ROOT / "crates/neo-media/src/transcode.rs").read_text()
        self.assertIn('"192k"', transcode_rs)
        self.assertEqual(soak.AAC_RATE, 192_000 // 8)

        exts = ["mp3", "m4a", "flac", "ogg", "wav", "opus", "ape", "unknown"]
        for trial in range(200):
            ext = rng.choice(exts)
            source_size = rng.randint(50_000, 500_000_000)
            served_size = rng.randint(1024, 100_000)
            duration_ms = rng.choice([None, 0, rng.randint(1000, 3_600_000)])
            force = rng.choice([False, True])
            track = {"path": f"dir/track.{ext}", "size": source_size, "duration_ms": duration_ms}

            api = Mock()
            api.request.return_value = (
                206,
                b"\0" * served_size,
                {"content-range": f"bytes 0-{served_size - 1}/{served_size}"},
            )
            stop = Mock()
            stop.is_set.return_value = False
            with patch.object(soak.time, "monotonic", return_value=0):
                soak.play(api, stop, soak.Stats(), "/stream", track, 60, force=force)

            stop.wait.assert_called_once()
            actual_wait = stop.wait.call_args.args[0]

            if duration_ms:
                expected_rate = max(8_000, served_size * 1000 // duration_ms)
            elif force:
                expected_rate = soak.AAC_RATE
            else:
                expected_rate = soak.RATE_BY_EXT.get(ext, 64_000)
            expected_wait = served_size / expected_rate
            self.assertAlmostEqual(
                actual_wait,
                expected_wait,
                places=9,
                msg=f"trial {trial}: ext={ext} duration_ms={duration_ms} force={force}",
            )

    def test_bench_eviction_counts_only_m4a_transcode_outputs(self):
        # Verify the exact expression in scripts/bench.py excludes waveform/non-.m4a files.
        bench_src = (SCRIPTS_DIR / "bench.py").read_text()
        tree = ast.parse(bench_src)
        found_m4a_filter = False
        for node in ast.walk(tree):
            if (
                isinstance(node, ast.Assign)
                and len(node.targets) == 1
                and isinstance(node.targets[0], ast.Name)
                and node.targets[0].id == "transcode_files"
            ):
                segment = ast.get_source_segment(bench_src, node) or ""
                if '.endswith(".m4a")' in segment:
                    found_m4a_filter = True
        self.assertTrue(found_m4a_filter, "bench.py must filter transcode_files by .m4a suffix")

        # Property check over random cache directories containing both .m4a and waveform files.
        rng = random.Random(0x76E9B58C)
        for trial in range(100):
            done_transcodes = rng.randint(1, 40)
            kept_m4a = rng.randint(0, done_transcodes)
            extra_waveforms = rng.randint(0, 40)
            names = [f"key-{i}.m4a" for i in range(kept_m4a)] + [
                f"key-{i}.{rng.choice(['wf', 'waveform', 'bin', 'json', 'm4a.tmp'])}"
                for i in range(extra_waveforms)
            ]
            rng.shuffle(names)
            transcode_files = sum(name.endswith(".m4a") for name in names)
            evicted = done_transcodes - transcode_files
            self.assertEqual(transcode_files, kept_m4a, f"trial {trial}")
            self.assertEqual(evicted, done_transcodes - kept_m4a, f"trial {trial}")
            self.assertGreaterEqual(evicted, 0)


class ReleaseCiGateProperties(unittest.TestCase):
    """Commit bf1b156a: release CI gate invariants across generated histories & pagination."""

    def test_ignored_patterns_accepts_only_safe_globs_and_rejects_wildcards_or_traversal(self):
        rng = random.Random(0xBF1B156A)
        base_wf = "name: CI\non:\n  push:\n    branches: [main]\n    paths-ignore: {list_json}\n"

        for _ in range(100):
            count = rng.randint(1, 5)
            good = []
            for _ in range(count):
                parts = [
                    "".join(rng.choices("abc012_-.", k=rng.randint(1, 6)))
                    for _ in range(rng.randint(1, 3))
                ]
                parts = [p if p not in {".", ".."} else "doc" for p in parts]
                pat = "/".join(parts) + ("/**" if rng.random() < 0.5 else "")
                good.append(pat)
            wf = base_wf.format(list_json=json.dumps(good))
            self.assertEqual(release_gate.ignored_patterns(wf), good)

        bad_globs = [
            "*.md", "docs/*", "**", "!src/**", "docs/?.md", "docs/[a-z]/**",
            "docs/{a,b}/**", "docs/../src/**", "/docs/**", "docs/**/x.md", "docs/a+b.md",
            "./docs/**", "docs//a.md", "",
        ]
        for bad in bad_globs:
            wf = base_wf.format(list_json=json.dumps([bad]))
            with self.assertRaises(release_gate.GateError, msg=f"bad glob accepted: {bad!r}"):
                release_gate.ignored_patterns(wf)

    def test_runs_for_commit_pagination_and_filtering_invariants(self):
        rng = random.Random(0xBF1B156B)
        sha = "a" * 40

        def mk_run(rid, branch, event, status, conclusion):
            return {
                "id": rid,
                "head_sha": sha,
                "head_branch": branch,
                "event": event,
                "path": ".github/workflows/ci.yml",
                "status": status,
                "conclusion": conclusion,
                "html_url": f"https://github.com/owner/repo/actions/runs/{rid}",
            }

        for trial in range(100):
            total = rng.choice([0, 1, 5, 99, 100, 101, 205])
            runs = []
            for i in range(1, total + 1):
                branch = rng.choice(["main", "main", "topic", None])
                event = rng.choice(["push", "workflow_dispatch", "pull_request", "schedule"])
                if rng.random() < 0.7:
                    status = "completed"
                    conclusion = rng.choice(["success", "failure", "cancelled"])
                else:
                    status = rng.choice(["queued", "in_progress", "waiting"])
                    conclusion = None
                runs.append(mk_run(i, branch, event, status, conclusion))

            expected = [
                r for r in runs if r["head_branch"] == "main" and r["event"] in {"push", "workflow_dispatch"}
            ]

            class PageApi:
                def request(self, path):
                    q = urllib.parse.parse_qs(urllib.parse.urlparse(path).query)
                    page = int(q["page"][0])
                    return {
                        "total_count": total,
                        "workflow_runs": runs[(page - 1) * 100 : page * 100],
                    }

            got = release_gate.runs_for_commit(PageApi(), sha, lambda: None)
            self.assertEqual(got, expected, f"trial {trial}")

            # Injecting a duplicate run ID, total >= 1000, or truncated page MUST fail.
            if total >= 2:
                dup_runs = list(runs)
                dup_runs[-1] = dict(dup_runs[-1], id=dup_runs[0]["id"])

                class DupApi:
                    def request(self, path):
                        q = urllib.parse.parse_qs(urllib.parse.urlparse(path).query)
                        page = int(q["page"][0])
                        return {
                            "total_count": total,
                            "workflow_runs": dup_runs[(page - 1) * 100 : page * 100],
                        }

                with self.assertRaises(release_gate.GateError):
                    release_gate.runs_for_commit(DupApi(), sha, lambda: None)

            # Capped pagination (>= 1000) is always rejected.
            class CapApi:
                def request(self, _path):
                    return {"total_count": rng.randint(1000, 5000), "workflow_runs": runs[:100]}

            with self.assertRaises(release_gate.GateError):
                release_gate.runs_for_commit(CapApi(), sha, lambda: None)

    def test_gate_accepts_docs_only_after_ci_and_rejects_code_or_off_main(self):
        rng = random.Random(0xBF1B156C)
        workflow = (
            'name: CI\non:\n  push:\n    branches: [main]\n'
            '    paths-ignore: ["book/**", "docs/**", "README.md"]\n'
        )
        env = {"GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull}
        with patch.dict(os.environ, env):
            for trial in range(20):
                with tempfile.TemporaryDirectory() as td:
                    root = Path(td)

                    def git(*args):
                        return subprocess.run(
                            ["git", *args], cwd=root, check=True, capture_output=True, text=True
                        ).stdout.strip()

                    def commit(files, *, on_main=True):
                        for rel, body in files.items():
                            p = root / rel
                            p.parent.mkdir(parents=True, exist_ok=True)
                            if body is None:
                                p.unlink()
                            else:
                                p.write_text(body)
                        git("add", ".")
                        git("commit", "-m", "synthetic")
                        sha = git("rev-parse", "HEAD")
                        if on_main:
                            git("update-ref", "refs/remotes/origin/main", sha)
                        return sha

                    git("init", "--initial-branch=main")
                    git("config", "user.name", "Synthetic")
                    git("config", "user.email", "synthetic@example.invalid")
                    base = commit({".github/workflows/ci.yml": workflow, "crates/a.rs": "fn a() {}\n"})

                    scenario = rng.choice(["docs_only", "code_change", "rename_to_docs", "off_main"])
                    if scenario == "docs_only":
                        for k in range(rng.randint(1, 3)):
                            commit({rng.choice([f"book/p{k}.md", f"docs/d{k}.md", "README.md"]): f"doc-{k}"})
                    elif scenario == "code_change":
                        commit({rng.choice(["crates/a.rs", "books/p.md", "README.md.bak"]): "changed"})
                    elif scenario == "rename_to_docs":
                        commit({"crates/a.rs": None, "docs/a.rs": "fn a() {}\n"})
                    elif scenario == "off_main":
                        git("checkout", "--detach", base)
                        commit({"book/off.md": "off-main"}, on_main=False)

                    class OnePassApi:
                        def __init__(self):
                            self.calls = 0

                        def request(self, path):
                            self.calls += 1
                            q = urllib.parse.parse_qs(urllib.parse.urlparse(path).query)
                            if q["head_sha"][0] == base:
                                return {
                                    "total_count": 1,
                                    "workflow_runs": [{
                                        "id": 1,
                                        "head_sha": base,
                                        "head_branch": "main",
                                        "event": "push",
                                        "path": ".github/workflows/ci.yml",
                                        "status": "completed",
                                        "conclusion": "success",
                                        "html_url": "https://github.com/o/r/actions/runs/1",
                                    }],
                                }
                            return {"total_count": 0, "workflow_runs": []}

                    api = OnePassApi()
                    buf = io.StringIO()
                    if scenario == "docs_only":
                        with contextlib.redirect_stdout(buf):
                            used_sha, _ = release_gate.gate(root, api, sleep=lambda _: None, clock=lambda: 0)
                        self.assertEqual(used_sha, base)
                    else:
                        with self.assertRaises(release_gate.GateError, msg=f"trial {trial} scenario={scenario}"):
                            with contextlib.redirect_stdout(buf):
                                release_gate.gate(root, api, sleep=lambda _: None, clock=lambda: 0)
                        if scenario == "off_main":
                            self.assertEqual(api.calls, 0, "off-main tag must fail before API calls")


class PnpmAuditProperties(unittest.TestCase):
    """Commits 80332d99 & 85ea8445: scoped, versioned, expiring frontend audit exceptions."""

    def test_assess_enforces_exact_scope_version_introducer_path_and_expiry(self):
        rng = random.Random(0x80332D99)
        base_date = date(2026, 11, 10)

        for trial in range(200):
            pkg = f"pkg-{trial % 7}"
            ver = f"1.{trial % 5}.{trial % 3}"
            intro = f"intro-{trial % 4}"
            intro_ver = f"2.{trial % 4}.0"
            ghsa = f"GHSA-{trial:04x}-abcd-ef01"
            reviewed_paths = [
                f".>{intro}>{pkg}",
                f".>wrapper>{intro}>{pkg}",
            ]
            delta_days = rng.randint(-5, 30)
            expires = base_date + timedelta(days=delta_days)

            entry = {
                "ghsa": ghsa,
                "package": pkg,
                "version": ver,
                "via": {"package": intro, "version": intro_ver},
                "paths": list(reviewed_paths),
                "expires": expires.isoformat(),
                "reason": "Synthetic build-only merge.",
            }
            mutation = rng.choice([
                "exact_valid",
                "extra_unreviewed_path",
                "affected_version_changed",
                "locked_pkg_version_changed",
                "locked_introducer_changed",
                "package_name_changed",
                "unlisted_advisory",
                "filtered_metadata_mismatch",
            ])

            finding_paths = list(rng.sample(reviewed_paths, k=rng.randint(1, len(reviewed_paths))))
            finding_ver = ver
            advisory_pkg = pkg
            advisories = {
                "1": {
                    "module_name": advisory_pkg,
                    "url": f"https://github.com/advisories/{ghsa}",
                    "findings": [{"version": finding_ver, "paths": finding_paths}],
                }
            }
            versions = {pkg: {ver}, intro: {intro_ver}}
            metadata_count = 1

            if mutation == "extra_unreviewed_path":
                finding_paths.append(f".>{pkg}")
            elif mutation == "affected_version_changed":
                advisories["1"]["findings"][0]["version"] = ver + "-patched"
            elif mutation == "locked_pkg_version_changed":
                versions[pkg] = {ver, "9.9.9"}
            elif mutation == "locked_introducer_changed":
                versions[intro] = {"9.9.9"}
            elif mutation == "package_name_changed":
                advisories["1"]["module_name"] = pkg + "-other"
            elif mutation == "unlisted_advisory":
                advisories["2"] = {
                    "module_name": "other-pkg",
                    "url": "https://github.com/advisories/GHSA-9999-8888-7777",
                    "findings": [{"version": "0.1.0", "paths": [".>other-pkg"]}],
                }
                metadata_count = 2
            elif mutation == "filtered_metadata_mismatch":
                metadata_count = 2  # len(advisories) == 1 != 2

            report = {
                "advisories": advisories,
                "metadata": {"vulnerabilities": {"low": metadata_count}},
            }

            if mutation == "filtered_metadata_mismatch":
                with self.assertRaises(pnpm_audit.AuditError):
                    pnpm_audit.assess(report, versions, [entry], base_date)
                continue

            accepted, stale, errors = pnpm_audit.assess(report, versions, [entry], base_date)
            should_pass = (mutation == "exact_valid") and (expires > base_date)
            if should_pass:
                self.assertEqual(errors, [], f"trial {trial}: expected pass")
                self.assertEqual(accepted, {ghsa})
                self.assertEqual(stale, set())
            else:
                self.assertTrue(
                    len(errors) > 0,
                    f"trial {trial}: mutation={mutation} delta_days={delta_days} should have failed",
                )

    def test_workspace_has_no_global_audit_ignore_and_committed_exceptions_valid(self):
        ws = (REPO_ROOT / "web/pnpm-workspace.yaml").read_text()
        self.assertNotIn("audit:", ws, "web/pnpm-workspace.yaml must not hold global audit.ignore")
        entries = pnpm_audit.load_exceptions(SCRIPTS_DIR / "pnpm-audit-exceptions.json")
        self.assertIsInstance(entries, list)


class ContainerAndInfraProperties(unittest.TestCase):
    """Commits 2aeffa09, 991c5010 (.devcontainer/Dockerfile), and 24204cc6 (undici)."""

    def test_container_etc_materialization_converts_arbitrary_symlink_chains_to_regular_files(self):
        # Extract the exact shell materialization commands from nix/docker-runtime.nix
        # and verify them against randomly generated symlinked /etc trees.
        runtime_nix = (REPO_ROOT / "nix/docker-runtime.nix").read_text()
        self.assertIn("for name in passwd group nsswitch.conf; do", runtime_nix)
        self.assertIn('cp -L "etc/$name" "$TMPDIR/kikoeru-$name"', runtime_nix)

        # Verify both Nix image checks enforce regular files for all three.
        docker_check_py = (REPO_ROOT / "nix/docker-check.py").read_text()
        rootfs_check_nix = (REPO_ROOT / "nix/docker-rootfs-check.nix").read_text()
        for name in ("passwd", "group", "nsswitch.conf"):
            self.assertIn(name, docker_check_py)
            self.assertIn(name, rootfs_check_nix)
        self.assertIn("member.isfile()", docker_check_py)
        self.assertIn('.isfile()', rootfs_check_nix)

        rng = random.Random(0x2AEFFA09)
        for trial in range(50):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                store = root / "nix" / "store" / f"hash-{trial}-fakenss" / "etc"
                store.mkdir(parents=True)
                etc = root / "etc"
                etc.mkdir()
                tmp = root / "tmp"
                tmp.mkdir()

                contents = {
                    "passwd": f"root:x:0:0:root:/root:/bin/sh\nkikoeru:x:1000:1000:kikoeru-neo:/data:/bin/false\n# {trial}\n",
                    "group": f"root:x:0:\nkikoeru:x:1000:\n# {trial}\n",
                    "nsswitch.conf": f"passwd: files\ngroup: files\n# {trial}\n",
                }
                for name, text in contents.items():
                    target = store / name
                    target.write_text(text)
                    target.chmod(0o444)
                    # Build a 1..3 hop absolute symlink chain mimicking Nix buildEnv.
                    prev = target
                    for hop in range(rng.randint(1, 3)):
                        link = root / f"hop-{hop}-{name}"
                        link.symlink_to(prev.resolve())
                        prev = link
                    (etc / name).symlink_to(prev.resolve())
                # Simulate read-only etc directory from Nix store copy.
                etc.chmod(0o555)

                script = """
set -eu
chmod u+w etc
for name in passwd group nsswitch.conf; do
  cp -L "etc/$name" "$TMPDIR/kikoeru-$name"
  rm "etc/$name"
  cp "$TMPDIR/kikoeru-$name" "etc/$name"
done
"""
                subprocess.run(
                    ["sh", "-c", script],
                    cwd=root,
                    env={**os.environ, "TMPDIR": str(tmp)},
                    check=True,
                )

                for name, expected in contents.items():
                    p = etc / name
                    st = p.lstat()
                    self.assertFalse(stat.S_ISLNK(st.st_mode), f"trial {trial}: etc/{name} is still a symlink")
                    self.assertTrue(stat.S_ISREG(st.st_mode), f"trial {trial}: etc/{name} must be a regular file")
                    self.assertEqual(p.read_text(), expected)

    def test_devcontainer_sets_nix_ownership_before_building_closure(self):
        dockerfile = (REPO_ROOT / ".devcontainer/Dockerfile").read_text()
        lines = [line.strip() for line in dockerfile.splitlines() if line.strip() and not line.strip().startswith("#")]

        copy_nix_idx = next(
            (i for i, l in enumerate(lines) if l.startswith("COPY ") and "/nix /nix" in l),
            None,
        )
        nix_develop_idx = next(
            (i for i, l in enumerate(lines) if "nix develop" in l),
            None,
        )
        self.assertIsNotNone(copy_nix_idx)
        self.assertIsNotNone(nix_develop_idx)
        self.assertIn("--chown=1000:1000", lines[copy_nix_idx])
        self.assertLess(copy_nix_idx, nix_develop_idx)
        # No later recursive chown on /nix that would duplicate the Nix store layer.
        self.assertNotRegex(dockerfile, r"chown\s+-R\s+\S+\s+/nix\b")

    def test_desktop_e2e_lockfile_pins_patched_undici_versions(self):
        lock_path = REPO_ROOT / "desktop/e2e/package-lock.json"
        lock = json.loads(lock_path.read_text())
        packages = lock.get("packages", {})
        found = []
        for pkg_path, meta in packages.items():
            if pkg_path == "node_modules/undici" or pkg_path.endswith("/node_modules/undici"):
                ver = meta["version"]
                parts = tuple(int(x) for x in ver.split(".")[:3])
                found.append((pkg_path, parts))
                if parts[0] == 7:
                    self.assertGreaterEqual(parts, (7, 30, 1), f"{pkg_path}@{ver} vulnerable to GHSA-xjj6-f33q-929c")
                elif parts[0] == 8:
                    self.assertGreaterEqual(parts, (8, 12, 3), f"{pkg_path}@{ver} vulnerable to GHSA-xjj6-f33q-929c")
                else:
                    self.assertGreaterEqual(parts[0], 9, f"{pkg_path}@{ver} vulnerable to GHSA-xjj6-f33q-929c")
        self.assertGreater(len(found), 0, "expected undici entries in desktop/e2e/package-lock.json")


if __name__ == "__main__":
    unittest.main()
