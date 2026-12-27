"""Real CLI/process acceptance for universal Slopgate (SG-TEST-001).

Run with Python 3.11+: python tests/acceptance/test_universal.py --binary PATH.
Compiler tests require explicitly provisioned test tools; no scan installs them.
"""
from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

REPOSITORY = Path(__file__).resolve().parents[2]
BINARY = Path(os.environ.get("SLOPGATE_TEST_BINARY", REPOSITORY / "target/debug/slopgate-rs")).resolve()
TOOL_ROOT = Path(os.environ["SLOPGATE_TEST_TOOLS"]).resolve() if os.environ.get("SLOPGATE_TEST_TOOLS") else None
REQUIRE_COMPILERS = os.environ.get("SLOPGATE_REQUIRE_COMPILERS") == "1"


def execute(args: list[str], cwd: Path, timeout: float = 20.0, home: Path | None = None) -> subprocess.CompletedProcess[str]:
    env = os.environ.copy()
    if home is not None:
        env["HOME"] = str(home)
    for key in ("GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "SLOPGATE_PROGRESS"):
        env.pop(key, None)
    env["PYTHONIOENCODING"] = "utf-8"
    return subprocess.run(args, cwd=cwd, env=env, text=True, encoding="utf-8", capture_output=True, timeout=timeout, check=False)


class GateAcceptance(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory(prefix="slopgate-universal-")
        self.addCleanup(self.temporary.cleanup)
        self.base = Path(self.temporary.name)
        self.root = self.base / "repo"
        self.root.mkdir()
        (self.root / "src").mkdir()
        (self.root / ".slopgate").mkdir()
        self.git("init", "--quiet")
        self.git("config", "user.email", "acceptance@example.invalid")
        self.git("config", "user.name", "Slopgate acceptance fixture")
        self.write("src/source.data", "clean source\n")
        self.config("")

    def write(self, relative: str, contents: str) -> Path:
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(contents, encoding="utf-8")
        return path

    def config(self, extra: str = "", *, native_ast: bool = False, roots: list[str] | None = None) -> None:
        self.write(".slopgate/config.toml", f"roots = {json.dumps(roots or ['src'])}\nexts = []\nastEnabled = {str(native_ast).lower()}\n" + extra)

    def git(self, *args: str) -> str:
        result = execute(["git", *args], self.root)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def gate(self, *args: str, expected: int, timeout: float = 20, home: Path | None = None) -> subprocess.CompletedProcess[str]:
        result = execute([str(BINARY), *args, "--config", str(self.root / ".slopgate/config.toml")], self.root, timeout, home)
        self.assertEqual(result.returncode, expected, f"args={args}\nstdout={result.stdout}\nstderr={result.stderr}")
        return result

    def scan(self, expected: int, *, tier: str = "commit", timeout: float = 20) -> dict:
        result = self.gate("scan", "--scope", "repo", "--tier", tier, "--format", "json", expected=expected, timeout=timeout)
        data = json.loads(result.stdout)
        self.assertEqual(data["exitCode"], expected)
        self.assertEqual(data["infraFailed"], expected == 2)
        return data

    def add_regex(self, pattern: str = "FORBIDDEN_TOKEN", identifier: str = "project/no-slop") -> None:
        self.write(".slopgate/rules.json", json.dumps({"project": [{"id": identifier, "severity": "high", "pattern": pattern, "resolution": "Remove the forbidden content.", "canary": "FORBIDDEN_TOKEN", "negativeCanary": ["clean"], "scanTestFiles": True}]}))
        self.config('rules = ["./rules.json"]\n')

    def adapter(self, behavior: str = "pass", *, required: bool = True, scope: str = "project", tier: str = "commit", timeout_ms: int = 5000, **settings: object) -> None:
        shutil.copyfile(REPOSITORY / "tests/acceptance/protocol_adapter.py", self.root / "adapter.py")
        self.config('[adapters.example]\n' + f'executable = {json.dumps(sys.executable)}\nargs = ["adapter.py"]\n' + f'required = {str(required).lower()}\nscope = "{scope}"\ntier = "{tier}"\ntimeoutMs = {timeout_ms}\nmaxOutputBytes = 65536\n' + '[adapters.example.settings]\n' + '\n'.join(f'{key} = {json.dumps(value, ensure_ascii=False)}' for key, value in {"behavior": behavior, **settings}.items()) + '\n')

    def test_regex_all_languages_and_test_files_have_same_gate_contract(self) -> None:
        self.add_regex()
        for name in ("app.ts", "view.tsx", "module.mts", "module.cts", "app.py", "app.rs", "page.astro", "script.sh", "unknown.language", "regression.test.rs"):
            with self.subTest(name=name):
                self.write(f"src/{name}", "FORBIDDEN_TOKEN\n")
                self.gate("--file", f"src/{name}", expected=1)
        data = self.scan(1, tier="fast")
        findings = [finding for finding in data["violations"] if finding["id"] == "project/no-slop"]
        self.assertEqual(len(findings), 10)
        self.assertTrue(all(finding["line"] == 1 for finding in findings))

    def test_required_protocol_failure_never_becomes_clean(self) -> None:
        for behavior in ("error", "malformed", "empty", "version", "field", "contradict", "nonzero", "traversal", "location", "severity"):
            with self.subTest(behavior=behavior):
                self.adapter(behavior)
                data = self.scan(2)
                self.assertTrue(data["errors"])
                self.assertEqual(next(c for c in data["coverage"] if c["id"] == "example")["status"], "error")

    @unittest.skipIf(os.name == "nt", "POSIX named-pipe source validation")
    def test_protocol_cannot_block_on_a_named_pipe_source(self) -> None:
        self.adapter("fail")
        source = self.root / "src/source.data"
        source.unlink()
        os.mkfifo(source)
        # Keep the pipe outside discovery so this reaches response normalization
        # rather than merely testing the source enumerator's existing safeguard.
        self.write("safe/clean.data", "clean\n")
        config = self.root / ".slopgate/config.toml"
        config.write_text(config.read_text().replace('["src"]', '["safe"]'))
        self.scan(2, timeout=5)

    def test_protocol_finding_is_blocking_and_provenance_is_owned_by_gate(self) -> None:
        self.adapter("fail")
        data = self.scan(1)
        finding = data["violations"][0]
        self.assertEqual(finding["engine"], "adapter:example")
        self.assertEqual(finding["fullLine"], "clean source")
        self.assertEqual(finding["id"], "example/no-slop")

    def test_malformed_response_retains_bounded_checker_stderr(self) -> None:
        self.adapter("malformed")
        data = self.scan(2)
        self.assertTrue(any("fixture diagnostic: malformed response" in error for error in data["errors"]))

    def test_optional_error_is_visible_and_explicit(self) -> None:
        self.adapter("malformed", required=False)
        data = self.scan(0)
        coverage = next(item for item in data["coverage"] if item["id"] == "example")
        self.assertFalse(coverage["required"])
        self.assertEqual(coverage["status"], "optional-error")
        self.assertTrue(coverage["details"])

    def test_fast_tier_never_runs_commit_adapter(self) -> None:
        record = self.base / "request.json"
        self.adapter("pass", record=str(record))
        self.gate("--file", "src/source.data", expected=0)
        self.assertFalse(record.exists())
        self.scan(0)
        request = json.loads(record.read_text())
        self.assertIsNone(request["files"])
        self.assertEqual(request["scope"], "project")

    def test_config_only_and_deletion_only_commits_still_run_project_checks(self) -> None:
        record = self.base / "request.json"
        self.adapter("pass", record=str(record))
        self.git("add", ".")
        self.git("commit", "--quiet", "-m", "fixture")
        self.write("package-lock.json", "{}\n")
        self.git("add", "package-lock.json")
        self.gate("--staged", expected=0)
        self.assertTrue(record.exists())
        self.git("commit", "--quiet", "-m", "config-only")
        record.unlink()
        self.git("rm", "src/source.data")
        self.gate("--staged", expected=0)
        self.assertTrue(record.exists())
        self.assertIsNone(json.loads(record.read_text())["files"])

    def test_staged_health_telemetry_does_not_replace_required_failure_policy(self) -> None:
        self.adapter("error")
        self.git("add", ".")
        self.git("commit", "--quiet", "-m", "fixture")
        health = self.root / ".slopgate/cache/checker-health.json"
        for count in (1, 2):
            self.gate("--staged", expected=2)
            state = json.loads(health.read_text())
            self.assertEqual(state["checkers"]["example"]["consecutiveFailures"], count)
        self.adapter("pass")
        self.git("add", ".")
        self.gate("--staged", expected=0)
        state = json.loads(health.read_text())
        self.assertEqual(state["checkers"]["example"]["consecutiveFailures"], 0)
        self.assertIn("lastOk", state["checkers"]["example"])

    def test_commit_paths_that_differ_from_the_working_tree_are_rejected(self) -> None:
        self.add_regex()
        self.git("add", ".")
        self.git("commit", "--quiet", "-m", "fixture")
        self.write("src/source.data", "FORBIDDEN_TOKEN\n")
        self.git("add", "src/source.data")
        self.write("src/source.data", "clean but unstaged\n")
        self.gate("--staged", expected=2)
        self.git("add", "src/source.data")
        self.write("src/removed.data", "new input\n")
        self.git("add", "src/removed.data")
        self.gate("--staged", expected=0)
        (self.root / "src/removed.data").unlink()
        self.gate("--staged", expected=2)

    def test_paths_outside_the_commit_neither_block_nor_report(self) -> None:
        self.add_regex()
        self.write("src/unrelated.data", "clean\n")
        self.git("add", ".")
        self.git("commit", "--quiet", "-m", "fixture")
        self.write("src/unrelated.data", "FORBIDDEN_TOKEN\n")
        self.write("src/untracked.data", "FORBIDDEN_TOKEN\n")
        self.write("src/source.data", "clean change\n")
        self.git("add", "src/source.data")
        self.gate("--staged", expected=0)
        self.write("src/source.data", "FORBIDDEN_TOKEN\n")
        self.git("add", "src/source.data")
        result = self.gate("--staged", expected=1)
        report = result.stdout + result.stderr
        self.assertIn("src/source.data", report)
        self.assertNotIn("src/unrelated.data", report)
        self.assertNotIn("src/untracked.data", report)

    def test_project_checks_disclose_paths_outside_the_commit(self) -> None:
        self.adapter("pass")
        self.git("add", ".")
        self.git("commit", "--quiet", "-m", "fixture")
        self.write("src/source.data", "clean change\n")
        self.git("add", "src/source.data")
        self.assertNotIn("outside this commit", self.gate("--staged", expected=0).stderr)
        self.write("src/untracked.data", "new input\n")
        self.assertIn("1 unstaged or untracked path(s) outside this commit", self.gate("--staged", expected=0).stderr)

    def test_incomplete_scan_cannot_create_update_or_prune_baseline(self) -> None:
        self.adapter("error")
        baseline = self.root / ".slopgate/baseline.json"
        self.gate("baseline", expected=2)
        self.assertFalse(baseline.exists())
        self.adapter("pass")
        self.gate("baseline", expected=0)
        previous = baseline.read_bytes()
        self.adapter("error")
        for args in (("baseline", "--update"), ("baseline", "--prune"), ("baseline", "--prune", "--update")):
            self.gate(*args, expected=2)
            self.assertEqual(baseline.read_bytes(), previous)

    def test_suppression_does_not_authorize_new_identical_copies(self) -> None:
        self.add_regex()
        self.write("src/source.data", "FORBIDDEN_TOKEN\n")
        entry = {"id": "project/no-slop", "file": "src/source.data", "lineHash": hashlib.sha1(b"FORBIDDEN_TOKEN").hexdigest()}
        self.write(".slopgate/suppressions.json", json.dumps({"version": 1, "entries": [entry]}))
        self.gate("--file", "src/source.data", expected=0)
        self.write("src/source.data", "FORBIDDEN_TOKEN\nFORBIDDEN_TOKEN\n")
        data = self.scan(1, tier="fast")
        self.assertEqual(len(data["violations"]), 1)
        self.assertEqual(data["violations"][0]["line"], 2)

    def test_adapter_cannot_change_and_restage_inputs_while_claiming_success(self) -> None:
        self.adapter("mutate-index")
        self.git("add", ".")
        self.git("commit", "--quiet", "-m", "stable fixture")
        result = self.gate("--staged", expected=2)
        self.assertIn("tree changed", result.stderr)

    @unittest.skipUnless(sys.platform == "linux", "other systems do not store such names")
    def test_a_name_in_another_encoding_outside_the_scan_does_not_stop_a_commit_check(self) -> None:
        self.add_regex()
        old = os.fsdecode(b"docs/caf\xe9.txt")
        (self.root / "docs").mkdir()
        (self.root / old).write_text("text\n", encoding="utf-8")
        self.write("src/accepted.data", "FORBIDDEN_TOKEN\n")
        self.gate("baseline", expected=0)
        self.git("add", ".")
        self.git("commit", "--quiet", "--message", "base")
        self.git("checkout", "--quiet", "-b", os.fsdecode(b"caf\xe9"))
        for change in (["rm", "--quiet", old], ["mv", old, "docs/cafe.txt"]):
            with self.subTest(change=change[0]):
                self.git(*change)
                self.gate("--staged", expected=0)
                self.write("src/source.data", "FORBIDDEN_TOKEN\n")
                self.git("add", ".")
                self.assertIn("project/no-slop", self.gate("--staged", expected=1).stderr)
                self.git("reset", "--quiet", "--hard")

    def test_commit_check_neither_needs_nor_changes_the_index_lock(self) -> None:
        self.add_regex()
        self.git("add", ".")
        self.git("commit", "--quiet", "--message", "base")
        self.write("src/source.data", "clean change\n")
        self.git("add", ".")
        # Git would store the new time of the unchanged file if it could take the lock.
        os.utime(self.root / "src/source.data", (1, 1))
        index, lock = self.root / ".git/index", self.root / ".git/index.lock"
        before = index.read_bytes()
        self.gate("--staged", expected=0)
        self.assertFalse(lock.exists())
        lock.write_bytes(b"")
        self.gate("--staged", expected=0)
        self.assertTrue(lock.exists())
        self.assertEqual(index.read_bytes(), before)

    def test_a_check_that_cannot_use_its_policy_files_says_so(self) -> None:
        self.add_regex()
        self.git("add", ".")
        for name in ("suppressions", "baseline"):
            with self.subTest(name=name):
                broken = self.write(f".slopgate/{name}.json", "{")
                self.assertIn(f"INCOMPLETE: invalid {name}", self.gate("--staged", expected=2).stderr)
                broken.unlink()

    def test_adapter_cannot_change_a_staged_file_while_claiming_success(self) -> None:
        for behavior, message in (("mutate-index", "tree changed"), ("mutate-worktree", "staged inputs changed during execution")):
            with self.subTest(behavior=behavior):
                self.adapter(behavior)
                self.write("src/source.data", "staged content\n")
                self.git("add", ".")
                self.assertIn(message, self.gate("--staged", expected=2).stderr)

    def test_timeout_output_flood_and_exited_parent_are_bounded(self) -> None:
        for behavior in ("sleep", "flood"):
            self.adapter(behavior, timeout_ms=150)
            started = time.monotonic()
            self.scan(2, timeout=5)
            self.assertLess(time.monotonic() - started, 4.0)
        self.adapter("descendant")
        started = time.monotonic()
        self.scan(0, timeout=5)
        self.assertLess(time.monotonic() - started, 4.0)

    def test_exited_adapter_has_no_surviving_descendant(self) -> None:
        marker = self.base / "surviving-child.txt"
        self.adapter("cleanup-proof", survivorMarker=str(marker))
        self.scan(0, timeout=5)
        time.sleep(1.2)
        self.assertFalse(marker.exists(), "adapter returned, but a descendant continued running")

    def test_absolute_editor_path_and_ordinary_relative_path_enforce_same_rule(self) -> None:
        self.add_regex()
        source = self.write("src/editor input.data", "FORBIDDEN_TOKEN\n")
        self.gate("--file", str(source.absolute()), expected=1)
        self.gate("--file", "src/editor input.data", expected=1)
        outside = self.base / "outside.data"
        outside.write_text("FORBIDDEN_TOKEN\n", encoding="utf-8")
        self.gate("--file", str(outside), expected=2)

    def test_partial_gate_configuration_preserves_unspecified_default_tier(self) -> None:
        self.add_regex()
        self.write("src/source.data", "FORBIDDEN_TOKEN\n")
        configuration = (self.root / ".slopgate/config.toml").read_text()
        self.write(".slopgate/config.toml", configuration + '\n[gate]\nstaged=["high"]\n')
        self.gate("--file", "src/source.data", expected=1)
        self.write(".slopgate/config.toml", configuration + '\n[gate]\nfile=["high"]\n')
        self.scan(1)
        self.write(".slopgate/config.toml", configuration + '\n[gate]\nfile=[]\n')
        self.gate("--file", "src/source.data", expected=0)
        self.scan(1)

    def test_shared_engine_id_cannot_be_shadowed_by_external_adapter(self) -> None:
        for identifier in ("regex", "ast"):
            self.config(f'[adapters.{identifier}]\nexecutable={json.dumps(sys.executable)}\n')
            self.gate("scan", "--scope", "repo", expected=2)

    def test_invalid_ux_configuration_does_not_silently_disable_rules(self) -> None:
        for value in ('1', '[]', '"hgh"'):
            self.config(f'[ux]\na11y={value}\n')
            self.gate("scan", "--scope", "repo", expected=2)

    def test_unknown_checker_unknown_config_and_missing_rule_directory_fail(self) -> None:
        for config in ('[checkers.typo-in-checker-name]\n', 'checkerConcurency = 5\n', 'astRules = "./missing"\n', 'checkerConcurrency = 0\n', '[adapters.bad]\nexecutable="x"\ntimeoutMs=0\n'):
            with self.subTest(config=config):
                self.config(config)
                self.gate("scan", "--scope", "repo", expected=2)

    def test_missing_source_and_invalid_regex_are_not_clean(self) -> None:
        self.gate("--file", "src/missing.data", expected=2)
        self.add_regex("(")
        self.gate("--file", "src/source.data", expected=2)

    def test_unicode_paths_and_repository_root_dot(self) -> None:
        self.add_regex()
        self.write("src/שלום data.py", "FORBIDDEN_TOKEN\n")
        self.gate("--file", "src/שלום data.py", expected=1)
        config = (self.root / ".slopgate/config.toml").read_text().replace('["src"]', '["."]')
        self.write(".slopgate/config.toml", config)
        self.gate("--file", "src/שלום data.py", expected=1)

    @unittest.skipIf(os.name == "nt", "Windows filenames cannot contain newline control characters")
    def test_git_newline_paths_use_nul_delimiters(self) -> None:
        self.add_regex()
        self.write("src/new\nline.data", "FORBIDDEN_TOKEN\n")
        self.git("add", ".")
        self.gate("--staged", expected=1)

    def test_parallelism_is_bounded_and_reporting_deterministic(self) -> None:
        state = self.base / "concurrency"
        shutil.copyfile(REPOSITORY / "tests/acceptance/protocol_adapter.py", self.root / "adapter.py")
        config = 'checkerConcurrency = 2\n'
        for i in range(6):
            config += f'[adapters.check{i}]\nexecutable={json.dumps(sys.executable)}\nargs=["adapter.py"]\n[adapters.check{i}.settings]\nbehavior="concurrency"\nstate={json.dumps(str(state))}\n'
        self.config(config)
        # Exercise repeated independent batches so sporadic platform lifecycle
        # or fixture-lock errors cannot hide behind a single successful launch.
        for iteration in range(12):
            with self.subTest(iteration=iteration):
                data = self.scan(0)
                with contextlib.closing(sqlite3.connect(state / "concurrency.sqlite", timeout=5)) as database:
                    self.assertEqual(database.execute("SELECT maximum FROM counters WHERE id = 1").fetchone()[0], 2)
                    self.assertEqual(database.execute("SELECT COUNT(*) FROM active").fetchone()[0], 0)
                ids = [coverage["id"] for coverage in data["coverage"]]
                self.assertEqual(ids, sorted(ids))

    def test_real_ast_rules_apply_outside_typescript_and_valid_fixture_is_clean(self) -> None:
        self.require_ast_grep()
        self.write(".slopgate/rules/no-print.yml", 'id: project-no-print\nlanguage: Python\nrule:\n  pattern: print($$$ARGS)\nseverity: error\nmessage: Use approved logging.\n')
        self.config('astRules="./rules"\n', native_ast=True)
        self.write("src/valid.py", "value = 1\n")
        self.write("src/invalid.py", "print('bad')\n")
        self.gate("--file", "src/valid.py", expected=0)
        self.gate("--file", "src/invalid.py", expected=1)
        data = self.scan(1, tier="fast")
        matching = [finding for finding in data["violations"] if finding["id"] == "project-no-print"]
        self.assertEqual([(finding["file"], finding["line"]) for finding in matching], [("src/invalid.py", 1)])

    @unittest.skipIf(os.name == "nt", "the agent hooks are POSIX shell scripts")
    def test_agent_hook_decisions(self) -> None:
        result = execute(["bash", str(REPOSITORY / "hooks/test-hooks-decisions.sh")], self.root, 120)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def require_ast_grep(self) -> None:
        if shutil.which("ast-grep") is None:
            if REQUIRE_COMPILERS:
                self.fail("required ast-grep test binary was not provisioned")
            self.skipTest("ast-grep not provisioned")

    def test_file_scan_reports_the_structural_findings_of_the_full_scan(self) -> None:
        self.require_ast_grep()
        scopes = {
            "everywhere": "",
            "package": "files:\n  - 'src/pkg/**'\n",
            "one-star": "files: ['src/*_view.py']\n",
            "elsewhere": "files:\n  - lib/**\n",
            "not-tests": "ignores:\n  - '**/test_*.py'\n",
            "braces": "files: ['src/{pkg,other}/*.py']\n",
            "marked": "files:\n- src/other/a.py # one file\n",
        }
        for identifier, scope in scopes.items():
            self.write(f".slopgate/rules/{identifier}.yml", f"id: {identifier}\nlanguage: Python\n{scope}rule:\n  pattern: print($$$ARGS)\nseverity: error\nmessage: Use approved logging.\n")
        self.config('astRules="./rules"\n', native_ast=True)
        expected = {
            "src/a.py": {"everywhere", "not-tests"},
            "src/pkg/a.py": {"everywhere", "package", "not-tests", "braces"},
            "src/pkg/test_a.py": {"everywhere", "package", "braces"},
            "src/deep/er/list_view.py": {"everywhere", "one-star", "not-tests"},
            "src/other/a.py": {"everywhere", "not-tests", "braces", "marked"},
        }
        for name in expected:
            self.write(name, "value = 1\nprint('bad')\n")
        full = {(finding["id"], finding["file"], finding["line"]) for finding in self.scan(1, tier="fast")["violations"]}
        self.assertEqual(full, {(identifier, name, 2) for name, identifiers in expected.items() for identifier in identifiers})
        alone = {}
        for name in expected:
            with self.subTest(name=name):
                result = self.gate("--file", name, expected=1)
                self.assertEqual(self.reported(result), {finding for finding in full if finding[1] == name})
                alone[name] = self.loaded_rules(result)
        # The first commit check loads every rule, the next ones only those their files need.
        self.git("add", ".")
        self.git("commit", "--quiet", "--message", "base")
        loaded = []
        for names in (list(expected), ["src/pkg/test_a.py", "src/other/a.py"], ["src/pkg/test_a.py"]):
            with self.subTest(names=names):
                for name in names:
                    self.write(name, "value = 2\nprint('bad')\n")
                self.git("add", *names)
                result = self.gate("--staged", expected=1, home=self.base / "home")
                self.assertEqual(self.reported(result), {finding for finding in full if finding[1] in names})
                loaded.append(self.loaded_rules(result))
                self.git("reset", "--quiet", "--hard")
        self.assertGreater(loaded[0], loaded[1])
        self.assertGreater(loaded[1], max(alone["src/pkg/test_a.py"], alone["src/other/a.py"]))
        self.assertEqual(loaded[2], alone["src/pkg/test_a.py"])

    @staticmethod
    def reported(result: subprocess.CompletedProcess[str]) -> set[tuple[str, str, int]]:
        report = re.sub(r"\x1b\[[0-9;]*m", "", result.stderr)
        return {(identifier, file, int(line)) for identifier, file, line in re.findall(r"^\[HIGH\] (\S+) (\S+):(\d+)$", report, re.MULTILINE)}

    def loaded_rules(self, result: subprocess.CompletedProcess[str]) -> int:
        count = re.search(r"effectiveRuleCount=(\d+)", result.stderr)
        self.assertIsNotNone(count, result.stderr)
        return int(count[1])

    def path_rule(self, name: str, identifier: str, glob: str) -> None:
        self.write(f".slopgate/rules/{name}.yml", f"id: {identifier}\nlanguage: Python\nfiles: ['{glob}']\nrule:\n  pattern: print($$$ARGS)\nseverity: error\nmessage: Use approved logging.\n")

    def test_file_scan_matches_path_lists_against_a_linked_path_as_given(self) -> None:
        self.require_ast_grep()
        self.path_rule("near", "near", "src/**")
        self.path_rule("real", "real", "packages/**")
        self.config('astRules="./rules"\n', native_ast=True)
        self.write("packages/shared/a.py", "print('bad')\n")
        self.write("src/clean.py", "value = 1\n")
        try:
            os.symlink(os.path.join("..", "packages", "shared"), self.root / "src/shared", target_is_directory=True)
        except OSError:
            self.skipTest("symbolic links are not available")
        report = self.gate("--file", "src/shared/a.py", expected=1).stderr
        self.assertIn("near", report)
        self.assertNotIn("real", report)

    def test_file_scan_reports_unused_suppressions_whatever_rules_apply(self) -> None:
        self.require_ast_grep()
        self.path_rule("near", "near", "src/**")
        self.path_rule("far", "far", "lib/**")
        self.config('astRules="./rules"\n[gate]\nfile = ["critical", "high", "medium"]\n', native_ast=True, roots=["src", "tools"])
        for name in ("src/a.py", "tools/a.py"):
            self.write(name, "# ast-grep-ignore\nvalue = 1\n")
            self.assertIn("unused-suppression", self.gate("--file", name, expected=1).stderr)
        self.write("tools/a.py", "value = 1\n")
        self.gate("--file", "tools/a.py", expected=0)

    def test_file_scan_loads_rule_files_unchanged(self) -> None:
        self.require_ast_grep()
        # Without an identifier a rule is named after its file, and a line break added to
        # the end of this one would become part of the expression.
        self.write(".slopgate/rules/no-print.yml", "language: Python\nseverity: error\nmessage: Use approved logging.\nrule:\n  kind: identifier\n  regex: |\n    ^print$")
        self.path_rule("other", "other", "src/**")
        self.write("src/a.py", "print\n")
        self.config('astRules="./rules"\n', native_ast=True)
        self.assertIn("no-print", self.gate("--file", "src/a.py", expected=1).stderr)
        self.config('astRules="./rules"\nastDisable=["no-print"]\n', native_ast=True)
        self.gate("--file", "src/a.py", expected=0)

    def test_duplicate_structural_rules_fail_the_scan_of_a_file_both_cover(self) -> None:
        self.require_ast_grep()
        self.path_rule("one", "same", "src/**")
        self.path_rule("two", "same", "**/*.py")
        self.config('astRules="./rules"\n', native_ast=True)
        self.write("src/a.py", "value = 1\n")
        self.assertIn("Duplicate rule id", self.gate("--file", "src/a.py", expected=2).stderr)

    def test_a_copy_of_a_shipped_rule_is_loaded_once_and_a_changed_copy_is_explained(self) -> None:
        self.require_ast_grep()
        shipped = REPOSITORY / "rules/baseline/ast"
        copies = self.root / ".slopgate/rules"
        shutil.copytree(shipped, copies)
        self.config('astRules="./rules"\n', native_ast=True)
        self.write("src/a.ts", "try { read(); } catch {}\n")
        for args in (("--file", "src/a.ts"), ("scan", "--scope", "repo", "--tier", "fast")):
            result = self.gate(*args, expected=1)
            self.assertEqual((result.stdout + result.stderr).count("src/a.ts:1"), 1, result.stderr)
        changed = copies / "empty-catch-block-ts.yml"
        changed.write_text(changed.read_text(encoding="utf-8") + "# ours\n", encoding="utf-8")
        error = self.gate("--file", "src/a.ts", expected=2).stderr
        for part in ("Duplicate rule id", str(changed), str(shipped), "astDisable"):
            self.assertIn(part, error)

    def test_a_configuration_that_checks_nothing_is_incomplete(self) -> None:
        for disabled in ("", "[checkers]\ntsc = false\n"):
            self.config(disabled)
            self.git("add", ".")
            for args in (("--file", "src/source.data"), ("--staged",), ("scan", "--scope", "repo")):
                self.assertIn("no rule and no checker", self.gate(*args, expected=2).stderr)
        self.write(".slopgate/empty.json", '{"project": []}')
        self.config('rules = ["./empty.json"]\n')
        self.assertIn("contains no rule", self.gate("--file", "src/source.data", expected=2).stderr)

    def test_a_missing_rule_folder_is_incomplete_and_an_empty_one_of_a_new_project_is_not(self) -> None:
        self.require_ast_grep()
        self.config('astRules="./rules"\n', native_ast=True)
        self.git("add", ".")
        for args in (("--file", "src/source.data"), ("--file", "src/absent.data"), ("--staged",), ("scan", "--scope", "repo")):
            self.gate(*args, expected=2)
        (self.root / ".slopgate/rules").mkdir()
        self.gate("--file", "src/source.data", expected=0)
        # An installation that lost its rules has nothing else to load.
        (self.base / "engine/rules/baseline/ast").mkdir(parents=True)
        with mock.patch.dict(os.environ, SLOPGATE_ENGINE_ROOT=str(self.base / "engine")):
            self.assertIn("loaded no rule", self.gate("--file", "src/source.data", expected=2).stderr)

    def test_a_finding_accepted_from_a_text_rule_stays_accepted_once(self) -> None:
        self.require_ast_grep()
        self.config('baseline = ["as-any"]\n')
        self.write("src/a.ts", "const a = b as any;\n")
        self.gate("baseline", expected=0)
        self.config('baseline = ["as-any"]\n', native_ast=True)
        for _ in range(2):
            self.scan(0)
            self.gate("baseline", "--prune", expected=0)
        self.write("src/a.ts", "const a = b as any;\nconst a = b as any;\n")
        self.assertEqual([v["line"] for v in self.scan(1)["violations"]], [2])

    def test_structural_packs_read_code_and_not_prose_in_every_kind_of_file(self) -> None:
        self.require_ast_grep()
        self.config('baseline = ["as-any", "ts-suppress", "eval-ban", "no-stubs", "no-console"]\n', native_ast=True)
        prose = "// as good as any, and eval(code) is only a word here\n"
        code = "const a = b as any;\nconsole.log(a);\n"
        for name in ("a.ts", "a.tsx", "a.mts", "a.cts"):
            self.write(f"src/{name}", prose + code)
        self.write("src/a.astro", f"---\n{prose}{code}---\n<p>b as any, eval(code) {{c as any}}</p>\n<script>\n// @ts-ignore\neval(x);\n</script>\n")
        self.write("src/a.test.ts", code)
        findings = self.scan(1, tier="fast")["violations"]
        found = {(finding["file"], finding["id"], finding["line"]) for finding in findings}
        expected = {(f"src/{name}", rule, line) for name in ("a.ts", "a.tsx", "a.mts", "a.cts") for rule, line in (("as-any-cast", 2), ("console-call", 3))}
        expected |= {("src/a.astro", rule, line) for rule, line in (("as-any-cast", 3), ("console-call", 4), ("as-any-cast", 6), ("ts-suppress-added", 8), ("eval-dynamic-code", 9))}
        self.assertEqual(found, expected)
        markup = "<p>b as any, eval(code) {c as any}</p>"
        self.assertEqual([(v["text"], v["fullLine"]) for v in findings if (v["file"], v["line"]) == ("src/a.astro", 6)], [(markup, markup)])

    def test_broken_structural_rule_fails_every_scan_it_can_affect(self) -> None:
        self.require_ast_grep()
        self.write(".slopgate/rules/broken.yml", "id: broken\nlanguage: Python\nfiles: ['src/pkg/**']\nrule:\n  kind: no_such_kind\n")
        self.config('astRules="./rules"\n', native_ast=True)
        self.write("src/pkg/a.py", "value = 1\n")
        self.write("src/b.py", "value = 1\n")
        self.assertIn("broken.yml", self.gate("--file", "src/pkg/a.py", expected=2).stderr)
        self.gate("--file", "src/b.py", expected=0)
        self.scan(2, tier="fast")
        self.git("add", ".")
        self.gate("--staged", expected=2)

    def test_every_commit_check_reports_a_broken_rule_that_does_not_concern_the_commit(self) -> None:
        self.require_ast_grep()
        home = self.base / "home"
        self.path_rule("near", "near", "src/**")
        self.path_rule("far", "far", "lib/**")
        self.config('astRules="./rules"\n', native_ast=True)
        self.write("src/a.py", "value = 1\n")
        self.git("add", ".")
        for _ in range(2):
            self.gate("--staged", expected=0, home=home)
        broken = self.root / ".slopgate/rules/far.yml"
        working = broken.read_text(encoding="utf-8")
        broken.write_text(working.replace("pattern: print($$$ARGS)", "kind: no_such_kind"), encoding="utf-8")
        self.git("add", ".")
        for _ in range(2):
            self.assertIn("far.yml", self.gate("--staged", expected=2, home=home).stderr)
        broken.write_text(working, encoding="utf-8")
        self.git("add", ".")
        self.gate("--staged", expected=0, home=home)

    def test_linked_worktree_uses_its_own_root(self) -> None:
        self.add_regex()
        self.git("add", ".")
        self.git("commit", "--quiet", "-m", "fixture")
        linked = self.base / "linked"
        self.git("worktree", "add", "--quiet", "-b", "acceptance-linked", str(linked))
        self.addCleanup(lambda: execute(["git", "worktree", "remove", "--force", str(linked)], self.root))
        (linked / "src/source.data").write_text("FORBIDDEN_TOKEN\n", encoding="utf-8")
        result = execute([str(BINARY), "--file", "src/source.data", "--config", ".slopgate/config.toml"], linked)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)

    def install_typescript(self) -> None:
        node = shutil.which("node")
        typescript = TOOL_ROOT / "node_modules/typescript/bin/tsc" if TOOL_ROOT else None
        if not node or not typescript or not typescript.exists():
            if REQUIRE_COMPILERS:
                self.fail("required TypeScript fixture compiler was not provisioned")
            self.skipTest("TypeScript fixture compiler not provisioned")
        # Use a project-local real compiler, not a fake diagnostic producer.
        target = self.root / "node_modules/typescript"
        target.parent.mkdir(parents=True)
        shutil.copytree(typescript.parent.parent, target)
        bindir = self.root / "node_modules/.bin"
        bindir.mkdir()
        if os.name == "nt":
            self.write("node_modules/.bin/tsc.cmd", f'@"{node}" "%~dp0\\..\\typescript\\bin\\tsc" %*\r\n')
        else:
            self.write("node_modules/.bin/tsc", f'#!/bin/sh\nexec "{node}" "{target / "bin/tsc"}" "$@"\n').chmod(0o755)

    def test_real_typescript_compiler_checks_entire_configured_project(self) -> None:
        self.install_typescript()
        self.write("tsconfig.json", json.dumps({"compilerOptions": {"strict": True, "noEmit": True}, "include": ["src/**/*.ts"]}))
        self.write("src/untouched.ts", 'export const answer: number = "wrong";\n')
        self.config('[checkers.tsc]\nrequired=true\n', roots=["src"])
        self.gate("--file", "src/source.data", "--tier", "commit", expected=1, timeout=30)
        self.write("src/untouched.ts", 'export const answer: number = 42;\n')
        self.scan(0, timeout=30)

    OXLINT_RULES = '[checkers.oxlint.rules]\n"typescript/no-explicit-any" = "error"\n"typescript/no-floating-promises" = "error"\n"typescript/no-misused-promises" = "error"\n'

    def stand_in_oxlint(self, *, types: bool, version: str = "1.99.0") -> Path:
        """An executable with oxlint's contract: it reports an `any` and, with types, a call of save()."""
        record = self.base / "oxlint.jsonl"
        program = f'''#!{sys.executable}
import json, os, sys
arguments = sys.argv[1:]
files = arguments[arguments.index("--") + 1:]
types = "--type-aware" in arguments
threads = {{"--threads=" + os.environ.get("GOMAXPROCS", "all")}} & set(arguments)
open({str(record)!r}, "a").write(json.dumps({{"files": files, "types": types, "bounded": bool(threads)}}) + "\\n")
rules = json.load(open(arguments[arguments.index("-c") + 1]))["rules"]
found = []
for name in files:
    for number, line in enumerate(open(name), 1):
        for rule, text, typed in (("no-explicit-any", "any", False), ("no-floating-promises", "save();", True)):
            if text in line and (types or not typed):
                found.append({{"message": "No.", "code": f"typescript({{rule}})", "severity": "error", "filename": name, "labels": [{{"span": {{"line": number}}}}]}})
print(json.dumps({{"diagnostics": found, "number_of_files": len(files), "number_of_rules": len(rules) if types else 1}}))
sys.exit(1 if found else 0)
'''
        self.write("node_modules/.bin/oxlint", program).chmod(0o755)
        self.write("node_modules/oxlint/package.json", json.dumps({"version": version}))
        if types:
            self.write("node_modules/.bin/tsgolint", "").chmod(0o755)
        return record

    def test_oxlint_asked_for_but_not_installed_is_incomplete(self) -> None:
        self.write("src/a.ts", "export const a = 1;\n")
        self.config(self.OXLINT_RULES)
        for args in (("--file", "src/a.ts"), ("scan", "--scope", "repo")):
            self.assertIn("no local oxlint binary", self.gate(*args, expected=2).stderr)

    @unittest.skipIf(os.name == "nt", "the stand-in is a POSIX executable")
    def test_an_oxlint_that_hides_what_it_found_is_incomplete(self) -> None:
        self.config(self.OXLINT_RULES)
        self.git("add", ".")
        self.git("commit", "--quiet", "-m", "base")
        self.write("src/a.ts", "export const a = 1;\n")
        self.git("add", "src/a.ts")
        for version, expected in (("1.9.0", 2), ("1.75.0", 2), ("unknown", 2), ("1.76.0", 0), ("2.0.0-beta.1", 0)):
            self.stand_in_oxlint(types=True, version=version)
            for args in (("--file", "src/a.ts"), ("--staged",), ("scan", "--scope", "repo")):
                with self.subTest(version=version, args=args):
                    result = self.gate(*args, expected=expected)
                    self.assertEqual("needs oxlint 1.76" in result.stderr, expected == 2)

    @unittest.skipIf(os.name == "nt", "the stand-in is a POSIX executable")
    def test_an_oxlint_report_that_does_not_answer_the_question_is_incomplete(self) -> None:
        self.stand_in_oxlint(types=True)
        self.config(self.OXLINT_RULES)
        self.write("src/a.ts", "export const a = 1;\n")
        finding = {"message": "No.", "code": "typescript(no-explicit-any)", "severity": "error", "filename": "src/a.ts", "labels": [{"span": {"line": 1}}]}
        report = {"diagnostics": [finding, finding], "number_of_files": 1, "number_of_rules": 3}
        for change, status, said in (
            ({}, 1, ""),
            ({}, 2, "unexpected exit"),
            ({"number_of_files": 0}, 1, "of 1 files"),
            ({"diagnostics": [{**finding, "code": "eslint(no-eval)"}]}, 1, "cannot check src/a.ts:1"),
            ({"diagnostics": [{**finding, "filename": "src/b.ts"}]}, 1, "which it was not given"),
        ):
            with self.subTest(change=change, status=status):
                self.write("node_modules/.bin/oxlint", f"#!{sys.executable}\nprint({json.dumps({**report, **change})!r})\nraise SystemExit({status})\n")
                result = self.scan(2 if said else 1)
                self.assertIn(said, " ".join(result["errors"]))
                # A rule is reported once for a line.
                self.assertTrue(said or len(result["violations"]) == 1, result["violations"])

    @unittest.skipIf(os.name == "nt", "the stand-in is a POSIX executable")
    def test_a_comment_that_switches_oxlint_off_is_a_finding(self) -> None:
        self.stand_in_oxlint(types=True)
        self.config(self.OXLINT_RULES)
        self.write("src/a.ts", "export const a = 1; // oxlint-disable-line\n")
        self.write("src/b.js", "\n/* oxlint-disable no-console */\n")
        self.gate("--file", "src/a.ts", expected=1)
        found = {(v["file"], v["line"], v["id"]) for v in self.scan(1)["violations"]}
        self.assertEqual(found, {("src/a.ts", 1, "oxlint/disable-comment"), ("src/b.js", 2, "oxlint/disable-comment")})

    @unittest.skipIf(os.name == "nt", "the stand-in is a POSIX executable")
    def test_oxlint_reads_an_edit_then_the_commit_with_types_then_the_project(self) -> None:
        self.require_ast_grep()
        record = self.stand_in_oxlint(types=True)
        self.config('baseline = ["as-any", "unawaited-work"]\n' + self.OXLINT_RULES, native_ast=True)
        self.git("add", ".")
        self.git("commit", "--quiet", "-m", "base")
        self.write("src/a.ts", "async function save() {}\nconst a: any = 1;\nsave();\n[1].forEach(async () => {});\n")
        self.write("src/b.ts", "let c: any;\n")
        self.write("src/b.test.ts", "let c: any;\n")
        self.write("src/page.astro", "---\nlet c: any;\n---\n")
        self.git("add", "src/a.ts")
        self.gate("--file", "src/a.ts", expected=1)
        # The types come from files that are not part of the commit, so these are disclosed.
        self.assertIn("outside this commit", self.gate("--staged", expected=1).stderr)
        self.scan(1)
        calls = [json.loads(line) for line in record.read_text(encoding="utf-8").splitlines()]
        self.assertEqual([(call["files"], call["types"]) for call in calls], [(["src/a.ts"], False), (["src/a.ts"], True), (["src/a.ts", "src/b.ts"], True)])
        self.assertTrue(all(call["bounded"] for call in calls), calls)

        def found(tier: str) -> list[tuple[str, int, str]]:
            return sorted((v["file"], v["line"], v["id"]) for v in self.scan(1, tier=tier)["violations"])

        without_types = [("src/a.ts", 2, "oxlint/typescript/no-explicit-any"), ("src/a.ts", 4, "for-each-async"), ("src/b.ts", 1, "oxlint/typescript/no-explicit-any"), ("src/page.astro", 2, "explicit-any-annotation")]
        # Nothing is reported twice, and types only add to what an edit was told.
        self.assertEqual(found("fast"), without_types)
        self.assertEqual(found("commit"), sorted([*without_types, ("src/a.ts", 3, "oxlint/typescript/no-floating-promises")]))

    @unittest.skipIf(os.name == "nt", "the stand-in is a POSIX executable")
    def test_oxlint_rules_that_need_types_are_incomplete_without_them(self) -> None:
        self.stand_in_oxlint(types=False)
        self.config(self.OXLINT_RULES)
        self.git("add", ".")
        self.git("commit", "--quiet", "-m", "base")
        self.write("src/a.ts", "export const a = 1;\n")
        self.git("add", "src/a.ts")
        result = self.gate("--file", "src/a.ts", expected=0)
        self.assertIn("2 of 3 rules need types", result.stderr)
        self.assertIn("oxlint-tsgolint", self.gate("--staged", expected=2).stderr)
        self.assertIn("oxlint-tsgolint", " ".join(self.scan(2)["errors"]))

    @unittest.skipIf(os.name == "nt", "links the provisioned tools")
    def test_real_oxlint_finds_what_only_types_show(self) -> None:
        if not TOOL_ROOT or not (TOOL_ROOT / "node_modules/.bin/tsgolint").exists() or not shutil.which("node"):
            if REQUIRE_COMPILERS:
                self.fail("required oxlint and oxlint-tsgolint were not provisioned")
            self.skipTest("oxlint and oxlint-tsgolint not provisioned")
        self.require_ast_grep()
        self.git("add", ".")
        self.git("commit", "--quiet", "-m", "base")
        (self.root / "node_modules").symlink_to(TOOL_ROOT / "node_modules")
        self.write("tsconfig.json", json.dumps({"compilerOptions": {"strict": True, "noEmit": True, "target": "es2022", "module": "esnext", "moduleResolution": "bundler"}, "include": ["src"]}))
        self.write("src/store.ts", "export async function save(): Promise<void> {}\n")
        # The first line hides nothing: the adapter tells oxlint not to obey it.
        self.write("src/a.ts", '/* eslint-disable */\nimport { save } from "./store";\nexport function run(count: number, size?: number) {\n  save();\n  const some: any = count;\n  return [some, size || 5];\n}\n')
        self.config('baseline = ["as-any"]\n' + self.OXLINT_RULES + '"typescript/prefer-nullish-coalescing" = "error"\n', native_ast=True)
        fast = sorted((v["line"], v["id"]) for v in self.scan(1, tier="fast", timeout=60)["violations"])
        self.assertEqual(fast, [(5, "oxlint/typescript/no-explicit-any")])
        # oxlint skips such a name without a word, which must be said and must not stop the scan.
        self.write("src/vendor.min.js", "export const a = 1;\n")
        self.assertIn("1 file(s) not checked", self.gate("--file", "src/vendor.min.js", expected=0, timeout=60).stderr)
        found = sorted((v["line"], v["id"]) for v in self.scan(1, timeout=60)["violations"])
        self.assertEqual(found, [(4, "oxlint/typescript/no-floating-promises"), *fast, (6, "oxlint/typescript/prefer-nullish-coalescing")])
        # A commit of this file alone knows the types of the file it imports.
        self.git("add", "src/a.ts")
        staged = self.gate("--staged", expected=1, timeout=60)
        self.assertIn("no-floating-promises", staged.stdout + staged.stderr)
        self.write("src/broken.ts", "export const a = (;\n")
        self.assertIn("cannot check src/broken.ts:1", self.gate("--file", "src/broken.ts", expected=2, timeout=60).stderr)
        partly = self.scan(2, timeout=60)
        self.assertIn("cannot check src/broken.ts:1", " ".join(partly["errors"]))
        # What was found stays, also what oxlint would have taken over.
        kept = [(v["line"], v["id"]) for v in partly["violations"] if v["file"] == "src/a.ts"]
        for expected in ((5, "explicit-any-annotation"), (6, "oxlint/typescript/prefer-nullish-coalescing")):
            self.assertIn(expected, kept)
        (self.root / "src/broken.ts").unlink()
        self.config('[checkers.oxlint.rules]\n"typescript/no-such-rule" = "error"\n')
        self.assertIn("no-such-rule", self.gate("--file", "src/a.ts", expected=2, timeout=60).stderr)

    def test_typescript_solution_references_cannot_silently_pass_without_build_mode(self) -> None:
        self.install_typescript()
        self.write("tsconfig.json", json.dumps({"files": [], "references": [{"path": "./packages/library"}]}))
        self.write("packages/library/tsconfig.json", json.dumps({"compilerOptions": {"composite": True, "strict": True, "outDir": "../../dist/library"}, "include": ["*.ts"]}))
        self.write("packages/library/index.ts", 'export const answer: number = "wrong";\n')
        self.config('[checkers.tsc]\nrequired=true\n')
        error = self.scan(2, timeout=30)
        self.assertTrue(any("build=true" in message for message in error["errors"]))
        self.config('[checkers.tsc]\nrequired=true\nbuild=true\n')
        result = self.scan(1, timeout=30)
        self.assertTrue(any(finding["id"] == "tsc-TS2322" for finding in result["violations"]))
        self.write("packages/library/index.ts", 'export const answer: number = 42;\n')
        self.scan(0, timeout=30)

    def test_real_rust_cargo_adapter_distinguishes_compiler_error_from_infrastructure(self) -> None:
        if not shutil.which("cargo"):
            if REQUIRE_COMPILERS:
                self.fail("required Cargo test compiler was not provisioned")
            self.skipTest("Cargo not provisioned")
        self.write("Cargo.toml", '[package]\nname="slopgate-acceptance-fixture"\nversion="0.0.0"\nedition="2021"\n')
        self.write("src/lib.rs", "pub fn answer() -> u32 { 42 }\n")
        lock = execute(["cargo", "generate-lockfile", "--offline"], self.root)
        self.assertEqual(lock.returncode, 0, lock.stderr)
        self.config('[checkers.cargo-check]\nrequired=true\ntimeout=30\n')
        self.scan(0, timeout=40)
        self.write("src/lib.rs", 'pub fn answer() -> u32 { "wrong" }\n')
        data = self.scan(1, timeout=40)
        self.assertTrue(any(finding["id"] == "cargo-E0308" for finding in data["violations"]))


def main() -> None:
    global BINARY
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, required=True)
    known, remaining = parser.parse_known_args()
    BINARY = known.binary.resolve()
    if not BINARY.is_file():
        parser.error(f"binary does not exist: {BINARY}")
    unittest.main(argv=[sys.argv[0], *remaining], verbosity=2)


if __name__ == "__main__":
    main()
