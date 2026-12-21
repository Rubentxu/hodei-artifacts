#!/usr/bin/env python3
"""Unit and fixture tests for `scripts/test-cost-history.py` (HSP-245)."""

from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest

SCRIPT_PATH = Path(__file__).resolve().parent / "test-cost-history.py"


def load_module():
    spec = importlib.util.spec_from_file_location("test_cost_history", SCRIPT_PATH)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


tch = load_module()


class TestCostHistoryTests(unittest.TestCase):
    def test_openapi_gate_requires_pinned_local_tool_and_served_bytes(self):
        source = (SCRIPT_PATH.parent / 'check-openapi.sh').read_text()
        self.assertNotIn('npx -y', source)
        self.assertIn('2.90.0', source)
        self.assertIn('served.json', source)
        self.assertIn('--example export_openapi', source)
        self.assertIn('openapi::tests', source)
        self.assertIn('router::openapi_tests', source)

    def test_openapi_preview_gate_has_no_modular_authority(self):
        self._assert_openapi_concurrent_invocations([('clean', 0)])
        source = (SCRIPT_PATH.parent / 'check-openapi.sh').read_text()
        # The preview gate must not make its result depend on the legacy source
        # or bundle; those files remain historical reference material.
        self.assertNotIn('lint_document "$SRC"', source)
        self.assertNotIn('node "$CLI" bundle', source)
        self.assertNotIn('cmp -s "$BUNDLED"', source)
        self.assertIn('lint_document "$SERVED"', source)
        self.assertIn('cmp -s "$SERVED"', source)

    def test_openapi_gate_refuses_wrong_installed_tool_without_cargo(self):
        script = SCRIPT_PATH.parent / 'check-openapi.sh'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bindir = root / 'bin'
            bindir.mkdir()
            cli = root / 'cli.js'
            cli.touch()
            for name, body in {
                'git': '#!/bin/sh\nprintf "%s\\n" "$FIXTURE_ROOT"\n',
                'node': '#!/bin/sh\nprintf "2.89.0\\n"\n',
                'cargo': '#!/bin/sh\ntouch "$FIXTURE_ROOT/cargo-was-called"\nexit 99\n',
            }.items():
                path = bindir / name
                path.write_text(body)
                path.chmod(0o755)
            env = dict(os.environ, PATH=str(bindir) + os.pathsep + os.environ['PATH'], REDOCLY_CLI=str(cli), FIXTURE_ROOT=str(root), UAT_ROOT=str(root / 'target/openapi'))
            result = subprocess.run(['bash', str(script)], cwd=root, env=env, capture_output=True, text=True, timeout=10)
            self.assertEqual(result.returncode, 77, result.stderr)
            self.assertIn('NOT_RUN', result.stderr)
            self.assertFalse((root / 'cargo-was-called').exists())

    def test_openapi_concurrent_invocations_preserve_own_results(self):
        self._assert_openapi_concurrent_invocations([
            ('error', 1), ('warning', 0), ('lint-exit', 1),
            ('incomplete', 1), ('export-drift', 3), ('zero-tests', 1),
        ])

    def _assert_openapi_concurrent_invocations(self, fault_cases):
        script = SCRIPT_PATH.parent / 'check-openapi.sh'
        # Git, Node and Cargo below are unit-test doubles, not native tooling.
        for fault, expected in fault_cases:
            with self.subTest(fault=fault), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / 'docs/openapi').mkdir(parents=True)
                # No modular YAML exists: a preview gate must not depend on it.
                (root / 'docs/openapi/served.json').write_text('{}')
                (root / 'target/openapi').mkdir(parents=True)
                sentinel = root / 'target/openapi/lint.log'
                sentinel.write_text('foreign evidence')
                bindir = root / 'bin'
                bindir.mkdir()
                git = bindir / 'git'
                git.write_text('#!/bin/sh\nprintf "%s\\n" "$FIXTURE_ROOT"\n')
                git.chmod(0o755)
                cli = root / 'cli.js'
                cli.touch()
                node = bindir / 'node'
                node.write_text('''#!/usr/bin/env python3
import json, os, pathlib, sys, time
root = pathlib.Path(os.environ['FIXTURE_ROOT'])
who = os.environ['FIXTURE_WHO']
phase = sys.argv[2]
if phase == '--version':
    print('2.90.0')
    sys.exit(0)
(root / (who + '-' + phase)).touch()
# Check every lint argument: config is not another contract input.
if phase != 'lint':
    sys.exit(98)
inputs = []
config = None
format_seen = False
args = iter(sys.argv[3:])
for argument in args:
    if argument == '--format=json' and not format_seen:
        format_seen = True
    elif argument == '--config' and config is None:
        value = next(args, None)
        if value is None:
            sys.exit(98)
        config = pathlib.Path(value).resolve()
        if (config.name != 'served-lint.yaml'
                or config.parent.parent != (root / 'target/openapi').resolve()
                or not config.parent.name.startswith('run.')
                or not config.is_file()):
            sys.exit(98)
    elif argument.startswith('-'):
        sys.exit(98)
    else:
        inputs.append(pathlib.Path(argument).resolve())
if (inputs != [(root / 'docs/openapi/served.json').resolve()]
        or not format_seen or config is None):
    sys.exit(98)
# Both invocations reach served lint; each must preserve its own evidence.
other = 'bad' if who == 'good' else 'good'
until = time.monotonic() + 10
while not (root / (other + '-' + phase)).exists():
    if time.monotonic() > until: sys.exit(99)
    time.sleep(0.01)
if phase == 'lint':
    if who == 'bad' and os.environ['FIXTURE_FAULT'] == 'incomplete':
        print('{}')
        sys.exit(0)
    warnings = int(who == 'bad' and os.environ['FIXTURE_FAULT'] == 'warning')
    errors = int(who == 'bad' and os.environ['FIXTURE_FAULT'] == 'error')
    problems = [{'severity': 'error' if errors else 'warn', 'ruleId': 'fixture',
                 'message': 'fixture diagnostic', 'location': [{'pointer': '#/paths'}]}] if errors or warnings else []
    print(json.dumps({'totals': {'errors': errors, 'warnings': warnings, 'ignored': 0},
                      'problems': problems, 'message': 'is valid'}))
    if who == 'bad' and os.environ['FIXTURE_FAULT'] == 'lint-exit':
        sys.exit(1)
''')
                node.chmod(0o755)
                cargo = bindir / 'cargo'
                cargo.write_text('''#!/usr/bin/env python3
import os, sys
bad = os.environ['FIXTURE_WHO'] == 'bad'
fault = os.environ['FIXTURE_FAULT']
if sys.argv[1] == 'run':
    print('wrong' if bad and fault == 'export-drift' else '{}', end='')
else:
    count = 0 if bad and fault == 'zero-tests' else 2
    print(f'test result: ok. {count} passed; 0 failed;')
''')
                cargo.chmod(0o755)
                env = dict(os.environ, PATH=str(bindir) + os.pathsep + os.environ['PATH'], REDOCLY_CLI=str(cli), FIXTURE_ROOT=str(root), FIXTURE_FAULT=fault, UAT_ROOT=str(root / 'target/openapi'))
                jobs = [subprocess.Popen(['bash', str(script)], cwd=root, env=dict(env, FIXTURE_WHO=who), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) for who in ('good', 'bad')]
                outputs = [job.communicate(timeout=30) for job in jobs]
                self.assertEqual([job.returncode for job in jobs], [0, expected], str(outputs))
                self.assertEqual({path.name for path in root.glob('*-lint')}, {'good-lint', 'bad-lint'})
                self.assertFalse(list(root.glob('*-bundle')))
                self.assertFalse(list((root / 'docs/openapi').glob('*.yaml')))
                self.assertEqual(sentinel.read_text(), 'foreign evidence')
                runs = list((root / 'target/openapi').glob('run.*'))
                self.assertEqual(len(runs), 2)
                self.assertEqual(sum(json.loads((run / 'served-lint.log').read_text()).get('totals', {}).get('warnings', 0) for run in runs), int(fault == 'warning'))
                if fault == 'warning':
                    self.assertIn('1 warnings', outputs[1][0])
                    self.assertIn('WARNING fixture', outputs[1][0])
                if fault == 'lint-exit':
                    self.assertTrue(all(json.loads((run / 'served-lint.log').read_text())['totals']['errors'] == 0 for run in runs))
                    self.assertIn('OpenAPI validation failed', outputs[1][1])

    def test_helm_diagnostics_are_isolated_and_wrong_errors_cannot_pass(self):
        source = (SCRIPT_PATH.parent / 'test-helm-chart.sh').read_text()
        whitelist = source.split('# Capture each render', 1)[1].split('\n# --- Dgraph live-boot contract', 1)[0]
        fixtures = source.split('for f in "$chart"/fixtures/rojo-*.yaml', 1)[1].split('\n\nif command -v kubeconform', 1)[0]
        body = '# Capture each render' + whitelist + '\nfor f in "$chart"/fixtures/rojo-*.yaml' + fixtures
        self.assertNotIn('/tmp/dgraph-whitelist-err', source)
        self.assertNotIn('/tmp/hsp404-err', source)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'fixtures').mkdir()
            (root / 'fixtures/rojo-one.yaml').touch()
            (root / 'fixtures/invalid-one.yaml').touch()
            for name in ('dgraph-whitelist-err', 'hsp404-err'):
                (root / name).write_text('foreign sentinel')
            helm = root / 'helm'
            helm.write_text('''#!/usr/bin/env python3
import os, pathlib, sys, time
root = pathlib.Path(os.environ['FIXTURE_ROOT'])
participant = os.environ['PARTICIPANT']
count_file = root / (participant + '-count')
n = int(count_file.read_text()) + 1 if count_file.exists() else 1
count_file.write_text(str(n))
(root / (participant + '-' + str(n))).touch()
other = 'bad' if participant == 'good' else 'good'
deadline = time.monotonic() + 10
while not (root / (other + '-' + str(n))).exists():
    if time.monotonic() > deadline:
        sys.exit(99)
    time.sleep(0.01)
args = ' '.join(sys.argv[1:])
if 'securityWhitelist=bogus' in args:
    expected = 'semicolon separated list of IPs or CIDRs'
elif 'securityWhitelist=' in args:
    expected = 'securityWhitelist'
else:
    expected = 'storageBinding'
# Misleading stdout must never substitute for this invocation's stderr.
print(expected)
print(expected if participant == 'good' else 'unrelated render failure', file=sys.stderr)
sys.exit(1)
''')
            helm.chmod(0o755)
            shell = 'set -eu\nchart="$FIXTURE_ROOT"\nfail=0\ncheck() { printf "%s: %s\\n" "$1" "$2"; [ "$2" = ok ] || fail=1; }\n' + body + '\nexit "$fail"\n'
            env = dict(os.environ, PATH=str(root) + os.pathsep + os.environ['PATH'], FIXTURE_ROOT=str(root), TMPDIR=str(root))
            processes = [subprocess.Popen(['bash', '-c', shell], env=dict(env, PARTICIPANT=name), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) for name in ('good', 'bad')]
            results = [p.communicate(timeout=30) for p in processes]
            self.assertEqual(processes[0].returncode, 0, str(results))
            self.assertEqual(processes[1].returncode, 1, str(results))
            self.assertEqual(results[0][0].count(': ok'), 4, str(results))
            self.assertEqual(results[1][0].count(': no'), 4, str(results))
            for name in ('dgraph-whitelist-err', 'hsp404-err'):
                self.assertEqual((root / name).read_text(), 'foreign sentinel')

    def test_selective_frontend_does_not_run_on_host_if_overlay_is_unavailable(self):
        spec = importlib.util.spec_from_file_location('frontend_fail_fixture', SCRIPT_PATH.parent / 'test_test_affected.py')
        assert spec is not None and spec.loader is not None
        fixture = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(fixture)
        gate = {'gate': 'frontend', 'kind': 'frontend', 'package': None, 'command': 'cd frontend && npm test',
                'reason': 'fixture', 'isolation': 'isolated', 'parallelizable': True,
                'shared_resources': [], 'test_threads': None}
        plan = {'gates': [gate], 'compile_plan': [],
                'lanes': {'parallel_isolated': [gate['gate']], 'serial_exclusive': []}}
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir, trace_dir = fixture._make_executor_repo(root, plan, 'import sys\nsys.exit(0)\n',
                {'frontend/package.json': '{}', 'frontend/node_modules/sentinel': 'keep'})
            for name, body in {'bwrap': '#!/bin/sh\nexit 1\n',
                               'npm': '#!/bin/sh\ntouch "$TRACE_DIR/npm-called"\n'}.items():
                path = bin_dir / name
                path.write_text(body)
                path.chmod(0o755)
            env = {'HODEI_TEST_COST_REPORTS_DIR': str(root / 'target/pipeline-runs/isolated/target/reports')}
            result = fixture._run_affected_sh(root, bin_dir, trace_dir, extra_env=env)
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            report = json.loads(fixture._only_report(root).read_text())
            frontend = next(g for g in report['gates'] if g['gate'] == 'frontend')
            self.assertEqual(frontend['status'], 'NOT_RUN')
            self.assertNotEqual(frontend.get('accreditation'), 'receipt')
            self.assertFalse((trace_dir / 'npm-called').exists())
            self.assertEqual((root / 'frontend/node_modules/sentinel').read_text(), 'keep')

    def test_selective_and_full_frontend_gates_run_concurrently_in_separate_overlays(self):
        spec = importlib.util.spec_from_file_location('frontend_affected_fixture', SCRIPT_PATH.parent / 'test_test_affected.py')
        assert spec is not None and spec.loader is not None
        fixture = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(fixture)
        gates = [
            {'gate': 'frontend', 'kind': 'frontend', 'package': None, 'command': 'cd frontend && npm test',
             'reason': 'fixture', 'isolation': 'isolated', 'parallelizable': True, 'shared_resources': [], 'test_threads': None},
            {'gate': 'frontend:type-check', 'kind': 'frontend', 'package': None, 'command': 'cd frontend && npm run type-check',
             'reason': 'fixture', 'isolation': 'isolated', 'parallelizable': True, 'shared_resources': [], 'test_threads': None},
        ]
        plan = {'gates': gates, 'compile_plan': [],
                'lanes': {'parallel_isolated': [gate['gate'] for gate in gates], 'serial_exclusive': []}}
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir, trace_dir = fixture._make_executor_repo(
                root, plan, 'import sys\nsys.exit(0)\n',
                {'frontend/package.json': '{}', 'frontend/node_modules/sentinel': 'keep'})
            npm = bin_dir / 'npm'
            npm.write_text('''#!/bin/sh
set -e
if [ "$1" = ci ]; then
  rm -rf node_modules
  mkdir node_modules
  printf full > node_modules/full
else
  test -f node_modules/full || test -f node_modules/sentinel
  printf private > node_modules/selected
fi
sleep 0.3
printf 'frontend fixture passed\\n'
''')
            npm.chmod(0o755)
            npx = bin_dir / 'npx'
            npx.write_text('''#!/bin/sh
set -e
if [ "$2" = install ]; then printf browser > "$PLAYWRIGHT_BROWSERS_PATH/installed"; else test -f "$PLAYWRIGHT_BROWSERS_PATH/installed"; fi
printf 'playwright fixture passed\\n'
''')
            npx.chmod(0o755)
            selective = root / 'target/pipeline-runs/selective/target/reports'
            full = root / 'target/pipeline-runs/full/target/reports'
            env = fixture._affected_sh_env(root, bin_dir, trace_dir, {'HODEI_TEST_COST_REPORTS_DIR': str(selective)})
            selective_proc = subprocess.Popen(fixture._affected_sh_cmd(root), cwd=root, env=env,
                                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            full_proc = subprocess.Popen([sys.executable, str(SCRIPT_PATH), 'frontend-sandbox', '--out-dir', str(full)],
                                        cwd=root, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            results = [selective_proc.communicate(timeout=45), full_proc.communicate(timeout=45)]
            if full_proc.returncode == 77 and 'bwrap' in results[1][1]:
                self.skipTest('real bubblewrap overlay is unavailable')
            self.assertEqual(full_proc.returncode, 0, results)
            self.assertEqual(selective_proc.returncode, 0, results)
            report = json.loads(fixture._only_report(root).read_text())
            self.assertTrue(all(gate['status'] == 'PASS' for gate in report['gates']), report)
            self.assertEqual(len(list(selective.glob('frontend-bwrap-*.jsonl'))), 2)
            phases = [json.loads(line) for line in (full / '.pipeline-phases.jsonl').read_text().splitlines()]
            self.assertEqual(len(phases), 4)
            self.assertEqual((root / 'frontend/node_modules/sentinel').read_text(), 'keep')
            self.assertFalse((root / 'frontend/node_modules/full').exists())
            self.assertFalse((root / 'frontend/node_modules/selected').exists())
            self.assertFalse((root / 'frontend/.hodei-home').exists())

    def test_frontend_overlay_distinguishes_setup_from_uncertain_child(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'frontend').mkdir()
            fake_bin = root / 'bin'
            fake_bin.mkdir()
            fake = fake_bin / 'bwrap'
            fake.write_text(f'''#!{sys.executable}
import os, sys
args = sys.argv[1:]
if '--json-status-fd' not in args: sys.exit(0)
fd = int(args[args.index('--json-status-fd') + 1])
if os.environ.get('CHILD_STARTED') == '1': os.write(fd, b'{{"child-pid":123}}\\n')
sys.exit(0 if os.environ.get('CHILD_STARTED') == 'fake-success' else 1)
''')
            fake.chmod(0o755)
            for name, started, expected in (('setup', '0', 77), ('uncertain', '1', 1), ('fake-success', 'fake-success', 77)):
                reports = root / 'target/pipeline-runs' / name / 'target/reports'
                env = dict(os.environ, PATH=f'{fake_bin}:{os.environ["PATH"]}', CHILD_STARTED=started)
                result = subprocess.run([sys.executable, str(SCRIPT_PATH), 'frontend-sandbox', '--out-dir', str(reports)],
                                        cwd=root, env=env, capture_output=True, text=True, timeout=20)
                self.assertEqual(result.returncode, expected, result.stderr)
                if started == '1':
                    self.assertIn('child started but has no consistent terminal outcome', result.stderr)
                    self.assertNotIn('NOT_RUN:', result.stderr)
                else:
                    self.assertIn('NOT_RUN:', result.stderr)

    def test_console_real_packaging_entrypoints_share_no_frontend_state(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            product = root / 'product'
            scripts = product / 'scripts'
            scripts.mkdir(parents=True)
            for name in ('test-console-distribution.sh', 'package-release.sh', 'build-console.sh'):
                path = scripts / name
                path.write_text((SCRIPT_PATH.parent / name).read_text())
                path.chmod(0o755)
            (product / 'Cargo.toml').write_text('version = "1.0.0"\n')
            for path in ('README.md', 'LICENSE', 'CHANGELOG.md', 'config/default.toml',
                         'config/release.toml', 'config/community/schema.json',
                         'config/community/policies.cedar', 'docs/community/quickstart.md',
                         'docs/openapi/served.json', 'scripts/community-quickstart.sh'):
                file = product / path
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_text('fixture')
            closure = scripts / 'check-production-closure.sh'
            closure.write_text('#!/bin/sh\nexit 0\n')
            closure.chmod(0o755)
            frontend = product / 'frontend'
            (frontend / 'node_modules').mkdir(parents=True)
            (frontend / 'node_modules/sentinel').write_text('untouched')
            (frontend / 'package.json').write_text('{}')
            fake_bin = root / 'bin'
            fake_bin.mkdir()
            commands = {
                'rustc': '#!/bin/sh\nprintf "host: test-target\\n"\n',
                'cargo': '''#!/bin/sh
if [ "$1" = metadata ]; then
  printf '{"target_directory":"%s"}\\n' "$CARGO_TARGET_DIR"
else
  mkdir -p "$CARGO_TARGET_DIR/debug"
  printf '#!/bin/sh\\nexit 0\\n' > "$CARGO_TARGET_DIR/debug/hodei-artifacts-api"
  chmod +x "$CARGO_TARGET_DIR/debug/hodei-artifacts-api"
fi
''',
                'npm': '''#!/bin/sh
set -e
if [ "$1" = ci ]; then
  rm -rf node_modules
  mkdir node_modules
  sleep 0.3
else
  mkdir -p dist/assets
  printf index > dist/index.html
  printf asset > dist/assets/app.js
fi
''',
                'helm': '#!/bin/sh\ncase "$*" in *console.enabled=false*) printf \'name: HODEI_CONSOLE__ROOT\\nvalue: ""\\n\'; exit 0;; esac\nprintf \'name: HODEI_CONSOLE__ROOT\\nvalue: "/app/web"\\nname: HODEI_CONSOLE__API_BASE_URL\\n\'\n',
                'podman': '#!/bin/sh\ntouch "$PODMAN_CALLED"\nexit 1\n',
            }
            for name, body in commands.items():
                path = fake_bin / name
                path.write_text(body)
                path.chmod(0o755)
            env = dict(os.environ, PATH=f'{fake_bin}:{os.environ["PATH"]}',
                       PODMAN_CALLED=str(root / 'podman-called'), HODEI_LAB_DOCTOR=str(root / 'missing-doctor'),
                       SOURCE_DATE_EPOCH='1')
            command = ['bash', str(scripts / 'test-console-distribution.sh'), str(root / 'work')]
            processes = [subprocess.Popen(command, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) for _ in range(2)]
            results = [p.communicate(timeout=40) for p in processes]
            if any('bwrap tmp-overlay or bind-fd is unavailable' in out for out, _ in results):
                self.skipTest('real bubblewrap overlay is unavailable')
            logs = [(p / 'package.log').read_text() for p in (root / 'work').glob('hodei-console-smoke-*') if (p / 'package.log').exists()]
            self.assertTrue(all(p.returncode == 77 for p in processes), (results, logs))
            for out, err in results:
                self.assertIn('the release carries the console next to the binary', out, err)
                self.assertIn('lab-doctor is unavailable', out, err)
            workdirs = list((root / 'work').glob('hodei-console-smoke-*'))
            self.assertEqual(len(workdirs), 2)
            for work in workdirs:
                archives = list((work / 'dist').glob('*.tar.gz'))
                self.assertEqual(len(archives), 1)
                with tarfile.open(archives[0], 'r:gz') as package:
                    self.assertTrue(any(member.name.endswith('/web/index.html') for member in package))
            self.assertEqual((frontend / 'node_modules/sentinel').read_text(), 'untouched')
            self.assertFalse((frontend / 'dist').exists())
            self.assertFalse((root / 'podman-called').exists())

    def test_frontend_overlay_stops_child_when_own_controller_dies(self):
        if not hasattr(os, 'pidfd_open') or not hasattr(signal, 'pidfd_send_signal'):
            self.skipTest('pidfd is unavailable')
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'frontend').mkdir()
            fake_bin = root / 'bin'
            fake_bin.mkdir()
            npm = fake_bin / 'npm'
            npm.write_text('#!/bin/sh\ntouch "$OBSERVED/start"\nsleep 4\ntouch "$OBSERVED/late"\n')
            npm.chmod(0o755)
            reports = root / 'target/reports'
            env = dict(os.environ, PATH=f'{fake_bin}:{os.environ["PATH"]}', OBSERVED=str(reports))
            process = subprocess.Popen([sys.executable, str(SCRIPT_PATH), 'frontend-sandbox', '--out-dir', str(reports)],
                                       cwd=root, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            deadline = time.monotonic() + 15
            try:
                while not (reports / 'start').exists() and process.poll() is None and time.monotonic() < deadline:
                    time.sleep(0.05)
                if not (reports / 'start').exists():
                    if process.poll() is None:
                        self.fail('frontend controller did not reach the child in time')
                    output, error = process.communicate(timeout=5)
                    if process.returncode == 77 and 'bwrap' in error:
                        self.skipTest('real bubblewrap overlay is unavailable')
                    self.fail(f'frontend child did not start: {process.returncode} {output} {error}')
                fd = os.pidfd_open(process.pid)
                try:
                    signal.pidfd_send_signal(fd, signal.SIGKILL)
                finally:
                    os.close(fd)
                process.communicate(timeout=10)
                time.sleep(5)
                self.assertFalse((reports / 'late').exists(), 'sandbox child survived the controller')
            finally:
                if process.poll() is None:
                    fd = os.pidfd_open(process.pid)
                    try:
                        signal.pidfd_send_signal(fd, signal.SIGKILL)
                    finally:
                        os.close(fd)
                    process.communicate(timeout=10)

    def test_frontend_pipeline_gate_uses_real_ephemeral_overlay(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            frontend = root / 'frontend'
            (frontend / 'node_modules').mkdir(parents=True)
            (frontend / 'node_modules/sentinel').write_text('preserve')
            (frontend / 'dist').mkdir()
            (frontend / 'dist/sentinel').write_text('preserve')
            fake_bin = root / 'bin'
            fake_bin.mkdir()
            npm = fake_bin / 'npm'
            npm.write_text('''#!/bin/sh
set -e
if [ "$1" = ci ]; then
  rm -rf node_modules
  mkdir node_modules
  printf private > node_modules/private
  sleep 0.3
else
  test -f node_modules/private
fi
printf 'fixture passed\\n'
''')
            npm.chmod(0o755)
            npx = fake_bin / 'npx'
            npx.write_text('''#!/bin/sh
set -e
if [ "$2" = install ]; then
  printf browser > "$PLAYWRIGHT_BROWSERS_PATH/installed"
else
  test -f "$PLAYWRIGHT_BROWSERS_PATH/installed"
fi
printf 'fixture passed\\n'
''')
            npx.chmod(0o755)
            env = dict(os.environ, PATH=f'{fake_bin}:{os.environ["PATH"]}')
            reports = [root / 'target/pipeline-runs' / name / 'target/reports' for name in ('first', 'second')]
            processes = [subprocess.Popen([sys.executable, str(SCRIPT_PATH), 'frontend-sandbox', '--out-dir', str(report)],
                         cwd=root, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) for report in reports]
            results = [p.communicate(timeout=40) for p in processes]
            if any(p.returncode == 77 and 'bwrap' in err for p, (_, err) in zip(processes, results)):
                self.skipTest('real bubblewrap overlay is unavailable')
            self.assertTrue(all(p.returncode == 0 for p in processes), results)
            for report in reports:
                phases = [json.loads(line) for line in (report / '.pipeline-phases.jsonl').read_text().splitlines()]
                self.assertEqual({phase['stage'] for phase in phases}, {'frontend:npm-ci', 'frontend:unit', 'frontend:type-check', 'frontend:playwright'})
                self.assertTrue(all(phase['status'] == 'PASSED' for phase in phases), phases)
            self.assertEqual((frontend / 'node_modules/sentinel').read_text(), 'preserve')
            self.assertFalse((frontend / 'node_modules/private').exists())
            self.assertEqual((frontend / 'dist/sentinel').read_text(), 'preserve')
            self.assertFalse((frontend / '.hodei-home').exists())
            self.assertFalse((frontend / '.hodei-browsers').exists())

    def test_frontend_pipeline_gate_records_blocked_if_overlay_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'frontend').mkdir()
            fake_bin = root / 'bin'
            fake_bin.mkdir()
            for name in ('bwrap', 'npm'):
                path = fake_bin / name
                path.write_text('#!/bin/sh\nexit 1\n' if name == 'bwrap' else '#!/bin/sh\ntouch "$NPM_CALLED"\n')
                path.chmod(0o755)
            reports = root / 'target/reports'
            env = dict(os.environ, PATH=f'{fake_bin}:{os.environ["PATH"]}', NPM_CALLED=str(root / 'npm-called'))
            proc = subprocess.run([sys.executable, str(SCRIPT_PATH), 'frontend-sandbox', '--out-dir', str(reports)],
                                  cwd=root, env=env, capture_output=True, text=True, timeout=20)
            self.assertEqual(proc.returncode, 77, proc.stderr)
            self.assertIn('NOT_RUN: frontend overlay', proc.stderr)
            phases = [json.loads(line) for line in (reports / '.pipeline-phases.jsonl').read_text().splitlines()]
            # The overlay was attempted and the environment refused it
            # (synthetic exit 77, no declared skip): BLOCKED, not NOT_RUN.
            self.assertEqual(phases[0]['status'], 'BLOCKED')
            self.assertFalse((root / 'npm-called').exists())

    def test_console_real_overlay_keeps_concurrent_builds_and_exports_separate(self):
        smoke = SCRIPT_PATH.parent / 'test-console-distribution.sh'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            scripts = root / 'product/scripts'
            scripts.mkdir(parents=True)
            frontend = root / 'product/frontend'
            (frontend / 'node_modules').mkdir(parents=True)
            (frontend / 'node_modules/sentinel').write_text('preserve')
            entry = scripts / smoke.name
            entry.write_text(smoke.read_text())
            fixture = root / 'fixture/pkg'
            (fixture / 'web/assets').mkdir(parents=True)
            (fixture / 'web/index.html').write_text('index')
            (fixture / 'web/assets/a.js').write_text('asset')
            (fixture / 'bin').mkdir()
            binary = fixture / 'bin/hodei-artifacts-api'
            binary.write_text('#!/bin/sh\nexit 0\n')
            binary.chmod(0o755)
            archive = root / 'release.tar.gz'
            subprocess.run(['tar', '-czf', str(archive), '-C', str(fixture.parent), 'pkg'], check=True)
            package = scripts / 'package-release.sh'
            package.write_text('#!/bin/sh\nset -e\nmkdir dist\nprintf isolated > dist/marker\nmkdir -p "$1"\ncp "$FIXTURE_ARCHIVE" "$1/release.tar.gz"\n')
            package.chmod(0o755)
            fake_bin = root / 'bin'
            fake_bin.mkdir()
            commands = {
                'npm': '#!/bin/sh\nset -e\nrm -rf node_modules\nmkdir node_modules\nprintf own > node_modules/marker\nsleep 0.3\n',
                'podman': '#!/bin/sh\ntouch "$PODMAN_CALLED"\nexit 1\n',
                'helm': '#!/bin/sh\ncase "$*" in *console.enabled=false*) printf \'name: HODEI_CONSOLE__ROOT\\nvalue: ""\\n\'; exit 0;; esac\nprintf \'name: HODEI_CONSOLE__ROOT\\nvalue: "/app/web"\\nname: HODEI_CONSOLE__API_BASE_URL\\n\'\n',
            }
            for name, body in commands.items():
                path = fake_bin / name
                path.write_text(body)
                path.chmod(0o755)
            env = dict(os.environ, PATH=f'{fake_bin}:{os.environ["PATH"]}',
                       FIXTURE_ARCHIVE=str(archive), PODMAN_CALLED=str(root / 'podman-called'))
            env.pop('HODEI_LAB_DOCTOR', None)
            processes = [subprocess.Popen(['bash', str(entry), str(root / 'work')], env=env,
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) for _ in range(2)]
            results = [p.communicate(timeout=30) for p in processes]
            if any('bwrap tmp-overlay or bind-fd is unavailable' in out for out, _ in results):
                self.skipTest('real bubblewrap overlay is unavailable')
            logs = [(p / 'package.log').read_text() for p in (root / 'work').glob('hodei-console-smoke-*') if (p / 'package.log').exists()]
            self.assertTrue(all(p.returncode == 77 for p in processes), (results, logs))
            for out, err in results:
                self.assertIn('the release carries the console next to the binary', out, err)
                self.assertIn('lab-doctor is unavailable', out, err)
            workdirs = list((root / 'work').glob('hodei-console-smoke-*'))
            self.assertEqual(len(workdirs), 2)
            for work in workdirs:
                self.assertTrue((work / 'dist/release.tar.gz').exists())
            self.assertEqual((frontend / 'node_modules/sentinel').read_text(), 'preserve')
            self.assertFalse((frontend / 'node_modules/marker').exists())
            self.assertFalse((frontend / 'dist').exists())
            self.assertFalse((root / 'podman-called').exists())

    def test_console_sandbox_setup_failure_is_not_run_without_host_mutation(self):
        smoke = SCRIPT_PATH.parent / 'test-console-distribution.sh'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            scripts = root / 'product/scripts'
            scripts.mkdir(parents=True)
            frontend = root / 'product/frontend'
            frontend.mkdir()
            (frontend / 'sentinel').write_text('unchanged')
            entry = scripts / smoke.name
            entry.write_text(smoke.read_text())
            package = scripts / 'package-release.sh'
            package.write_text('#!/bin/sh\ntouch "$CALLED_PACKAGE"\n')
            package.chmod(0o755)
            fake_bin = root / 'bin'
            fake_bin.mkdir()
            for name, body in {
                'bwrap': '#!/bin/sh\nexit 1\n',
                'podman': '#!/bin/sh\ntouch "$CALLED_PODMAN"\nexit 1\n',
                'helm': '#!/bin/sh\ncase "$*" in *console.enabled=false*) printf \'name: HODEI_CONSOLE__ROOT\\nvalue: ""\\n\'; exit 0;; esac\nprintf \'name: HODEI_CONSOLE__ROOT\\nvalue: "/app/web"\\nname: HODEI_CONSOLE__API_BASE_URL\\n\'\n',
            }.items():
                path = fake_bin / name
                path.write_text(body)
                path.chmod(0o755)
            env = dict(os.environ, PATH=f'{fake_bin}:{os.environ["PATH"]}',
                       CALLED_PACKAGE=str(root / 'package-called'), CALLED_PODMAN=str(root / 'podman-called'))
            result = subprocess.run(['bash', str(entry), str(root / 'work')], env=env, capture_output=True, text=True, timeout=20)
            self.assertEqual(result.returncode, 77, result.stderr)
            self.assertIn('bwrap tmp-overlay or bind-fd is unavailable', result.stdout)
            self.assertFalse((root / 'package-called').exists())
            self.assertFalse((root / 'podman-called').exists())
            self.assertEqual((frontend / 'sentinel').read_text(), 'unchanged')

    def test_oci_conformance_builds_are_owned_and_isolated(self):
        source = SCRIPT_PATH.parent / 'oci-conformance.sh'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            product = root / 'product'
            scripts = product / 'scripts'
            scripts.mkdir(parents=True)
            entry = scripts / source.name
            entry.write_text(source.read_text())
            subprocess.run(['git', 'init', '-q', str(product)], check=True)
            tree = root / 'distribution/conformance'
            tree.mkdir(parents=True)
            (tree / 'main.go').write_text('fixture')
            archive = root / 'fixture.tar.gz'
            subprocess.run(['tar', '-czf', str(archive), '-C', str(root), 'distribution'], check=True)
            fake_bin = root / 'bin'
            fake_bin.mkdir()
            commands = {
                'curl': '#!/bin/sh\ncat "$FIXTURE_ARCHIVE"\n',
                'sha256sum': '#!/bin/sh\nif [ "$#" = 0 ]; then cat >/dev/null; fi\nprintf "%s  fixture\\n" "${FAKE_DIGEST:-898a7fc644c5eae0accd6fc96fc019196ddd4c56eac72d1e14b0450c70a52ff5}"\n',
                'go': '#!/bin/sh\nprintf "#!/bin/sh\\nexit 0\\n" > "$3"\nchmod +x "$3"\n',
            }
            for name, body in commands.items():
                path = fake_bin / name
                path.write_text(body)
                path.chmod(0o755)
            env = dict(os.environ, PATH=f'{fake_bin}:{os.environ["PATH"]}', FIXTURE_ARCHIVE=str(archive))
            processes = [subprocess.Popen(['bash', str(entry)], cwd=product,
                         env=dict(env, HODEI_UAT_ROOT=f'target/uat/runs/{name}'),
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) for name in ('first', 'second')]
            results = [p.communicate(timeout=20) for p in processes]
            self.assertTrue(all(p.returncode == 0 for p in processes), results)
            roots = [product / 'target/uat/runs' / name / 'oci-conformance-build' for name in ('first', 'second')]
            for directory in roots:
                self.assertTrue((directory / 'oci-conformance').is_file())
            (roots[0] / 'foreign').write_text('preserve')
            repeat = subprocess.run(['bash', str(entry)], cwd=product,
                                    env=dict(env, HODEI_UAT_ROOT='target/uat/runs/first'),
                                    capture_output=True, text=True, timeout=20)
            self.assertNotEqual(repeat.returncode, 0)
            self.assertEqual((roots[0] / 'foreign').read_text(), 'preserve')
            bad = subprocess.run(['bash', str(entry)], cwd=product,
                                 env=dict(env, HODEI_UAT_ROOT='target/uat/runs/bad', FAKE_DIGEST='0' * 64),
                                 capture_output=True, text=True, timeout=20)
            self.assertEqual(bad.returncode, 2, bad.stderr)
            self.assertTrue((product / 'target/uat/runs/bad/oci-conformance-build/conformance/main.go').is_file())
            self.assertTrue((roots[1] / 'oci-conformance').is_file())

    def test_dgraph_gate_writes_status_only_in_its_run_root(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            scripts = root / 'scripts'
            scripts.mkdir()
            for name in ('dgraph-it-gate.sh', 'packslip-lab.sh'):
                path = scripts / name
                path.write_text((SCRIPT_PATH.parent / name).read_text())
                path.chmod(0o755)
            processes = []
            for name in ('first', 'second'):
                env = dict(os.environ, HODEI_UAT_ROOT=str(root / 'target/uat/runs' / name),
                           HODEI_UAT_RUN_ID=name, HODEI_LAB_RUN_ID=f'fixture-{name}', TMPDIR=str(root))
                env.pop('HODEI_GRAPH_IT_ENDPOINT', None)
                processes.append(subprocess.Popen(['bash', str(scripts / 'dgraph-it-gate.sh')], cwd=root, env=env,
                                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True))
            results = [p.communicate(timeout=10) for p in processes]
            self.assertTrue(all(p.returncode == 0 for p in processes), results)
            for name in ('first', 'second'):
                directory = root / 'target/uat/runs' / name
                self.assertIn(f'HODEI_UAT_RUN_ID={name}', (directory / 'dgraph-it-status.txt').read_text())
                self.assertTrue((directory / 'packslip-it-status.txt').exists())
            self.assertFalse((root / 'target/uat/dgraph-it-status.txt').exists())

    def test_selective_runner_histories_are_disjoint_under_concurrency(self):
        spec = importlib.util.spec_from_file_location('affected_fixture', SCRIPT_PATH.parent / 'test_test_affected.py')
        assert spec is not None and spec.loader is not None
        fixture = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(fixture)
        gate = {'gate': 'scripts:fixture', 'kind': 'scripts', 'package': None,
                'command': 'bash scripts/fixture.sh', 'reason': 'fixture',
                'isolation': 'isolated', 'parallelizable': True,
                'shared_resources': [], 'test_threads': None}
        plan = {'gates': [gate], 'compile_plan': [],
                'lanes': {'parallel_isolated': [gate['gate']], 'serial_exclusive': []}}
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir, trace_dir = fixture._make_executor_repo(
                root, plan, 'import sys\nsys.exit(0)\n',
                {'scripts/fixture.sh': '#!/bin/sh\ntouch "$TRACE_DIR/fixture-entered"\nwhile [ ! -f "$TRACE_DIR/fixture-release" ]; do sleep 0.01; done\nprintf "fixture-%s\\n" "$FIXTURE_MARK"\n'})
            reports = [root / 'target/pipeline-runs' / name / 'target/reports' for name in ('first', 'second')]
            processes = [fixture._start_affected_sh(root, bin_dir, trace_dir, extra_env={
                'HODEI_TEST_COST_REPORTS_DIR': str(reports[0]), 'FIXTURE_MARK': 'first'})]
            try:
                deadline = time.monotonic() + 10
                while not (trace_dir/'fixture-entered').exists():
                    self.assertLess(time.monotonic(), deadline); time.sleep(.01)
                processes.append(fixture._start_affected_sh(root, bin_dir, trace_dir, extra_env={
                    'HODEI_TEST_COST_REPORTS_DIR': str(reports[1]), 'FIXTURE_MARK': 'second'}))
                blocked = processes[1].communicate(timeout=30)
                self.assertEqual(processes[1].returncode, 1, blocked)
            finally:
                (trace_dir/'fixture-release').touch()
            owner = processes[0].communicate(timeout=30)
            self.assertEqual(processes[0].returncode, 0, owner)
            for report, mark, other in zip(reports, ('first', 'second'), ('second', 'first')):
                self.assertEqual(len(list((report / 'runs').glob('*.json'))), 1)
                logs = '\n'.join(path.read_text() for path in (report / 'inputs').rglob('*.log'))
                if mark == 'first': self.assertIn(f'fixture-{mark}', logs)
                else: self.assertNotIn('fixture-second', logs)
                self.assertNotIn(f'fixture-{other}', logs)
            self.assertFalse((root / 'target/reports').exists())
            outside = root / 'outside/target/reports'
            refused = fixture._run_affected_sh(root, bin_dir, trace_dir, extra_env={
                'HODEI_TEST_COST_REPORTS_DIR': str(outside)})
            self.assertEqual(refused.returncode, 2, refused.stdout + refused.stderr)
            self.assertIn('invalid HODEI_TEST_COST_REPORTS_DIR', refused.stderr)
            self.assertFalse(outside.exists())
            link = root / 'target/pipeline-runs/alias'
            link.symlink_to(root / 'target/pipeline-runs/first', target_is_directory=True)
            refused_link = fixture._run_affected_sh(root, bin_dir, trace_dir, extra_env={
                'HODEI_TEST_COST_REPORTS_DIR': str(link / 'target/reports')})
            self.assertEqual(refused_link.returncode, 2, refused_link.stdout + refused_link.stderr)
            self.assertIn('invalid HODEI_TEST_COST_REPORTS_DIR', refused_link.stderr)

    def test_selective_history_override_preserves_gpg_receipt_preflight(self):
        spec = importlib.util.spec_from_file_location('affected_gpg_fixture', SCRIPT_PATH.parent / 'test_test_affected.py')
        assert spec is not None and spec.loader is not None
        fixture = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(fixture)
        gate = {'gate': 'scripts:installer', 'kind': 'installer', 'package': None,
                'command': 'bash scripts/test-install.sh', 'reason': 'fixture',
                'isolation': 'exclusive', 'parallelizable': False,
                'shared_resources': [], 'test_threads': 1}
        plan = {'gates': [gate], 'compile_plan': [],
                'lanes': {'parallel_isolated': [], 'serial_exclusive': [gate['gate']]}}
        installer = '#!/bin/sh\ncommand -v gpg >/dev/null 2>&1 || exit 77\nprintf "executed\\n" >> "$TRACE_DIR/installer-runs"\n'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir, trace_dir = fixture._make_executor_repo(
                root, plan, 'import sys\nsys.exit(0)\n', {'scripts/test-install.sh': installer})
            system_bin = root / 'system-bin'
            system_bin.mkdir()
            for executable in Path('/usr/bin').iterdir():
                if executable.name not in {'gpg', 'gpg2'} and not executable.is_dir():
                    (system_bin / executable.name).symlink_to(executable)
            (root / '.git/info/exclude').write_text('system-bin/\n')
            gpg = bin_dir / 'gpg'
            gpg.write_text('#!/bin/sh\nexit 0\n')
            gpg.chmod(0o755)
            env = {'PATH': f'{bin_dir}:{system_bin}', 'HODEI_TEST_COST_REPORTS_DIR': str(root / 'target/pipeline-runs/first/target/reports')}
            first = fixture._run_affected_sh(root, bin_dir, trace_dir, extra_env=env)
            self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
            gpg.unlink()
            env['HODEI_TEST_COST_REPORTS_DIR'] = str(root / 'target/pipeline-runs/second/target/reports')
            second = fixture._run_affected_sh(root, bin_dir, trace_dir, extra_env=env)
            self.assertEqual(second.returncode, 1, second.stdout + second.stderr)
            report = json.loads(fixture._only_report(root).read_text())
            installer_result = next(item for item in report['gates'] if item['gate'] == 'scripts:installer')
            self.assertEqual(installer_result['status'], 'NOT_RUN')
            self.assertNotEqual(installer_result.get('accreditation'), 'receipt')
            self.assertEqual((trace_dir / 'installer-runs').read_text().splitlines(), ['executed'])
            for name in ('first', 'second'):
                self.assertEqual(len(list((root / 'target/pipeline-runs' / name / 'target/reports/runs').glob('*.json'))), 1)

    def test_package_release_refuses_existing_or_concurrent_output(self):
        source = SCRIPT_PATH.parent / 'package-release.sh'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            product = root / 'product'
            scripts = product / 'scripts'
            scripts.mkdir(parents=True)
            package = scripts / source.name
            package.write_text(source.read_text())
            (product / 'Cargo.toml').write_text('version = "1.0.0"\n')
            for path in ('README.md', 'LICENSE', 'CHANGELOG.md', 'config/default.toml',
                         'config/release.toml', 'config/community/schema.json',
                         'config/community/policies.cedar', 'docs/community/quickstart.md',
                         'docs/openapi/served.json', 'scripts/community-quickstart.sh'):
                file = product / path
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_text('fixture')
            for name, body in {
                'check-production-closure.sh': '#!/bin/sh\nexit 0\n',
                'build-console.sh': '#!/bin/sh\nmkdir -p "$1/assets"\nprintf index > "$1/index.html"\nprintf asset > "$1/assets/test.js"\n',
            }.items():
                file = scripts / name
                file.write_text(body)
                file.chmod(0o755)
            bin_dir = root / 'bin'
            bin_dir.mkdir()
            rustc = bin_dir / 'rustc'
            rustc.write_text('#!/bin/sh\nprintf "host: test-target\\n"\n')
            rustc.chmod(0o755)
            cargo = bin_dir / 'cargo'
            cargo.write_text('''#!/bin/sh
if [ "$1" = metadata ]; then
  printf '{"target_directory":"%s"}\\n' "$FAKE_TARGET"
else
  mkdir -p "$FAKE_TARGET/debug"
  printf '#!/bin/sh\\nexit 0\\n' > "$FAKE_TARGET/debug/hodei-artifacts-api"
  chmod +x "$FAKE_TARGET/debug/hodei-artifacts-api"
fi
''')
            cargo.chmod(0o755)
            env = dict(os.environ, PATH=f'{bin_dir}:{os.environ["PATH"]}', FAKE_TARGET=str(root / 'target'), HODEI_PACKAGE_PROFILE='debug', SOURCE_DATE_EPOCH='1')
            out = root / 'out'
            command = ['bash', str(package), str(out)]
            processes = [subprocess.Popen(command, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) for _ in range(2)]
            results = [p.communicate(timeout=20) for p in processes]
            self.assertEqual(sorted(p.returncode for p in processes), [0, 1], results)
            archive = out / 'hodei-artifacts-api-1.0.0-test-target.tar.gz'
            original = archive.read_bytes()
            self.assertTrue(original)
            with tarfile.open(archive, 'r:gz') as packaged:
                self.assertEqual(packaged.getmember('hodei-artifacts-api-1.0.0-test-target').mode, 0o755)
            rerun = subprocess.run(command, env=env, capture_output=True, text=True, timeout=20)
            self.assertNotEqual(rerun.returncode, 0)
            self.assertIn('fresh output directory', rerun.stderr)
            self.assertEqual(archive.read_bytes(), original)
            stage = out / 'stage/hodei-artifacts-api-1.0.0-test-target'
            self.assertTrue((stage / 'web/index.html').is_file())
            other = root / 'other'
            (other / 'stage/hodei-artifacts-api-1.0.0-test-target').mkdir(parents=True)
            marker = other / 'stage/hodei-artifacts-api-1.0.0-test-target/foreign'
            marker.write_text('preserve')
            refused = subprocess.run(['bash', str(package), str(other)], env=env, capture_output=True, text=True, timeout=20)
            self.assertNotEqual(refused.returncode, 0)
            self.assertEqual(marker.read_text(), 'preserve')
            linked = root / 'linked'
            linked.mkdir()
            foreign = root / 'foreign-archive'
            foreign.write_text('foreign data')
            (linked / archive.name).symlink_to(foreign)
            rejected_link = subprocess.run(['bash', str(package), str(linked)], env=env, capture_output=True, text=True, timeout=20)
            self.assertNotEqual(rejected_link.returncode, 0)
            self.assertEqual(foreign.read_text(), 'foreign data')
            self.assertTrue((linked / archive.name).is_symlink())

    def test_console_standalone_without_doctor_skips_before_podman(self):
        smoke = SCRIPT_PATH.parent / 'test-console-distribution.sh'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            scripts = root / 'product/scripts'
            scripts.mkdir(parents=True)
            (root / 'product/frontend').mkdir()
            standalone = scripts / smoke.name
            standalone.write_text(smoke.read_text())
            package = scripts / 'package-release.sh'
            package.write_text('#!/bin/sh\nmkdir -p "$1"\ncp "$FIXTURE_ARCHIVE" "$1/release.tar.gz"\n')
            package.chmod(0o755)
            fixture = root / 'fixture/pkg'
            (fixture / 'web/assets').mkdir(parents=True)
            (fixture / 'web/index.html').write_text('index')
            (fixture / 'web/assets/a.js').write_text('asset')
            (fixture / 'bin').mkdir()
            binary = fixture / 'bin/hodei-artifacts-api'
            binary.write_text('#!/bin/sh\nexit 0\n')
            binary.chmod(0o755)
            archive = root / 'release.tar.gz'
            subprocess.run(['tar', '-czf', str(archive), '-C', str(fixture.parent), 'pkg'], check=True)
            fake_bin = root / 'bin'
            fake_bin.mkdir()
            helm = fake_bin / 'helm'
            helm.write_text('''#!/bin/sh
case "$*" in *console.enabled=false*) printf 'name: HODEI_CONSOLE__ROOT\\nvalue: ""\\n'; exit 0;; esac
printf 'name: HODEI_CONSOLE__ROOT\\nvalue: "/app/web"\\nname: HODEI_CONSOLE__API_BASE_URL\\n'
''')
            helm.chmod(0o755)
            npm = fake_bin / 'npm'
            npm.write_text('#!/bin/sh\nexit 0\n')
            npm.chmod(0o755)
            podman = fake_bin / 'podman'
            podman.write_text('#!/bin/sh\ntouch "$PODMAN_CALLED"\nexit 1\n')
            podman.chmod(0o755)
            marker = root / 'podman-called'
            env = dict(os.environ, PATH=f'{fake_bin}:{os.environ["PATH"]}', FIXTURE_ARCHIVE=str(archive), PODMAN_CALLED=str(marker))
            env.pop('HODEI_LAB_DOCTOR', None)
            result = subprocess.run(['bash', str(standalone), str(root / 'work')], env=env, capture_output=True, text=True, timeout=20)
            self.assertEqual(result.returncode, 77, result.stderr)
            if 'bwrap tmp-overlay or bind-fd is unavailable' in result.stdout:
                self.skipTest('real bubblewrap overlay is unavailable')
            self.assertIn('lab-doctor is unavailable', result.stdout)
            self.assertIn('NOT_RUN:', result.stdout)
            self.assertNotIn('PASSED:', result.stdout)
            self.assertFalse(marker.exists())

    def test_console_work_directory_is_unique_under_concurrency(self):
        smoke = (SCRIPT_PATH.parent / 'test-console-distribution.sh').read_text(encoding='utf-8')
        setup = smoke[smoke.index('WORK_BASE='):smoke.index('CHART=')]
        with tempfile.TemporaryDirectory() as tmp:
            script = 'set -euo pipefail\n' + setup + '\nprintf "%s" "$WORK" > "$WORK/marker"\n'
            processes = [subprocess.Popen(['bash', '-c', script, 'smoke', tmp], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) for _ in range(2)]
            outputs = [process.communicate(timeout=10) for process in processes]
            self.assertTrue(all(process.returncode == 0 for process in processes), outputs)
            dirs = list(Path(tmp).glob('hodei-console-smoke-*'))
            self.assertEqual(len(dirs), 2)
            self.assertEqual({p.joinpath('marker').read_text() for p in dirs}, {str(p) for p in dirs})

    def test_console_service_failure_calls_fenced_doctor_with_manifest(self):
        smoke = (SCRIPT_PATH.parent / 'test-console-distribution.sh').read_text(encoding='utf-8')
        helpers = smoke[smoke.index('console_cleanup() {'):smoke.index('# --- 1. The render')]
        launch = smoke[smoke.index('    mkdir -p "$WORK/cas"'):smoke.index('    ready=0')]
        doctor = '''#!/usr/bin/env python3
import os, signal, sys
from pathlib import Path
args = sys.argv[1:]
manifest = Path(args[args.index('--manifest') + 1]).read_text().splitlines()
run = manifest[0].split('=', 1)[1]
fields = dict(item.split('=', 1) for item in manifest[1].split())
pid = int(fields['pid']); fd = os.pidfd_open(pid)
stat = Path(f'/proc/{pid}/stat').read_text().rsplit(') ', 1)[1].split()
assert stat[19] == fields['start_ticks']
assert ('HODEI_LAB_RUN_ID=' + run).encode() in Path(f'/proc/{pid}/environ').read_bytes().split(b'\\0')
signal.pidfd_send_signal(fd, signal.SIGTERM)
os.close(fd)
Path(os.environ['DOCTOR_CALLED']).write_text(manifest[1])
'''
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / 'package/bin/hodei-artifacts-api'
            binary.parent.mkdir(parents=True)
            binary.write_text('#!/bin/sh\nexec sleep 20\n')
            binary.chmod(0o755)
            doctor_path = root / 'doctor'
            doctor_path.write_text(doctor)
            doctor_path.chmod(0o755)
            script = ('set -euo pipefail\n' + helpers +
                      '\nWORK="$PWD"; ROOT="$PWD"; package="$PWD/package"; LAB_DOCTOR="$PWD/doctor"; run_token=fixture123; api_port=1; grpc_port=2; service_started=0\n' +
                      "trap 'rc=$?; console_cleanup || rc=1; exit \"$rc\"' EXIT\n" + launch + '\nfalse\n')
            marker = root / 'doctor.called'
            env = dict(os.environ, DOCTOR_CALLED=str(marker))
            result = subprocess.run(['bash', '-c', script], cwd=root, env=env, capture_output=True, text=True, timeout=10)
            self.assertNotEqual(result.returncode, 0)
            self.assertTrue(marker.exists(), result.stderr)
            self.assertIn('start_ticks=', marker.read_text())

    def test_console_cleanup_uses_owned_immutable_ids_with_a_simulated_runner(self):
        smoke = (SCRIPT_PATH.parent / 'test-console-distribution.sh').read_text(encoding='utf-8')
        helpers = smoke[smoke.index('console_cleanup() {'):smoke.index('# --- 1. The render')]
        start = smoke[smoke.index('  run_token="$(od'):smoke.index('  healthy=0')]
        runner = '''#!/usr/bin/env python3
import hashlib, json, os, sys
from pathlib import Path
p = Path(os.environ['FAKE_STATE'])
s = json.loads(p.read_text())
a = sys.argv[1:]
def save(): p.write_text(json.dumps(s))
def identity(name): return hashlib.sha256(name.encode()).hexdigest()
if a[:2] == ['network', 'create']:
    name = a[-1]; token = next(x.split('=', 1)[1] for x in a if x.startswith('io.hodei.console.run='))
    i = identity(name); s['networks'][i] = {'name': name, 'token': token}; save(); print(name)
elif a[:2] == ['network', 'inspect']:
    key = a[-1]; found = next(((i, x) for i, x in s['networks'].items() if key in (i, x['name'])), None)
    if not found: sys.exit(1)
    i, x = found
    if os.environ.get('FAKE_NETWORK_INSPECT_FAIL') == '1' and key == x['name']: sys.exit(1)
    print(i, x['token'])
elif a[:2] == ['network', 'rm']:
    s['removed'].append(a[-1]); s['networks'].pop(a[-1]); save()
elif a[0] == 'run':
    name = a[a.index('--name') + 1]; token = a[a.index('--label') + 1].split('=', 1)[1]
    if os.environ.get('FAKE_FAIL_ALPHA') == '1' and '-alpha-' in name: sys.exit(1)
    i = identity(name); s['containers'][i] = {'name': name, 'token': token}; save()
    if os.environ.get('FAKE_LOST_ALPHA') == '1' and '-alpha-' in name: sys.exit(1)
    print(i)
elif a[:2] == ['container', 'inspect']:
    i = a[-1]; x = s['containers'].get(i)
    if not x: sys.exit(1)
    token = 'foreign' if os.environ.get('FAKE_TAMPER') == '1' and '-alpha-' in x['name'] else x['token']
    print(i, token)
elif a[0] == 'rm':
    s['removed'].append(a[-1]); s['containers'].pop(a[-1]); save()
else: sys.exit('unexpected podman command: ' + repr(a))
'''
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_bin = root / 'bin'
            fake_bin.mkdir()
            podman = fake_bin / 'podman'
            podman.write_text(runner, encoding='utf-8')
            podman.chmod(0o755)
            state = root / 'state.json'
            foreign_id = 'f' * 64
            state.write_text(json.dumps({'containers': {foreign_id: {'name': 'hodei-console-zero', 'token': 'foreign'}}, 'networks': {}, 'removed': []}), encoding='utf-8')
            script = ("set -euo pipefail\n" + helpers +
                      '\nWORK="$PWD"; lab="$PWD/lab"; mkdir -p "$lab"; DGRAPH_IMAGE=fake; alpha_port=1; grpc_port=2\n' +
                      start + '\n')
            env = dict(os.environ, PATH=f'{fake_bin}:{os.environ["PATH"]}', FAKE_STATE=str(state))
            subprocess.run(['bash', '-c', script], cwd=root, env=env, check=True, capture_output=True, text=True)
            first = json.loads(state.read_text())
            self.assertEqual(list(first['containers']), [foreign_id])
            self.assertEqual(len(first['removed']), 3)
            self.assertNotIn(foreign_id, first['removed'])
            env['FAKE_FAIL_ALPHA'] = '1'
            failed = subprocess.run(['bash', '-c', script], cwd=root, env=env, capture_output=True, text=True)
            self.assertNotEqual(failed.returncode, 0)
            after_failure = json.loads(state.read_text())
            self.assertEqual(list(after_failure['containers']), [foreign_id])
            self.assertEqual(len(after_failure['removed']), 4)
            self.assertIn('POSSIBLE_ORPHAN kind=alpha', failed.stderr)
            del env['FAKE_FAIL_ALPHA']
            env['FAKE_TAMPER'] = '1'
            result = subprocess.run(['bash', '-c', script], cwd=root, env=env, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            second = json.loads(state.read_text())
            self.assertIn('cleanup refused', result.stderr)
            self.assertIn(foreign_id, second['containers'])
            self.assertEqual(len(second['containers']), 2)
            self.assertNotIn(foreign_id, second['removed'])
            self.assertEqual(len(set(second['removed'])), len(second['removed']))
            del env['FAKE_TAMPER']
            for variable, kind, collection in (
                ('FAKE_NETWORK_INSPECT_FAIL', 'network', 'networks'),
                ('FAKE_LOST_ALPHA', 'alpha', 'containers'),
            ):
                before = json.loads(state.read_text())
                env[variable] = '1'
                failure = subprocess.run(['bash', '-c', script], cwd=root, env=env, capture_output=True, text=True)
                del env[variable]
                self.assertNotEqual(failure.returncode, 0)
                self.assertIn(f'POSSIBLE_ORPHAN kind={kind}', failure.stderr)
                after = json.loads(state.read_text())
                self.assertGreater(len(after[collection]), len(before[collection]))
                self.assertNotIn(foreign_id, after['removed'])
                self.assertIn(f'kind={kind}', (root / 'uncertain-resources.log').read_text())

    def test_pipeline_archives_published_raw_report_without_losing_failed_copies(self):
        pipeline = (SCRIPT_PATH.parent.parent / "pipeline.kts").read_text(encoding="utf-8")
        commands = []
        for match in re.finditer(r'sh\(\s*((?:"(?:[^"\\]|\\.)*"\s*\+?\s*)+)\)', pipeline):
            parts = re.findall(r'"((?:[^"\\]|\\.)*)"', match.group(1))
            command = "".join(part.replace(r'\$', '$').replace(r'\"', '"') for part in parts)
            if 'cp -f "$HODEI_UAT_ROOT/raw-conformity.md"' in command:
                commands.append(command)
        self.assertEqual(len(commands), 1)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for run in ('first', 'second'):
                run_root = root / 'target/uat/runs' / run
                run_root.mkdir(parents=True)
                report = run_root / 'raw-conformity.md'
                report.write_text(run, encoding='utf-8')
                (root / 'target/uat-archive' / run).mkdir(parents=True)
                env = dict(os.environ, HODEI_UAT_RUN_ID=run, HODEI_UAT_ROOT=str(run_root))
                subprocess.run(['bash', '-c', commands[0]], cwd=root, env=env, check=True)
                archived = root / 'target/uat-archive' / run / 'published/raw-conformity.md'
                self.assertEqual(archived.read_text(encoding='utf-8'), run)
                self.assertEqual(report.read_text(encoding='utf-8'), run)
            fake_bin = root / 'bin'
            fake_bin.mkdir()
            cp = fake_bin / 'cp'
            cp.write_text('#!/bin/sh\nexit 1\n', encoding='utf-8')
            cp.chmod(0o755)
            run_root = root / 'target/uat/runs/failure'
            run_root.mkdir(parents=True)
            (root / 'target/uat-archive/failure').mkdir(parents=True)
            report = run_root / 'raw-conformity.md'
            report.write_text('preserved', encoding='utf-8')
            env = dict(os.environ, HODEI_UAT_RUN_ID='failure', HODEI_UAT_ROOT=str(run_root), PATH=f'{fake_bin}:{os.environ["PATH"]}')
            result = subprocess.run(['bash', '-c', commands[0]], cwd=root, env=env)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(report.read_text(encoding='utf-8'), 'preserved')
            self.assertFalse(any('$HODEI_UAT_RUN_ID' in str(path) for path in root.rglob('*')))

    def test_two_commit_fixture_and_html_reproducibility(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            reports_dir = root / "target" / "reports"
            inputs_dir = reports_dir / "inputs"
            logs_dir = inputs_dir / "logs"
            logs_dir.mkdir(parents=True)

            (logs_dir / "test_hodei-api.log").write_text(
                "test result: ok. 14 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out\n",
                encoding="utf-8",
            )
            (logs_dir / "test_hodei-core.log").write_text(
                "test result: FAILED. 9 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
                "thread 'authz::rejects_empty' panicked at src/lib.rs:42\n",
                encoding="utf-8",
            )

            report_1 = inputs_dir / "report1.json"
            report_1.write_text(
                json.dumps(
                    {
                        "schema": "hodei.test-affected/v1",
                        "mode": "run",
                        "result": "PASS",
                        "duration_ms": 1500,
                        "limits": "bounded",
                        "repository": {
                            "root": "/home/alice/secret-workspace",
                            "commit": "1111111aaaaaaa",
                            "branch": "feat/one",
                            "base": {"commit": "0000000"},
                        },
                        "affected_crates": [{"name": "hodei-api"}],
                        "gates": [
                            {"gate": "fmt:hodei-api", "kind": "fmt", "status": "PASS", "duration_ms": 200, "exit_code": 0},
                            {"gate": "clippy:hodei-api", "kind": "clippy", "status": "PASS", "duration_ms": 500, "exit_code": 0},
                            {"gate": "test:hodei-api", "kind": "test", "status": "PASS", "duration_ms": 800, "exit_code": 0},
                        ],
                    }
                ),
                encoding="utf-8",
            )

            report_2 = inputs_dir / "report2.json"
            report_2.write_text(
                json.dumps(
                    {
                        "schema": "hodei.test-affected/v1",
                        "mode": "run",
                        "result": "FAIL",
                        "duration_ms": 1200,
                        "limits": "none",
                        "repository": {
                            "root": "/home/alice/secret-workspace",
                            "commit": "2222222bbbbbbb",
                            "branch": "feat/two",
                            "base": {"commit": "1111111"},
                        },
                        "affected_crates": [{"name": "hodei-api"}],
                        "gates": [
                            {"gate": "fmt:hodei-api", "kind": "fmt", "status": "PASS", "duration_ms": 150, "exit_code": 0},
                            {"gate": "clippy:hodei-api", "kind": "clippy", "status": "PASS", "duration_ms": 450, "exit_code": 0},
                            {
                                "gate": "test:hodei-core",
                                "kind": "test",
                                "status": "FAIL",
                                "duration_ms": 600,
                                "exit_code": 101,
                                "note": "failed on /home/alice/repo",
                            },
                        ],
                    }
                ),
                encoding="utf-8",
            )

            for rpt, ts in ((report_1, "2026-11-24T10:00:00Z"), (report_2, "2026-11-24T10:05:00Z")):
                proc = subprocess.run(
                    [
                        sys.executable,
                        str(SCRIPT_PATH),
                        "record",
                        "--source-type",
                        "test-affected",
                        "--input",
                        str(rpt),
                        "--logs-dir",
                        str(logs_dir),
                        "--out-dir",
                        str(reports_dir),
                        "--recorded-at",
                        ts,
                        "--render",
                    ],
                    capture_output=True,
                    text=True,
                    check=True,
                )
                self.assertIn("recorded:", proc.stdout)

            run_files = sorted((reports_dir / "runs").glob("*.json"))
            self.assertEqual(len(run_files), 2)
            for rf in run_files:
                self.assertEqual(tch.validate_run(json.loads(rf.read_text(encoding="utf-8"))), [])

            run1 = json.loads(run_files[0].read_text(encoding="utf-8"))
            run2 = json.loads(run_files[1].read_text(encoding="utf-8"))

            self.assertEqual(run1["commit"]["short"], "1111111")
            self.assertEqual(run2["commit"]["short"], "2222222")
            self.assertEqual(run1["selected_suite"], "test-affected (hodei-api)")
            # Tests and gates are counted apart and never mixed in one counter.
            self.assertEqual(run1["counts_unit"], "tests")
            self.assertEqual(run1["test_counts"], {"PASSED": 14, "FAILED": 0, "NOT_RUN": 2})
            self.assertEqual(run1["gate_counts"], {"PASSED": 3, "FAILED": 0, "NOT_RUN": 0})
            self.assertEqual(run2["test_counts"], {"PASSED": 9, "FAILED": 1, "NOT_RUN": 0})
            self.assertEqual(run2["gate_counts"], {"PASSED": 2, "FAILED": 1, "NOT_RUN": 0})
            self.assertEqual(len(run2["failures"]), 1)
            self.assertEqual(run2["failures"][0]["stage"], "test:hodei-core")
            self.assertIn("initial_resources", run1)

            html_first = (reports_dir / "index.html").read_text(encoding="utf-8")
            subprocess.run(
                [sys.executable, str(SCRIPT_PATH), "render", "--out-dir", str(reports_dir)],
                check=True,
                capture_output=True,
                text=True,
            )
            html_second = (reports_dir / "index.html").read_text(encoding="utf-8")
            self.assertEqual(html_first, html_second)

            self.assertIn("1111111", html_first)
            self.assertIn("2222222", html_first)
            self.assertIn("test-affected (hodei-api)", html_first)
            self.assertIn("PASSED", html_first)
            self.assertIn("FAILED", html_first)
            self.assertIn("NOT_RUN", html_first)
            self.assertIn("NO_COMPARABLE_BASELINE", html_first)
            # bounded -> none: the same suite is NOT a baseline for the second run.
            self.assertEqual(run1["initial_resources"]["limits"], "bounded")
            self.assertEqual(run2["initial_resources"]["limits"], "none")
            self.assertEqual(tch.compute_trends([run1, run2])[1]["baseline_comparison"]["reason"], "LIMITS_MISMATCH")

    def test_unknown_cpu_rss_and_no_inferred_savings_without_comparable_baseline(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rpt_a = root / "a.json"
            rpt_b = root / "b.json"

            rpt_a.write_text(
                json.dumps(
                    {
                        "schema": "hodei.test-affected/v1",
                        "mode": "run",
                        "duration_ms": 1000,
                        "repository": {"commit": "aaaa111", "branch": "main", "base": {"commit": "0000"}},
                        "affected_crates": [{"name": "crate-a"}],
                        "gates": [{"gate": "test:crate-a", "kind": "test", "status": "PASS", "duration_ms": 1000, "exit_code": 0}],
                    }
                ),
                encoding="utf-8",
            )
            rpt_b.write_text(
                json.dumps(
                    {
                        "schema": "hodei.test-affected/v1",
                        "mode": "run",
                        "duration_ms": 500,
                        "repository": {"commit": "bbbb222", "branch": "feat", "base": {"commit": "aaaa111"}},
                        "affected_crates": [{"name": "crate-b"}],
                        "gates": [{"gate": "test:crate-b", "kind": "test", "status": "PASS", "duration_ms": 500, "exit_code": 0}],
                    }
                ),
                encoding="utf-8",
            )

            run_a = tch.build_run_from_test_affected(
                rpt_a,
                recorded_at="2026-11-24T11:00:00Z",
                initial_resources=tch.collect_initial_resources(host_override={}),
            )
            run_b = tch.build_run_from_test_affected(
                rpt_b,
                recorded_at="2026-11-24T11:05:00Z",
                initial_resources=tch.collect_initial_resources(host_override={}),
            )

            for key in ("cpu_user_ms", "cpu_sys_ms", "cpu_pct", "max_rss_kib"):
                self.assertEqual(run_a["phases"][0][key], "UNKNOWN")
            self.assertEqual(run_a["initial_resources"]["cpu_cores"], "UNKNOWN")
            self.assertEqual(run_a["initial_resources"]["mem_total_kib"], "UNKNOWN")

            trends = tch.compute_trends([run_a, run_b])
            self.assertEqual(trends[0]["baseline_comparison"]["status"], "NO_COMPARABLE_BASELINE")
            self.assertIsNone(trends[0]["baseline_comparison"]["savings_pct"])
            self.assertEqual(trends[1]["baseline_comparison"]["status"], "NO_COMPARABLE_BASELINE")
            self.assertIsNone(trends[1]["baseline_comparison"]["savings_pct"])

    def test_perf_lab_seeding_never_counted_as_throughput(self):
        with tempfile.TemporaryDirectory() as tmp:
            perf_path = Path(tmp) / "perf-lab-smoke.json"
            perf_path.write_text(
                json.dumps(
                    {
                        "meta": {
                            "profile": "smoke",
                            "commit": "cccc333",
                            "started_at": "2026-11-24T12:00:00Z",
                            "replicas_requested": 2,
                            "replicas_completed": 1,
                        },
                        "host_state": {"nproc": None, "mem_total": None},
                        "replicas": [
                            {
                                "replica": 1,
                                "seeds": {"mode": "fresh", "catalog_assets": 1000, "catalog_bulk_seconds": 12.5, "evidence": 500, "evidence_seconds": 2.5},
                            }
                        ],
                        "aggregate": {
                            "lookup": {"throughput_rps_median": 420.5, "duration_ms": 3000}
                        },
                        "replica_failures": [{"replica": 2, "error": "timeout"}],
                        "skips_declared": [{"id": "skip-1", "motive": "declared"}],
                    }
                ),
                encoding="utf-8",
            )

            run = tch.build_run_from_perf_lab(perf_path)
            self.assertEqual(run["seeding"]["duration_ms"], 15000)
            self.assertFalse(run["seeding"]["counted_as_throughput"])
            self.assertTrue(run["throughput"]["excludes_seeding"])
            self.assertEqual(run["throughput"]["workloads_rps"], {"lookup": 420.5})
            self.assertEqual(run["initial_resources"]["cpu_cores"], "UNKNOWN")
            self.assertEqual(run["initial_resources"]["mem_total_kib"], "UNKNOWN")
            self.assertEqual(run["test_counts"], {"PASSED": 1, "FAILED": 1, "NOT_RUN": 2})
            self.assertEqual(run["counts_unit"], "replicas")
            # Seeding is out of the comparable total: only the workload counts.
            self.assertEqual(run["total_duration_ms"], 3000)
            self.assertEqual(tch.validate_run(run), [])

    def test_offline_html_and_pii_secret_redaction(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            reports_dir = root / "target" / "reports"
            runs_dir = reports_dir / "runs"
            runs_dir.mkdir(parents=True)

            leaked_report = root / "leaked.json"
            leaked_report.write_text(
                json.dumps(
                    {
                        "schema": "hodei.test-affected/v1",
                        "mode": "run",
                        "duration_ms": 250,
                        "limits": "bounded",
                        "root": "/home/rubentxu/private",
                        "user": "rubentxu",
                        "hostname": "dev-laptop.local",
                        "repository": {
                            "root": "/home/rubentxu/private",
                            "commit": "dddd444",
                            "branch": "feat/sec",
                            "base": {"commit": "cccc333"},
                        },
                        "affected_crates": [{"name": "hodei-auth"}],
                        "gates": [
                            {
                                "gate": "test:hodei-auth",
                                "kind": "test",
                                "status": "FAIL",
                                "duration_ms": 250,
                                "exit_code": 1,
                                "note": (
                                    "contact alice@example.com at /home/alice/work "
                                    "with Bearer eyJhbGciOiJIUzI1NiJ9.secret "
                                    "ghp_1234567890abcdefghij123456 "
                                    "AWS_SECRET_ACCESS_KEY=topsecret123"
                                ),
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )

            run = tch.build_run_from_test_affected(leaked_report, recorded_at="2026-11-24T12:10:00Z")
            self.assertEqual(tch.validate_run(run), [])
            run_file = runs_dir / f"{run['run_id']}.json"
            run_file.write_text(json.dumps(run, indent=2) + "\n", encoding="utf-8")

            html_path = tch.render_html([run], reports_dir / "index.html")
            html_text = html_path.read_text(encoding="utf-8")
            run_text = run_file.read_text(encoding="utf-8")

            for secret in (
                "alice@example.com",
                "/home/alice",
                "/home/rubentxu",
                "eyJhbGciOiJIUzI1NiJ9.secret",
                "ghp_1234567890abcdefghij123456",
                "topsecret123",
                "dev-laptop.local",
            ):
                self.assertNotIn(secret, run_text)
                self.assertNotIn(secret, html_text)

            self.assertIsNone(re.search(r"https?://", html_text))


def _run(duration_ms, limits="bounded", cores=8, mem=16000000, suite="suite-x", unit="tests", at="2026-11-24T10:00:00Z"):
    """A minimal valid run with chosen limits and resources."""
    phase = tch._make_phase("execution", "gate", duration_ms, "PASSED")
    return {
        "schema": tch.SCHEMA,
        "run_id": at + suite + str(duration_ms),
        "recorded_at": at,
        "mode": "run",
        "commit": {"sha": "abc1234", "short": "abc1234", "branch": "b", "base_commit": ""},
        "selected_suite": suite,
        "phases": [phase],
        "total_duration_ms": duration_ms,
        "counts_unit": unit,
        "test_counts": {"PASSED": 3, "FAILED": 0, "NOT_RUN": 0},
        "initial_resources": {"cpu_cores": cores, "mem_total_kib": mem, "limits": limits},
        "failures": [],
    }


class ComparabilityTests(unittest.TestCase):
    def test_same_limits_and_resources_are_comparable_with_numeric_delta(self):
        old = _run(1000, at="2026-11-24T10:00:00Z")
        new = _run(750, at="2026-11-24T10:05:00Z")
        comparison = tch.compute_trends([old, new])[1]["baseline_comparison"]
        self.assertEqual(comparison["status"], "COMPARABLE")
        self.assertEqual(comparison["delta_ms"], -250)
        self.assertEqual(comparison["savings_pct"], 25.0)

    def test_bounded_against_none_is_not_comparable(self):
        old = _run(1000, limits="bounded", at="2026-11-24T10:00:00Z")
        new = _run(400, limits="none (--no-bounded)", at="2026-11-24T10:05:00Z")
        comparison = tch.compute_trends([old, new])[1]["baseline_comparison"]
        self.assertEqual(comparison["status"], "NO_COMPARABLE_BASELINE")
        self.assertEqual(comparison["reason"], "LIMITS_MISMATCH")
        self.assertIsNone(comparison["savings_pct"])

    def test_different_resources_or_unknown_are_not_comparable(self):
        old = _run(1000, cores=8, at="2026-11-24T10:00:00Z")
        for other in (_run(500, cores=4, at="2026-11-24T10:05:00Z"), _run(500, mem="UNKNOWN", at="2026-11-24T10:05:00Z")):
            comparison = tch.compute_trends([old, other])[1]["baseline_comparison"]
            self.assertEqual(comparison["status"], "NO_COMPARABLE_BASELINE")
            self.assertEqual(comparison["reason"], "RESOURCES_MISMATCH")

    def test_different_counts_unit_is_not_comparable(self):
        old = _run(1000, unit="tests", at="2026-11-24T10:00:00Z")
        new = _run(500, unit="stages", at="2026-11-24T10:05:00Z")
        comparison = tch.compute_trends([old, new])[1]["baseline_comparison"]
        self.assertEqual(comparison["reason"], "COUNTS_UNIT_MISMATCH")


class PerfLabSeedingTests(unittest.TestCase):
    def test_reused_seed_mount_is_outside_the_comparable_total(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "perf-lab-lab.json"
            path.write_text(
                json.dumps(
                    {
                        "meta": {"profile": "lab", "commit": "eeee555", "started_at": "2026-11-24T13:00:00Z",
                                 "replicas_requested": 1, "replicas_completed": 1},
                        "host_state": {},
                        "replicas": [{"replica": 1, "seeds": {"mode": "reused", "mount_seconds": 4.0}}],
                        "aggregate": {"lookup": {"throughput_rps_median": 100.0, "duration_ms": 2000}},
                        "replica_failures": [],
                        "skips_declared": [],
                    }
                ),
                encoding="utf-8",
            )
            run = tch.build_run_from_perf_lab(path)
            self.assertEqual(run["seeding"]["mode"], "reused")
            self.assertEqual(run["seeding"]["duration_ms"], 4000)
            self.assertFalse(run["seeding"]["counted_in_total"])
            self.assertEqual(run["total_duration_ms"], 2000)
            seeding_phase = next(p for p in run["phases"] if p["stage"] == "seeding")
            self.assertFalse(seeding_phase["counted_in_total"])
            self.assertEqual(tch.validate_run(run), [])

    def test_a_total_that_includes_seeding_is_invalid(self):
        run = _run(1000)
        run["phases"].append(tch._make_phase("setup", "seeding", 5000, "PASSED", counted_in_total=False))
        run["total_duration_ms"] = 6000
        self.assertTrue(any("total_duration_ms" in e for e in tch.validate_run(run)))


class ConfinementTests(unittest.TestCase):
    def _record(self, args, cwd):
        return subprocess.run([sys.executable, str(SCRIPT_PATH), *args], capture_output=True, text=True, cwd=cwd)

    def test_input_outside_target_reports_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            reports = root / "target" / "reports"
            reports.mkdir(parents=True)
            outside = root / "elsewhere.json"
            outside.write_text("{}", encoding="utf-8")
            proc = self._record(
                ["record", "--source-type", "test-affected", "--input", str(outside), "--out-dir", str(reports)], root
            )
            self.assertEqual(proc.returncode, 2)
            self.assertIn("must be inside target/reports", proc.stderr)
            self.assertEqual(list((reports / "runs").glob("*.json")) if (reports / "runs").exists() else [], [])

    def test_runs_dir_outside_and_symlink_escape_are_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            reports = root / "target" / "reports"
            reports.mkdir(parents=True)
            outside = root / "other-runs"
            outside.mkdir()
            proc = self._record(["render", "--out-dir", str(reports), "--runs-dir", str(outside)], root)
            self.assertEqual(proc.returncode, 2)
            self.assertIn("--runs-dir must be inside target/reports", proc.stderr)

            (reports / "runs").mkdir()
            (outside / "x.json").write_text(json.dumps(_run(10)), encoding="utf-8")
            (reports / "runs" / "link.json").symlink_to(outside / "x.json")
            proc = self._record(["render", "--out-dir", str(reports)], root)
            self.assertEqual(proc.returncode, 2)
            self.assertIn("run file must be inside target/reports", proc.stderr)

    def test_out_dir_must_be_a_target_reports_directory(self):
        with tempfile.TemporaryDirectory() as tmp:
            proc = self._record(["render", "--out-dir", tmp], Path(tmp))
            self.assertEqual(proc.returncode, 2)
            self.assertIn("target/reports", proc.stderr)

    def test_input_inside_target_reports_is_accepted(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            reports = root / "target" / "reports"
            (reports / "inputs").mkdir(parents=True)
            report = reports / "inputs" / "r.json"
            report.write_text(
                json.dumps({"mode": "run", "repository": {"commit": "f" * 7}, "gates": []}), encoding="utf-8"
            )
            proc = self._record(
                ["record", "--source-type", "test-affected", "--input", str(report), "--out-dir", str(reports)], root
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)


class PipelineStageTests(unittest.TestCase):
    def _cli(self, args, root):
        return subprocess.run(
            [sys.executable, str(SCRIPT_PATH), *args], capture_output=True, text=True, cwd=root
        )

    def test_duration_is_wall_time_since_the_start_stamp_and_status_is_real(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            reports = root / "target" / "reports"
            reports.mkdir(parents=True)
            self.assertEqual(self._cli(["pipeline-start", "--out-dir", str(reports), "--now-ms", "1000000"], root).returncode, 0)
            proc = self._cli(
                ["record", "--source-type", "pipeline", "--status", "auto", "--out-dir", str(reports),
                 "--started-at-file", str(reports / ".pipeline-start.json"), "--now-ms", "1042500",
                 "--recorded-at", "2026-11-24T14:00:00Z"],
                root,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            run = json.loads(next((reports / "runs").glob("*.json")).read_text(encoding="utf-8"))
            self.assertEqual(run["total_duration_ms"], 42500)
            self.assertTrue(run["phases"][0]["duration_measured"])
            self.assertEqual(run["phases"][0]["status"], "PASSED")
            self.assertEqual(run["counts_unit"], "stages")
            self.assertFalse((reports / ".pipeline-start.json").exists())

    def test_a_run_that_never_finished_is_recorded_as_failed_by_the_next_start(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            reports = root / "target" / "reports"
            reports.mkdir(parents=True)
            self._cli(["pipeline-start", "--out-dir", str(reports), "--now-ms", "1000000"], root)
            # The first run died: no record. The second start finds the stale stamp.
            proc = self._cli(["pipeline-start", "--out-dir", str(reports), "--now-ms", "2000000"], root)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            runs = [json.loads(f.read_text(encoding="utf-8")) for f in (reports / "runs").glob("*.json")]
            self.assertEqual(len(runs), 1)
            self.assertEqual(runs[0]["phases"][0]["status"], "FAILED")
            self.assertEqual(runs[0]["test_counts"]["FAILED"], 1)
            self.assertEqual(len(runs[0]["failures"]), 1)
            self.assertFalse(runs[0]["phases"][0]["duration_measured"])
            # An unmeasured duration is never a baseline.
            self.assertEqual(tch.compute_trends(runs)[0]["baseline_comparison"]["reason"], "NOT_EXECUTED")

    def test_without_a_stamp_the_stage_is_not_reported_as_passed(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            reports = root / "target" / "reports"
            reports.mkdir(parents=True)
            self._cli(["record", "--source-type", "pipeline", "--status", "auto", "--out-dir", str(reports)], root)
            run = json.loads(next((reports / "runs").glob("*.json")).read_text(encoding="utf-8"))
            self.assertEqual(run["phases"][0]["status"], "NOT_RUN")
            self.assertFalse(run["phases"][0]["duration_measured"])

    def test_pipeline_kts_reads_real_status_and_duration(self):
        text = (Path(__file__).resolve().parent.parent / "pipeline.kts").read_text(encoding="utf-8")
        report_stage = text[text.index('stage("report (test cost history)")'):]
        self.assertIn('stage("start (test cost history)")', text)
        self.assertIn("pipeline-start", text)
        self.assertIn("--started-at-file", report_stage)
        self.assertIn("--status auto", report_stage)
        self.assertNotIn("--status PASSED", report_stage)
        self.assertNotIn("--duration-ms", report_stage)


def _make_repo(root, recorder_ok=True, cargo_script=""):
    """A throwaway git repo with the real shell script and recorder, a fake cargo and a stub planner."""
    scripts = root / "scripts"
    scripts.mkdir()
    real_dir = Path(__file__).resolve().parent
    for name in ("test-affected.sh", "test-affected.py"):
        (scripts / name).write_text((real_dir / name).read_text(encoding="utf-8"), encoding="utf-8")
    (scripts / "real-planner.py").write_text((real_dir / "test-affected.py").read_text(encoding="utf-8"), encoding="utf-8")
    # The stub planner invents one package gate and delegates `report` to the real planner.
    (scripts / "test-affected.py").write_text(
        "import json, runpy, sys\n"
        "cmd = sys.argv[1]\n"
        "if cmd == 'plan':\n"
        "    a = sys.argv\n"
        "    out, tsv = a[a.index('--out') + 1], a[a.index('--tsv') + 1]\n"
        "    gate = {'gate': 'test:foo', 'kind': 'test', 'package': 'foo', 'command': 'cargo test -p foo', 'reason': 'r'}\n"
        "    json.dump({'schema': 's', 'repository': {'commit': 'c' * 40, 'branch': 'main', 'base': {'commit': 'b'}},\n"
        "               'causes': [], 'affected_crates': [{'name': 'foo'}], 'gates': [gate]}, open(out, 'w'))\n"
        "    open(tsv, 'w').write('test:foo\\ttest\\tfoo\\tcargo test -p foo\\tr\\n')\n"
        "elif cmd == 'explain':\n"
        "    pass\n"
        "else:\n"
        f"    sys.argv = ['x'] + sys.argv[1:]\n"
        f"    runpy.run_path(r'{scripts / 'real-planner.py'}', run_name='__main__')\n",
        encoding="utf-8",
    )
    if recorder_ok:
        (scripts / "test-cost-history.py").write_text((real_dir / "test-cost-history.py").read_text(encoding="utf-8"), encoding="utf-8")
    else:
        (scripts / "test-cost-history.py").write_text("import sys\nsys.exit(1)\n", encoding="utf-8")
    bin_dir = root / "bin"
    bin_dir.mkdir()
    cargo = bin_dir / "cargo"
    cargo.write_text("#!/usr/bin/env bash\n" + cargo_script, encoding="utf-8")
    cargo.chmod(0o755)
    # Plumbing with an empty global config: the throwaway repo only needs a base
    # commit, and the machine-wide commit policy must not judge it.
    genv = {**os.environ, "GIT_CONFIG_GLOBAL": os.devnull}
    git = ["git", "-C", str(root), "-c", "user.email=t@example.test", "-c", "user.name=t"]
    subprocess.run(["git", "init", "-q", "-b", "main", str(root)], check=True, env=genv)
    tree = subprocess.run([*git, "write-tree"], capture_output=True, text=True, check=True, env=genv).stdout.strip()
    commit = subprocess.run(
        [*git, "commit-tree", tree, "-m", "init"], capture_output=True, text=True, check=True, env=genv
    ).stdout.strip()
    subprocess.run([*git, "update-ref", "refs/heads/main", commit], check=True, env=genv)
    return bin_dir


def _run_script(root, bin_dir):
    env = {**os.environ, "PATH": f"{bin_dir}:{os.environ['PATH']}", "GIT_CONFIG_GLOBAL": os.devnull}
    return subprocess.run(
        ["bash", str(root / "scripts" / "test-affected.sh"), "--no-bounded", "--no-clippy", "main"],
        capture_output=True, text=True, cwd=root, env=env,
    )


FAKE_CARGO_OK = """\
case "$1 $*" in
  metadata*) echo '{"packages": [], "workspace_members": []}' ;;
  *--no-run*) sleep 0.2 ;;
  "check "*) sleep 0.1 ;;
  *) python3 -c "x = bytearray(40 * 1024 * 1024); import time; time.sleep(0.3)"
     echo 'test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out' ;;
esac
"""


class RealScriptTests(unittest.TestCase):
    def test_compile_link_and_execution_are_measured_apart_with_cpu_and_rss(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir = _make_repo(root, cargo_script=FAKE_CARGO_OK)
            proc = _run_script(root, bin_dir)
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            report = json.loads(sorted((root / "target" / "test-affected").glob("run.*/report.json"))[0].read_text(encoding="utf-8"))
            phases = {p["phase"]: p for p in report["gates"][0]["phases"]}
            self.assertEqual(set(phases), {"compile", "link", "execution"})
            self.assertGreaterEqual(phases["link"]["duration_ms"], 150)
            self.assertGreaterEqual(phases["execution"]["duration_ms"], 250)
            self.assertLess(phases["compile"]["duration_ms"], phases["link"]["duration_ms"] + 400)
            has_time = os.access("/usr/bin/time", os.X_OK)
            if has_time:
                self.assertIsInstance(phases["execution"]["max_rss_kib"], int)
                self.assertGreater(phases["execution"]["max_rss_kib"], 0)
                self.assertIsInstance(phases["execution"]["cpu_user_ms"], int)
            else:
                self.assertEqual(phases["execution"]["max_rss_kib"], "UNKNOWN")
            # The history run holds the same three phases and the real test counts.
            run = json.loads(next((root / "target" / "reports" / "runs").glob("*.json")).read_text(encoding="utf-8"))
            self.assertEqual([p["name"] for p in run["phases"]], ["compile", "link", "execution"])
            # HSP-398 F14: the fixture log now declares only EXECUTED
            # guarantees (0 ignored) — an ignored count without a
            # toolchain declaration is no longer an accreditable PASS.
            self.assertEqual(run["test_counts"], {"PASSED": 3, "FAILED": 0, "NOT_RUN": 0})
            self.assertEqual(run["gate_counts"]["PASSED"], 1)
            self.assertEqual(run["total_duration_ms"], sum(p["duration_ms"] for p in run["phases"]))

    def test_a_failing_compile_leaves_link_and_execution_not_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir = _make_repo(root, cargo_script='case "$1" in check) echo "error: boom"; exit 101 ;; esac\n')
            proc = _run_script(root, bin_dir)
            self.assertEqual(proc.returncode, 1)
            report = json.loads(sorted((root / "target" / "test-affected").glob("run.*/report.json"))[0].read_text(encoding="utf-8"))
            statuses = {p["phase"]: p["status"] for p in report["gates"][0]["phases"]}
            self.assertEqual(statuses, {"compile": "FAIL", "link": "NOT_RUN", "execution": "NOT_RUN"})

    def test_bare_exit77_is_blocked_and_declared_exit77_is_not_run(self):
        # Real selective executor, legacy cargo branch (HSP-505): an
        # executed bare 77 is BLOCKED, a declared 77 is NOT_RUN, exactly
        # like the full-mode classifier. Neither accredits delivery.
        cases = [
            ("bare", "", "BLOCKED"),
            ("declared", "echo 'NOT_RUN: podman missing'\n", "NOT_RUN"),
        ]
        for label, marker, expected in cases:
            with self.subTest(label=label), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                cargo_script = (
                    "if [ \"$1\" = metadata ]; then echo '{\"packages\": [], \"workspace_members\": []}'; exit 0; fi\n"
                    "case \"$*\" in *--no-run*) exit 0 ;; check*) exit 0 ;; esac\n"
                    + marker
                    + "exit 77\n"
                )
                bin_dir = _make_repo(root, cargo_script=cargo_script)
                proc = _run_script(root, bin_dir)
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                report = json.loads(sorted((root / "target" / "test-affected").glob("run.*/report.json"))[0].read_text(encoding="utf-8"))
                self.assertEqual(report["result"], expected)
                self.assertFalse(report["delivery_verdict"]["accredited"])
                gate = report["gates"][0]
                self.assertEqual(gate["status"], expected)
                phases = {p["phase"]: p["status"] for p in gate["phases"]}
                self.assertEqual(phases["execution"], expected)
                run = json.loads(next((root / "target" / "reports" / "runs").glob("*.json")).read_text(encoding="utf-8"))
                self.assertEqual(run["gate_counts"].get(expected), 1)
                by_stage = {p["stage"]: p["status"] for p in run["phases"] if p["name"] == "execution"}
                self.assertEqual(by_stage["test:foo"], expected)

    def test_a_failed_registration_warns_on_stderr_and_keeps_the_verdict(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir = _make_repo(root, recorder_ok=False, cargo_script=FAKE_CARGO_OK)
            proc = _run_script(root, bin_dir)
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertIn("aviso: no se pudo registrar el historico", proc.stderr)
            self.assertNotIn("aviso: no se pudo registrar", proc.stdout)

    def test_the_script_has_no_silent_swallow_of_the_registration(self):
        text = (Path(__file__).resolve().parent / "test-affected.sh").read_text(encoding="utf-8")
        start = text.index('# Register the run in the local cost history.')
        end = text.index('# Presupuesto agotado', start)
        registration = text[start:end]
        self.assertNotIn('|| true', registration)
        self.assertIn('aviso: no se pudo registrar el historico', registration)


class PhaseMetricsAndSkipAccountingTests(unittest.TestCase):
    def _cli(self, args, cwd):
        return subprocess.run(
            [sys.executable, str(SCRIPT_PATH), *args],
            capture_output=True,
            text=True,
            cwd=cwd,
        )

    def test_measure_separates_compile_and_execution_with_cpu_rss_and_skip_as_not_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            reports = root / "target" / "reports"
            reports.mkdir(parents=True)

            self.assertEqual(
                self._cli(
                    [
                        "pipeline-start", "--out-dir", str(reports), "--now-ms", "1000000",
                        "--limits", "bounded", "--effective-jobs", "2", "--cache-temperature", "warm",
                    ],
                    root,
                ).returncode,
                0,
            )

            # 1) Compile/build phase (build alias normalizes to compile)
            comp = self._cli(
                [
                    "measure",
                    "--out-dir",
                    str(reports),
                    "--stage",
                    "validate:compile-tests",
                    "--phase",
                    "build",
                    "--",
                    sys.executable,
                    "-c",
                    "x = bytearray(8 * 1024 * 1024); print('compiled')",
                ],
                root,
            )
            self.assertEqual(comp.returncode, 0, comp.stderr)

            # 2) Execution phase with real cargo test summary (including 2 ignored)
            exe = self._cli(
                [
                    "measure",
                    "--out-dir",
                    str(reports),
                    "--stage",
                    "fast (unit and contract)",
                    "--phase",
                    "execution",
                    "--",
                    sys.executable,
                    "-c",
                    "print('test result: ok. 7 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out')",
                ],
                root,
            )
            self.assertEqual(exe.returncode, 0, exe.stderr)

            # 3) Skipped Dgraph stage via status file (exits 0, MUST be NOT_RUN, never PASSED)
            skip_file = root / "dgraph-status.txt"
            skip_file.write_text("NOT_RUN: HODEI_GRAPH_IT_ENDPOINT is not set.\n", encoding="utf-8")
            skipped_by_file = self._cli(
                [
                    "measure",
                    "--out-dir",
                    str(reports),
                    "--stage",
                    "integration (dgraph):core",
                    "--phase",
                    "execution",
                    "--skip-status-file",
                    str(skip_file),
                    "--",
                    sys.executable,
                    "-c",
                    "print('test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out')",
                ],
                root,
            )
            self.assertEqual(skipped_by_file.returncode, 0, skipped_by_file.stderr)

            # 4) Ignored-only cargo test (0 passed, 3 ignored, exits 0 -> MUST be NOT_RUN)
            ignored_only = self._cli(
                [
                    "measure",
                    "--out-dir",
                    str(reports),
                    "--stage",
                    "ignored-only-suite",
                    "--phase",
                    "execution",
                    "--",
                    sys.executable,
                    "-c",
                    "print('test result: ok. 0 passed; 0 failed; 3 ignored; 0 measured; 0 filtered out')",
                ],
                root,
            )
            self.assertEqual(ignored_only.returncode, 0, ignored_only.stderr)

            # 5) Explicit exit 77 skip -> recorded as NOT_RUN
            exit_77 = self._cli(
                [
                    "measure",
                    "--out-dir",
                    str(reports),
                    "--stage",
                    "compose-smoke",
                    "--phase",
                    "execution",
                    "--",
                    sys.executable,
                    "-c",
                    "import sys; print('NOT_RUN: podman missing'); sys.exit(77)",
                ],
                root,
            )
            self.assertEqual(exit_77.returncode, 77)

            rec = self._cli(
                [
                    "record",
                    "--source-type",
                    "pipeline",
                    "--stage",
                    "pipeline",
                    "--phase",
                    "execution",
                    "--status",
                    "auto",
                    "--started-at-file",
                    str(reports / ".pipeline-start.json"),
                    "--phases-file",
                    str(reports / ".pipeline-phases.jsonl"),
                    "--suite",
                    "pipeline:full",
                    "--limits",
                    "bounded",
                    "--effective-jobs",
                    "2",
                    "--cache-temperature",
                    "warm",
                    "--out-dir",
                    str(reports),
                    "--now-ms",
                    "1005000",
                    "--recorded-at",
                    "2026-12-01T10:00:00Z",
                    "--render",
                ],
                root,
            )
            self.assertEqual(rec.returncode, 0, rec.stderr)

            # The exit-77 measure above finalizes its own failed run record
            # (HSP-495), so select this run deterministically by its stamp.
            run_candidates = [
                json.loads(p.read_text(encoding="utf-8"))
                for p in (reports / "runs").glob("*.json")
            ]
            run = next(r for r in run_candidates if r["recorded_at"] == "2026-12-01T10:00:00Z")
            self.assertEqual(tch.validate_run(run), [])

            by_stage = {p["stage"]: p for p in run["phases"]}
            self.assertEqual(by_stage["validate:compile-tests"]["name"], "compile")
            self.assertEqual(by_stage["validate:compile-tests"]["status"], "PASSED")
            self.assertEqual(by_stage["fast (unit and contract)"]["name"], "execution")
            self.assertEqual(by_stage["fast (unit and contract)"]["status"], "PASSED")
            self.assertEqual(by_stage["integration (dgraph):core"]["status"], "NOT_RUN")
            self.assertEqual(by_stage["ignored-only-suite"]["status"], "NOT_RUN")
            self.assertEqual(by_stage["compose-smoke"]["status"], "NOT_RUN")

            # Skips are counted as NOT_RUN, never silently folded into PASSED.
            self.assertEqual(run["test_counts"], {"PASSED": 2, "FAILED": 0, "NOT_RUN": 3})
            self.assertEqual(run["phase_summary"]["not_run_phases"], 3)
            self.assertIsInstance(by_stage["validate:compile-tests"]["max_rss_kib"], int)
            self.assertGreater(by_stage["validate:compile-tests"]["max_rss_kib"], 0)
            self.assertIsInstance(by_stage["validate:compile-tests"]["cpu_user_ms"], int)
            # The phases file stays as run evidence for the report stage to
            # archive; pipeline-start removes it at the next run start.
            self.assertTrue((reports / ".pipeline-phases.jsonl").exists())

            # Summary subcommand outputs p50/p95 and CPU/RSS per phase. Two
            # runs are archived here: the record above and the failed run
            # finalized by the exit-77 measure itself (HSP-495), which
            # carries the same phases up to that measure.
            summary_proc = self._cli(["summary", "--out-dir", str(reports)], root)
            self.assertEqual(summary_proc.returncode, 0, summary_proc.stderr)
            summary = json.loads(summary_proc.stdout)
            self.assertEqual(summary["runs"], 2)
            self.assertEqual(summary["phase_metrics"]["compile"]["samples"], 2)
            self.assertEqual(summary["phase_metrics"]["execution"]["samples"], 2)
            self.assertEqual(summary["phase_metrics"]["execution"]["not_run"], 6)
            self.assertIsNotNone(summary["phase_metrics"]["compile"]["p50_ms"])
            self.assertIsNotNone(summary["phase_metrics"]["compile"]["p95_ms"])

            html_text = (reports / "index.html").read_text(encoding="utf-8")
            self.assertIn("Phase Metrics (p50 / p95", html_text)
            self.assertIsNone(re.search(r"https?://", html_text))

    def test_p50_p95_percentiles_and_cpu_rss_aggregation_exclude_not_run(self):
        runs = []
        compile_durations = [100, 200, 300, 400, 1000]
        exec_durations = [50, 60, 70, 80, 500]
        for idx, (c_ms, e_ms) in enumerate(zip(compile_durations, exec_durations)):
            phases = [
                tch._make_phase("compile", "build", c_ms, "PASSED", cpu_user_ms=c_ms * 2, cpu_sys_ms=10, max_rss_kib=10000 + idx * 1000),
                tch._make_phase("execution", "fast", e_ms, "PASSED", cpu_user_ms=e_ms, cpu_sys_ms=5, max_rss_kib=5000 + idx * 500),
                tch._make_phase("execution", "dgraph", 0, "NOT_RUN"),
            ]
            runs.append(
                {
                    "schema": tch.SCHEMA,
                    "run_id": f"run-{idx}",
                    "recorded_at": f"2026-12-01T10:0{idx}:00Z",
                    "mode": "pipeline",
                    "commit": {"sha": f"abc000{idx}", "short": f"abc000{idx}", "branch": "main", "base_commit": ""},
                    "selected_suite": "pipeline:full",
                    "phases": phases,
                    "total_duration_ms": c_ms + e_ms,
                    "counts_unit": "stages",
                    "test_counts": {"PASSED": 2, "FAILED": 0, "NOT_RUN": 1},
                    "initial_resources": {"cpu_cores": 8, "mem_total_kib": 16000000, "limits": "bounded"},
                    "failures": [],
                }
            )

        metrics = tch.summarize_phases(runs)
        self.assertEqual(metrics["compile"]["samples"], 5)
        self.assertEqual(metrics["compile"]["not_run"], 0)
        self.assertEqual(metrics["compile"]["p50_ms"], 300.0)
        self.assertEqual(metrics["compile"]["p95_ms"], 880.0)
        self.assertEqual(metrics["compile"]["cpu_user_p50_ms"], 600.0)
        self.assertEqual(metrics["compile"]["max_rss_p50_kib"], 12000.0)
        self.assertEqual(metrics["compile"]["max_rss_max_kib"], 14000)

        self.assertEqual(metrics["execution"]["samples"], 5)
        self.assertEqual(metrics["execution"]["not_run"], 5)
        self.assertEqual(metrics["execution"]["p50_ms"], 70.0)
        self.assertEqual(metrics["execution"]["p95_ms"], 416.0)

    def test_test_affected_skip_only_log_is_downgraded_from_pass_to_not_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            logs = root / "logs"
            logs.mkdir()
            (logs / "test_dgraph-only.log").write_text(
                "NOT_RUN: HODEI_GRAPH_IT_ENDPOINT is not set.\n"
                "test result: ok. 0 passed; 0 failed; 4 ignored; 0 measured; 0 filtered out\n",
                encoding="utf-8",
            )
            rpt = root / "report.json"
            rpt.write_text(
                json.dumps(
                    {
                        "schema": "hodei.test-affected/v1",
                        "mode": "run",
                        "result": "PASS",
                        "duration_ms": 100,
                        "limits": "bounded",
                        "repository": {"commit": "1234567", "branch": "feat", "base": {"commit": "0000000"}},
                        "affected_crates": [{"name": "dgraph-only"}],
                        "gates": [
                            {
                                "gate": "test:dgraph-only",
                                "kind": "test",
                                "status": "PASS",
                                "duration_ms": 100,
                                "exit_code": 0,
                                "phases": [
                                    {"phase": "compile", "status": "PASS", "duration_ms": 40, "cpu_user_ms": 30, "cpu_sys_ms": 5, "max_rss_kib": 4096},
                                    {"phase": "execution", "status": "PASS", "duration_ms": 60, "cpu_user_ms": 10, "cpu_sys_ms": 2, "max_rss_kib": 2048},
                                ],
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )
            run = tch.build_run_from_test_affected(rpt, logs_dir=logs, recorded_at="2026-12-01T11:00:00Z")
            self.assertEqual(run["gate_counts"], {"PASSED": 0, "FAILED": 0, "NOT_RUN": 1})
            self.assertEqual(run["test_counts"]["PASSED"], 0)
            self.assertGreaterEqual(run["test_counts"]["NOT_RUN"], 4)
            exec_phase = next(p for p in run["phases"] if p["name"] == "execution")
            self.assertEqual(exec_phase["status"], "NOT_RUN")

    def test_test_affected_compile_plan_recorded_once_without_double_counting(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            logs = root / "logs"
            logs.mkdir()
            (logs / "test_crate-a.log").write_text(
                "test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
                encoding="utf-8",
            )
            (logs / "test_crate-b.log").write_text(
                "test result: ok. 7 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out\n",
                encoding="utf-8",
            )
            rpt = root / "report.json"
            rpt.write_text(
                json.dumps(
                    {
                        "schema": "hodei.test-affected/v1",
                        "mode": "run",
                        "result": "PASS",
                        "duration_ms": 900,
                        "wall_duration_ms": 650,
                        "limits": "none (--no-bounded)",
                        "repository": {"commit": "1234567", "branch": "feat", "base": {"commit": "0000000"}},
                        "affected_crates": [{"name": "crate-a"}, {"name": "crate-b"}],
                        "compile_plan": [
                            {
                                "group": "default-profile",
                                "command": "cargo test --no-run -p crate-a -p crate-b",
                                "gates": ["test:crate-a", "test:crate-b"],
                                "status": "PASS",
                                "duration_ms": 400,
                                "exit_code": 0,
                                "phases": [
                                    {
                                        "phase": "compile",
                                        "status": "PASS",
                                        "duration_ms": 400,
                                        "cpu_user_ms": 800,
                                        "cpu_sys_ms": 50,
                                        "max_rss_kib": 65536,
                                    }
                                ],
                            }
                        ],
                        "gates": [
                            {
                                "gate": "test:crate-a",
                                "kind": "test",
                                "status": "PASS",
                                "duration_ms": 250,
                                "exit_code": 0,
                                "compile_group": "default-profile",
                                "phases": [
                                    {
                                        "phase": "execution",
                                        "status": "PASS",
                                        "duration_ms": 250,
                                        "cpu_user_ms": 100,
                                        "cpu_sys_ms": 10,
                                        "max_rss_kib": 8192,
                                    }
                                ],
                            },
                            {
                                "gate": "test:crate-b",
                                "kind": "test",
                                "status": "PASS",
                                "duration_ms": 250,
                                "exit_code": 0,
                                "compile_group": "default-profile",
                                "phases": [
                                    {
                                        "phase": "execution",
                                        "status": "PASS",
                                        "duration_ms": 250,
                                        "cpu_user_ms": 120,
                                        "cpu_sys_ms": 12,
                                        "max_rss_kib": 9000,
                                    }
                                ],
                            },
                        ],
                    }
                ),
                encoding="utf-8",
            )
            run = tch.build_run_from_test_affected(rpt, logs_dir=logs, recorded_at="2026-12-01T12:00:00Z")
            self.assertEqual(tch.validate_run(run), [])
            self.assertEqual(run["phase_summary"]["compile_ms"], 400)
            self.assertEqual(run["phase_summary"]["execution_ms"], 500)
            self.assertEqual(run["total_duration_ms"], 900)
            self.assertEqual(run["wall_duration_ms"], 650)
            self.assertEqual(run["test_counts"], {"PASSED": 12, "FAILED": 0, "NOT_RUN": 1})
            self.assertEqual(run["gate_counts"], {"PASSED": 2, "FAILED": 0, "NOT_RUN": 0})

    def test_pipeline_kts_separates_compile_and_execution_and_preserves_serialization(self):
        text = (Path(__file__).resolve().parent.parent / "pipeline.kts").read_text(encoding="utf-8")
        # Compile-once test prebuild in validate
        self.assertIn("cargo test --no-run --workspace", text)
        self.assertIn("HODEI_PIPELINE_MODE", text)
        self.assertIn("selective (affected blast radius)", text)
        # Parallel only on isolated checks inside fast stage
        fast_stage = text[text.index('stage("fast (unit and contract)")'):text.index('stage("fast doctests")')]
        self.assertIn("parallel {", fast_stage)
        self.assertIn('branch("rust-fast-unit-and-contract")', fast_stage)
        self.assertIn('branch("contract (openapi)")', fast_stage)
        self.assertIn('branch("scripts (python contracts)")', fast_stage)
        # Exclusive stages MUST NOT use parallel and MUST preserve locks and --test-threads=1
        dgraph_stage = text[text.index('stage("integration (dgraph)")'):text.index('stage("infrastructure (boot and processes)")')]
        self.assertNotIn("parallel {", dgraph_stage)
        self.assertIn('resource = "dgraph-alpha"', dgraph_stage)
        self.assertIn("--test-threads=1", dgraph_stage)
        self.assertIn('skipStatusFile = "$uatRunRoot/dgraph-it-status.txt"', dgraph_stage)

        infra_stage = text[text.index('stage("infrastructure (boot and processes)")'):text.index('stage("e2e (real clients and conformance)")')]
        self.assertNotIn("parallel {", infra_stage)
        self.assertIn('resource = "podman-and-dgraph"', infra_stage)
        self.assertIn("--test-threads=1", infra_stage)

        e2e_stage = text[text.index('stage("e2e (real clients and conformance)")'):text.index('stage("frontend (components)")')]
        self.assertNotIn("parallel {", e2e_stage)
        self.assertIn('resource = "podman-runtime"', e2e_stage)
        self.assertIn("--test-threads=1", e2e_stage)


class UnifiedDeliveryVerdictTests(unittest.TestCase):
    """Contract tests for the unified delivery verdict shared across full and selective modes."""

    @staticmethod
    def _load_planner():
        planner_path = Path(__file__).resolve().parent / "test-affected.py"
        spec = importlib.util.spec_from_file_location("test_affected_verdict_peer", planner_path)
        assert spec is not None and spec.loader is not None
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module

    def _cli(self, args, cwd, extra_env=None):
        env = {
            k: v
            for k, v in os.environ.items()
            if k not in ("HODEI_STRICT_DELIVERY", "HODEI_REQUIRE_IT")
        }
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [sys.executable, str(SCRIPT_PATH), *args],
            capture_output=True,
            text=True,
            cwd=cwd,
            env=env,
        )

    def test_shared_verdict_table_matches_across_full_and_selective(self):
        planner = self._load_planner()
        cases = [
            (
                "all mandatory pass",
                [
                    {"name": "unit", "status": "PASS", "mandatory": True},
                    {"name": "contract", "status": "PASSED", "mandatory": True},
                ],
                {},
                ("PASS", True, 0),
            ),
            (
                "receipt and executed mandatory pass",
                [
                    {"name": "cached", "status": "RECEIPT", "mandatory": True},
                    {"name": "fresh", "status": "PASS", "mandatory": True},
                ],
                {},
                ("PASS", True, 0),
            ),
            (
                "mandatory pass with declared optional NOT_RUN",
                [
                    {"name": "unit", "status": "PASS", "mandatory": True},
                    {"name": "optional-lab", "status": "NOT_RUN", "mandatory": False},
                ],
                {},
                ("PASS", True, 0),
            ),
            (
                "mandatory pass with mandatory NOT_RUN refuses accreditation",
                [
                    {"name": "unit", "status": "PASS", "mandatory": True},
                    {"name": "integration-dgraph", "status": "NOT_RUN", "mandatory": True},
                ],
                {},
                ("NOT_RUN", False, 1),
            ),
            (
                "optional pass cannot launder mandatory NOT_RUN",
                [
                    {"name": "optional-ok", "status": "PASS", "mandatory": False},
                    {"name": "mandatory-skipped", "status": "NOT_RUN", "mandatory": True},
                ],
                {},
                ("NOT_RUN", False, 1),
            ),
            (
                "explicit failure on optional guarantee still fails",
                [
                    {"name": "unit", "status": "PASS", "mandatory": True},
                    {"name": "optional-broken", "status": "FAIL", "mandatory": False},
                ],
                {},
                ("FAIL", False, 1),
            ),
            (
                "compile failure via extra_failed refuses accreditation",
                [{"name": "unit", "status": "PASS", "mandatory": True}],
                {"extra_failed": True},
                ("FAIL", False, 1),
            ),
            (
                "empty guarantees are NOT_RUN and unaccredited with exit 0",
                [],
                {},
                ("NOT_RUN", False, 0),
            ),
            (
                "plan mode stays honest NOT_RUN with exit 0",
                [{"name": "unit", "status": "NOT_RUN", "mandatory": True}],
                {"mode": "plan"},
                ("NOT_RUN", False, 0),
            ),
            (
                "mandatory BLOCKED refuses accreditation as BLOCKED",
                [
                    {"name": "unit", "status": "PASS", "mandatory": True},
                    {"name": "external-lab", "status": "BLOCKED", "mandatory": True},
                ],
                {},
                ("BLOCKED", False, 1),
            ),
            (
                "mandatory BLOCKED exits 1 even without strict delivery",
                [{"name": "external-lab", "status": "BLOCKED", "mandatory": True}],
                {"strict_delivery": False},
                ("BLOCKED", False, 1),
            ),
            (
                "optional BLOCKED does not block a passing mandatory guarantee",
                [
                    {"name": "unit", "status": "PASS", "mandatory": True},
                    {"name": "optional-lab", "status": "BLOCKED", "mandatory": False},
                ],
                {},
                ("PASS", True, 0),
            ),
            (
                "explicit failure takes precedence over BLOCKED",
                [
                    {"name": "broken", "status": "FAIL", "mandatory": True},
                    {"name": "external-lab", "status": "BLOCKED", "mandatory": True},
                ],
                {},
                ("FAIL", False, 1),
            ),
        ]

        for label, guarantees, kwargs, (exp_result, exp_accredited, exp_code) in cases:
            with self.subTest(case=label):
                full_verdict = tch.evaluate_delivery_verdict(guarantees, **kwargs)
                selective_verdict = planner.evaluate_delivery_verdict(guarantees, **kwargs)
                self.assertEqual(full_verdict, selective_verdict, label)
                self.assertEqual(full_verdict["result"], exp_result, label)
                self.assertEqual(full_verdict["accredited"], exp_accredited, label)
                self.assertEqual(full_verdict["exit_code"], exp_code, label)

    def test_bare_exit77_is_blocked_and_mandatory_blocked_refuses_accreditation(self):
        # A bare exit 77 (no skip status file, no skip marker in the output)
        # means the environment prevented the attempt: BLOCKED, never NOT_RUN
        # and never a pass. Without this mapping the status collapses to
        # NOT_RUN and this test goes red.
        effective_exit, record = tch.measure_command(
            [sys.executable, "-c", "import sys; sys.exit(77)"],
            stage="env-blocked-lab",
            phase="execution",
            stream_output=False,
            mandatory=True,
        )
        self.assertEqual(record["status"], "BLOCKED")
        self.assertEqual(effective_exit, 77)
        verdict = record["delivery_verdict"]
        self.assertEqual(verdict["result"], "BLOCKED")
        self.assertFalse(verdict["accredited"])
        self.assertEqual(verdict["exit_code"], 1)
        self.assertEqual(verdict["mandatory_blocked"], ["env-blocked-lab"])
        self.assertEqual(verdict["mandatory_not_run"], [])

    def test_bare_exit77_on_optional_guarantee_is_recorded_without_failing(self):
        effective_exit, record = tch.measure_command(
            [sys.executable, "-c", "import sys; sys.exit(77)"],
            stage="optional-lab",
            phase="execution",
            stream_output=False,
            mandatory=False,
        )
        self.assertEqual(record["status"], "BLOCKED")
        self.assertEqual(effective_exit, 0)
        verdict = record["delivery_verdict"]
        self.assertEqual(verdict["optional_blocked"], ["optional-lab"])
        self.assertEqual(verdict["mandatory_blocked"], [])

    def test_exit77_with_declared_skip_stays_not_run(self):
        # A suite that declares its skip through the skip status file (or a
        # skip marker in its output, covered by the measure integration test)
        # is a deliberate NOT_RUN, not an environment BLOCKED.
        with tempfile.TemporaryDirectory() as tmp:
            skip_file = Path(tmp) / "skip-status.txt"
            skip_file.write_text("NOT_RUN: lab unavailable by configuration\n", encoding="utf-8")
            effective_exit, record = tch.measure_command(
                [sys.executable, "-c", "import sys; sys.exit(77)"],
                stage="declared-skip-lab",
                phase="execution",
                skip_status_file=skip_file,
                stream_output=False,
                mandatory=True,
            )
        self.assertEqual(record["status"], "NOT_RUN")
        self.assertEqual(effective_exit, 77)
        self.assertEqual(record["delivery_verdict"]["mandatory_not_run"], ["declared-skip-lab"])
        self.assertEqual(record["delivery_verdict"]["mandatory_blocked"], [])

    def test_blocked_survives_status_normalization(self):
        planner = self._load_planner()
        self.assertEqual(tch._normalize_status("BLOCKED"), "BLOCKED")
        self.assertEqual(tch._normalize_status("blocked"), "BLOCKED")
        self.assertEqual(planner.normalize_guarantee_status("BLOCKED"), "BLOCKED")
        phase = tch._make_phase("execution", "blocked-stage", 1, "BLOCKED")
        self.assertEqual(phase["status"], "BLOCKED")

    def test_enforce_verdict_fails_on_mandatory_blocked_even_with_zero_exit_code(self):
        # enforce-verdict is the conservative gate: a mandatory BLOCKED must
        # fail even if a stored verdict file claims exit_code 0.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            reports = root / "target" / "reports"
            reports.mkdir(parents=True)
            verdict_path = reports / "delivery-verdict.json"
            verdict_path.write_text(
                json.dumps(
                    {
                        "result": "BLOCKED",
                        "accredited": False,
                        "strict_delivery": True,
                        "passed": [],
                        "failed": [],
                        "mandatory_not_run": [],
                        "optional_not_run": [],
                        "mandatory_blocked": ["env-blocked-lab"],
                        "optional_blocked": [],
                        "exit_code": 0,
                    }
                ),
                encoding="utf-8",
            )
            enf = self._cli(
                ["enforce-verdict", "--out-dir", str(reports), "--input", str(verdict_path)],
                root,
            )
            self.assertEqual(enf.returncode, 1, enf.stdout + enf.stderr)

    def test_full_mode_mandatory_not_run_refuses_accreditation_and_optional_does_not_block(self):
        # 1) Mandatory stage skipped via skip-status-file (child exits 0):
        #    refuses accreditation in strict measure AND in pipeline record/enforce-verdict.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            reports = root / "target" / "reports"
            reports.mkdir(parents=True)
            skip_file = root / "dgraph-status.txt"
            skip_file.write_text("NOT_RUN: HODEI_GRAPH_IT_ENDPOINT is not set.\n", encoding="utf-8")

            # Strict measure immediately refuses exit 0 on mandatory NOT_RUN.
            strict_meas = self._cli(
                [
                    "measure",
                    "--out-dir",
                    str(reports),
                    "--stage",
                    "integration (dgraph):core",
                    "--phase",
                    "execution",
                    "--skip-status-file",
                    str(skip_file),
                    "--strict-verdict",
                    "--",
                    sys.executable,
                    "-c",
                    "print('test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out')",
                ],
                root,
            )
            self.assertEqual(strict_meas.returncode, 1, strict_meas.stdout + strict_meas.stderr)
            self.assertIn("refuses delivery accreditation", strict_meas.stderr)

            # Full pipeline run: fast passes, mandatory dgraph stage skips via file ->
            # timings are still recorded, HTML is rendered, and unified verdict refuses exit 0.
            self.assertEqual(
                self._cli(["pipeline-start", "--out-dir", str(reports), "--now-ms", "1000000"], root).returncode,
                0,
            )
            self.assertEqual(
                self._cli(
                    [
                        "measure",
                        "--out-dir",
                        str(reports),
                        "--stage",
                        "fast (unit and contract)",
                        "--phase",
                        "execution",
                        "--",
                        sys.executable,
                        "-c",
                        "print('test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out')",
                    ],
                    root,
                ).returncode,
                0,
            )
            self.assertEqual(
                self._cli(
                    [
                        "measure",
                        "--out-dir",
                        str(reports),
                        "--stage",
                        "integration (dgraph):core",
                        "--phase",
                        "execution",
                        "--skip-status-file",
                        str(skip_file),
                        "--",
                        sys.executable,
                        "-c",
                        "print('test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out')",
                    ],
                    root,
                ).returncode,
                0,
            )

            verdict_path = reports / "delivery-verdict.json"
            rec = self._cli(
                [
                    "record",
                    "--source-type",
                    "pipeline",
                    "--stage",
                    "pipeline",
                    "--phase",
                    "execution",
                    "--status",
                    "auto",
                    "--started-at-file",
                    str(reports / ".pipeline-start.json"),
                    "--phases-file",
                    str(reports / ".pipeline-phases.jsonl"),
                    "--suite",
                    "pipeline:full",
                    "--out-dir",
                    str(reports),
                    "--verdict-out",
                    str(verdict_path),
                    "--now-ms",
                    "1004000",
                    "--recorded-at",
                    "2026-12-08T10:00:00Z",
                    "--render",
                    "--enforce-verdict",
                ],
                root,
            )
            self.assertEqual(rec.returncode, 1, rec.stdout + rec.stderr)
            self.assertTrue((reports / "index.html").is_file())
            verdict = json.loads(verdict_path.read_text(encoding="utf-8"))
            self.assertEqual(verdict["result"], "NOT_RUN")
            self.assertFalse(verdict["accredited"])
            self.assertEqual(verdict["mandatory_not_run"], ["integration (dgraph):core"])

            enf = self._cli(
                ["enforce-verdict", "--out-dir", str(reports), "--input", str(verdict_path)],
                root,
            )
            self.assertEqual(enf.returncode, 1)

        # 2) Declared optional stage skipped does NOT block unrelated passing guarantees.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            reports = root / "target" / "reports"
            reports.mkdir(parents=True)
            skip_file = root / "opt-status.txt"
            skip_file.write_text("NOT_RUN: optional lab unavailable\n", encoding="utf-8")

            self.assertEqual(
                self._cli(["pipeline-start", "--out-dir", str(reports), "--now-ms", "2000000"], root).returncode,
                0,
            )
            self.assertEqual(
                self._cli(
                    [
                        "measure",
                        "--out-dir",
                        str(reports),
                        "--stage",
                        "fast (unit and contract)",
                        "--phase",
                        "execution",
                        "--strict-verdict",
                        "--",
                        sys.executable,
                        "-c",
                        "print('test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out')",
                    ],
                    root,
                ).returncode,
                0,
            )
            self.assertEqual(
                self._cli(
                    [
                        "measure",
                        "--out-dir",
                        str(reports),
                        "--stage",
                        "optional-external-lab",
                        "--phase",
                        "execution",
                        "--skip-status-file",
                        str(skip_file),
                        "--optional",
                        "--strict-verdict",
                        "--",
                        sys.executable,
                        "-c",
                        "import sys; print('NOT_RUN: optional lab unavailable'); sys.exit(77)",
                    ],
                    root,
                ).returncode,
                0,
            )
            verdict_path = reports / "delivery-verdict.json"
            rec = self._cli(
                [
                    "record",
                    "--source-type",
                    "pipeline",
                    "--stage",
                    "pipeline",
                    "--phase",
                    "execution",
                    "--status",
                    "auto",
                    "--started-at-file",
                    str(reports / ".pipeline-start.json"),
                    "--phases-file",
                    str(reports / ".pipeline-phases.jsonl"),
                    "--suite",
                    "pipeline:full",
                    "--out-dir",
                    str(reports),
                    "--verdict-out",
                    str(verdict_path),
                    "--now-ms",
                    "2002000",
                    "--recorded-at",
                    "2026-12-08T10:05:00Z",
                    "--render",
                    "--enforce-verdict",
                ],
                root,
            )
            self.assertEqual(rec.returncode, 0, rec.stdout + rec.stderr)
            verdict = json.loads(verdict_path.read_text(encoding="utf-8"))
            self.assertEqual(verdict["result"], "PASS")
            self.assertTrue(verdict["accredited"])
            self.assertEqual(verdict["optional_not_run"], ["optional-external-lab"])
            self.assertEqual(verdict["mandatory_not_run"], [])

            enf = self._cli(
                ["enforce-verdict", "--out-dir", str(reports), "--input", str(verdict_path)],
                root,
            )
            self.assertEqual(enf.returncode, 0)

    def test_pipeline_kts_enforces_unified_delivery_verdict_in_report_stage(self):
        text = (Path(__file__).resolve().parent.parent / "pipeline.kts").read_text(encoding="utf-8")
        report_stage = text[text.index('stage("report (test cost history)")'):]
        self.assertIn("--verdict-out $pipelineReportsDir/delivery-verdict.json", report_stage)
        self.assertIn("enforce-verdict", report_stage)
        # The verdict and the per-phase log are archived next to index.html
        # and tolerate absence (allowEmptyArchive = true).
        self.assertIn('artifacts = "$pipelineReportsDir/delivery-verdict.json"', report_stage)
        self.assertIn('artifacts = "$pipelineReportsDir/.pipeline-phases.jsonl"', report_stage)
        self.assertIn("allowEmptyArchive = true", report_stage)


class Aud1602OmissionPolicyTests(unittest.TestCase):
    """HSP-495 (AUD16-02): one omission policy for full and selective modes."""

    def _measure(self, code, *, mandatory=True, strict=False, skip_file=None):
        return tch.measure_command(
            [sys.executable, "-c", code],
            stage="probe",
            phase="execution",
            skip_status_file=skip_file,
            stream_output=False,
            mandatory=mandatory,
            strict_delivery=strict,
        )

    def test_success_blocked_and_declared_77_keep_their_status(self):
        _, record = self._measure(
            "print('test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured')"
        )
        self.assertEqual(record["status"], "PASSED")

        _, record = self._measure("import sys; sys.exit(77)")
        self.assertEqual(record["status"], "BLOCKED")
        self.assertEqual(record["delivery_verdict"]["result"], "BLOCKED")
        self.assertEqual(record["delivery_verdict"]["mandatory_blocked"], ["probe"])
        self.assertFalse(record["delivery_verdict"]["accredited"])

        _, record = self._measure(
            "import sys; print('NOT_RUN: no podman'); sys.exit(77)"
        )
        self.assertEqual(record["status"], "NOT_RUN")

    def test_mixture_of_pass_and_explicit_skip_is_never_pass(self):
        # The AUD16-02 defect: exit 0, some tests passed, and an explicit
        # SKIPPED/NOT_RUN marker in the same output. A mandatory guarantee
        # in this state must not be accredited.
        for marker in ("SKIPPED: gate env absent", "NOT_RUN: endpoint absent"):
            with self.subTest(marker=marker):
                _, record = self._measure(
                    f"print('{marker}'); "
                    "print('test result: ok. 4 passed; 0 failed; 1 ignored; 0 measured')"
                )
                self.assertEqual(record["status"], "NOT_RUN")
                verdict = record["delivery_verdict"]
                self.assertEqual(verdict["result"], "NOT_RUN")
                self.assertEqual(verdict["mandatory_not_run"], ["probe"])
                self.assertFalse(verdict["accredited"])
                self.assertEqual(record["counts"]["PASSED"], 4)
                self.assertGreaterEqual(record["counts"]["NOT_RUN"], 2)

    def test_optional_marker_is_legitimate_but_cargo_ignores_are_the_optional_policy(self):
        # An explicit marker on an optional guarantee: recorded NOT_RUN,
        # legitimate omission, delivery of the rest still accredited.
        exit_code, record = self._measure(
            "print('SKIPPED: optional lab absent')", mandatory=False
        )
        self.assertEqual(record["status"], "NOT_RUN")
        self.assertEqual(exit_code, 0)
        self.assertEqual(record["delivery_verdict"]["optional_not_run"], ["probe"])
        self.assertTrue(record["delivery_verdict"]["accredited"])

        # Cargo `ignored` counts are #[ignore] attributes the toolchain
        # itself declared: optional omissions, visible in the counters,
        # never a downgrade of an otherwise executed run (HSP-495 policy).
        _, record = self._measure(
            "print('test result: ok. 7 passed; 0 failed; 2 ignored; 0 measured')"
        )
        self.assertEqual(record["status"], "PASSED")
        self.assertEqual(record["counts"], {"PASSED": 7, "FAILED": 0, "NOT_RUN": 2})

        # ...but ignored-only executed nothing at all.
        _, record = self._measure(
            "print('test result: ok. 0 passed; 0 failed; 3 ignored; 0 measured')"
        )
        self.assertEqual(record["status"], "NOT_RUN")

    def test_selective_builder_applies_the_same_mixture_policy(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            logs = root / "logs"
            logs.mkdir()
            (logs / "g.log").write_text(
                "SKIPPED: gate env absent\n"
                "test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured\n",
                encoding="utf-8",
            )
            (logs / "h.log").write_text(
                "test result: ok. 4 passed; 0 failed; 2 ignored; 0 measured\n",
                encoding="utf-8",
            )
            rpt = root / "report.json"
            rpt.write_text(
                json.dumps(
                    {
                        "mode": "run",
                        "repository": {"commit": "1234567", "branch": "feat", "base": {"commit": "0"}},
                        "affected_crates": [{"name": "g"}, {"name": "h"}],
                        "gates": [
                            {
                                "gate": "g",
                                "kind": "test",
                                "status": "PASS",
                                "duration_ms": 10,
                                "exit_code": 0,
                                "phases": [{"phase": "execution", "status": "PASS", "duration_ms": 10}],
                            },
                            {
                                "gate": "h",
                                "kind": "test",
                                "status": "PASS",
                                "duration_ms": 10,
                                "exit_code": 0,
                                "phases": [{"phase": "execution", "status": "PASS", "duration_ms": 10}],
                            },
                        ],
                    }
                ),
                encoding="utf-8",
            )
            run = tch.build_run_from_test_affected(
                rpt, logs_dir=logs, recorded_at="2026-12-01T11:00:00Z"
            )
            # g: mixture (passed + explicit marker) downgrades to NOT_RUN.
            # h: passed + cargo ignored only stays PASSED (optional policy).
            self.assertEqual(run["gate_counts"], {"PASSED": 1, "FAILED": 0, "NOT_RUN": 1})
            self.assertEqual(run["delivery_verdict"]["mandatory_not_run"], ["g"])
            self.assertFalse(run["delivery_verdict"]["accredited"])
            by_stage = {p["stage"]: p["status"] for p in run["phases"] if p["name"] == "execution"}
            self.assertEqual(by_stage["g"], "NOT_RUN")
            self.assertEqual(by_stage["h"], "PASSED")

    def test_failure_before_report_archives_verdict_in_own_root_and_next_run_is_isolated(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def cli(args, cwd):
                return subprocess.run(
                    [sys.executable, str(SCRIPT_PATH), *args],
                    capture_output=True,
                    text=True,
                    cwd=cwd,
                )

            reports1 = root / "target" / "pipeline-runs" / "run1" / "target" / "reports"
            reports2 = root / "target" / "pipeline-runs" / "run2" / "target" / "reports"
            reports1.mkdir(parents=True)
            reports2.mkdir(parents=True)

            self.assertEqual(
                cli(["pipeline-start", "--out-dir", str(reports1), "--suite", "pipeline:full"], root).returncode, 0
            )
            ok = cli(
                [
                    "measure", "--out-dir", str(reports1), "--stage", "controlled-ok",
                    "--phase", "execution", "--", sys.executable, "-c", "print('ok phase')",
                ],
                root,
            )
            self.assertEqual(ok.returncode, 0, ok.stderr)
            self.assertFalse((reports1 / "delivery-verdict.json").exists())

            fail = cli(
                [
                    "measure", "--out-dir", str(reports1), "--stage", "controlled-fail",
                    "--phase", "execution", "--", sys.executable, "-c",
                    "print('ORIGINAL-ERROR-MARKER'); raise SystemExit(3)",
                ],
                root,
            )
            # The failing execution owner archives phases + final verdict in
            # THIS run root before returning the original exit code/output.
            self.assertEqual(fail.returncode, 3)
            self.assertIn("ORIGINAL-ERROR-MARKER", fail.stdout)
            verdict_path = reports1 / "delivery-verdict.json"
            self.assertTrue(verdict_path.is_file())
            verdict = json.loads(verdict_path.read_text(encoding="utf-8"))
            self.assertEqual(verdict["result"], "FAIL")
            self.assertEqual(verdict["failed"], ["controlled-fail"])
            self.assertFalse(verdict["accredited"])
            phases = [
                json.loads(line)
                for line in (reports1 / ".pipeline-phases.jsonl").read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertEqual([p["stage"] for p in phases], ["controlled-ok", "controlled-fail"])
            self.assertEqual(phases[-1]["status"], "FAILED")
            archived = list((reports1 / "runs").glob("*.json"))
            self.assertEqual(len(archived), 1)
            archived_run = json.loads(archived[0].read_text(encoding="utf-8"))
            self.assertEqual(archived_run["delivery_verdict"]["result"], "FAIL")
            self.assertTrue(archived_run["commit"]["sha"])

            enf = cli(
                ["enforce-verdict", "--out-dir", str(reports1), "--input", str(verdict_path)], root
            )
            self.assertEqual(enf.returncode, 1)

            # The next run starts isolated: nothing archived leaks into it.
            self.assertEqual(
                cli(["pipeline-start", "--out-dir", str(reports2), "--suite", "pipeline:full"], root).returncode, 0
            )
            self.assertFalse((reports2 / "delivery-verdict.json").exists())
            self.assertFalse((reports2 / ".pipeline-phases.jsonl").exists())
            self.assertFalse((reports2 / "runs").exists())

    def test_oci_shell_form_returns_child_code_and_archives_fail_in_own_root(self):
        # HSP-505 probe (AUD16 REV16-02): the real OCI shell form captures
        # the suite exit code, keeps log + status file, shows the log and
        # returns the suite code, so the measurer records FAILED and
        # archives the final verdict in this run root before returning 3.
        # The old form ended in `echo $? > status`, measured 0/PASSED and
        # archived nothing.
        def cli(args, cwd, env):
            return subprocess.run(
                [sys.executable, str(SCRIPT_PATH), *args],
                capture_output=True, text=True, cwd=cwd, env=env,
            )

        def oci_shell(uat):
            return (
                f"{sys.executable} -c \"import sys; print(sys.argv[1]); raise SystemExit(int(sys.argv[2]))\" "
                f"CHILD-OUTPUT \"$CHILD_CODE\" "
                f"> \"{uat}/oci-e2e.log\" 2>&1; code=$?; "
                f"printf \"%s\\n\" \"$code\" > \"{uat}/oci-e2e.status\"; "
                f"cat \"{uat}/oci-e2e.log\"; "
                "if [ \"$code\" -ne 0 ]; then echo \"the OCI E2E suite did not pass\" >&2; exit \"$code\"; fi; "
                f"if [ ! -f \"{uat}/oci-compatibility.md\" ] || [ ! \"{uat}/oci-compatibility.md\" -nt \"{uat}/started-at\" ]; then "
                "echo \"the OCI compatibility report is missing or is not from this run\" >&2; exit 1; fi; "
                "bash scripts/check-oci-compatibility.sh "
                f"\"{uat}/oci-compatibility.md\"; check_code=$?; exit \"$check_code\""
            )

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            scripts = root / "scripts"
            scripts.mkdir(parents=True)
            check = scripts / "check-oci-compatibility.sh"
            check.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            check.chmod(0o755)

            def run_once(run_id, child_code):
                reports = root / "target" / "pipeline-runs" / run_id / "target" / "reports"
                reports.mkdir(parents=True)
                uat = root / "target" / "uat" / "runs" / run_id
                uat.mkdir(parents=True)
                env = {**os.environ, "HODEI_UAT_ROOT": str(uat), "HODEI_UAT_RUN_ID": run_id, "CHILD_CODE": str(child_code)}
                started = uat / "started-at"
                started.touch()
                os.utime(started, (0, 0))
                (uat / "oci-compatibility.md").write_text("fresh report\n", encoding="utf-8")
                self.assertEqual(
                    cli(["pipeline-start", "--out-dir", str(reports), "--suite", "pipeline:full"], root, env).returncode, 0
                )
                proc = cli(
                    [
                        "measure", "--out-dir", str(reports),
                        "--stage", "e2e (real clients and conformance)", "--phase", "execution",
                        "--shell", oci_shell(uat),
                    ],
                    root, env,
                )
                phases = [
                    json.loads(line)
                    for line in (reports / ".pipeline-phases.jsonl").read_text(encoding="utf-8").splitlines()
                    if line.strip()
                ]
                return proc, reports, uat, phases

            proc, reports, uat, phases = run_once("failrun", 3)
            self.assertEqual(proc.returncode, 3, proc.stderr)
            self.assertIn("CHILD-OUTPUT", proc.stdout)
            self.assertEqual((uat / "oci-e2e.status").read_text(encoding="utf-8").strip(), "3")
            self.assertIn("CHILD-OUTPUT", (uat / "oci-e2e.log").read_text(encoding="utf-8"))
            self.assertEqual(phases[-1]["status"], "FAILED")
            self.assertEqual(phases[-1]["exit_code"], 3)
            verdict = json.loads((reports / "delivery-verdict.json").read_text(encoding="utf-8"))
            self.assertEqual(verdict["result"], "FAIL")
            self.assertEqual(verdict["failed"], ["e2e (real clients and conformance)"])
            self.assertFalse(verdict["accredited"])
            enf = cli(
                ["enforce-verdict", "--out-dir", str(reports), "--input", str(reports / "delivery-verdict.json")],
                root, dict(os.environ),
            )
            self.assertEqual(enf.returncode, 1)

            proc, reports, uat, phases = run_once("okrun", 0)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(phases[-1]["status"], "PASSED")
            self.assertEqual((uat / "oci-e2e.status").read_text(encoding="utf-8").strip(), "0")
            self.assertFalse((reports / "delivery-verdict.json").exists())

    def test_preflight_failure_archives_verdict_and_next_run_stays_isolated(self):
        # HSP-505: a preflight measured like every other gate finalizes its
        # own run root on failure; the next run root keeps its isolation.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def cli(args, cwd):
                return subprocess.run(
                    [sys.executable, str(SCRIPT_PATH), *args],
                    capture_output=True, text=True, cwd=cwd,
                )

            def fresh_root(run_id):
                reports = root / "target" / "pipeline-runs" / run_id / "target" / "reports"
                reports.mkdir(parents=True)
                self.assertEqual(
                    cli(["pipeline-start", "--out-dir", str(reports), "--suite", "pipeline:full"], root).returncode, 0
                )
                return reports

            reports1 = fresh_root("preflight-fail")
            fail = cli(
                [
                    "measure", "--out-dir", str(reports1), "--stage", "e2e:oci-preflight",
                    "--phase", "setup", "--shell",
                    "echo 'the tool podman is not installed' >&2; exit 1",
                ],
                root,
            )
            self.assertEqual(fail.returncode, 1)
            # The measurer streams child stdout+stderr together to stdout.
            self.assertIn("podman is not installed", fail.stdout)
            verdict = json.loads((reports1 / "delivery-verdict.json").read_text(encoding="utf-8"))
            self.assertEqual(verdict["result"], "FAIL")
            self.assertEqual(verdict["failed"], ["e2e:oci-preflight"])
            self.assertFalse(verdict["accredited"])
            phases = [
                json.loads(line)
                for line in (reports1 / ".pipeline-phases.jsonl").read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertEqual([(p["stage"], p["status"]) for p in phases], [("e2e:oci-preflight", "FAILED")])

            reports2 = fresh_root("preflight-ok")
            self.assertFalse((reports2 / "delivery-verdict.json").exists())
            ok = cli(
                [
                    "measure", "--out-dir", str(reports2), "--stage", "controlled-ok",
                    "--phase", "execution", "--", sys.executable, "-c", "print('ok phase')",
                ],
                root,
            )
            self.assertEqual(ok.returncode, 0, ok.stderr)
            self.assertFalse((reports2 / "delivery-verdict.json").exists())
            # The first run's archived verdict is untouched by the second run.
            verdict1_again = json.loads((reports1 / "delivery-verdict.json").read_text(encoding="utf-8"))
            self.assertEqual(verdict1_again["result"], "FAIL")

    def test_bare_and_declared_77_classify_the_same_in_full_and_selective_builder(self):
        # Full mode (measure_command classifier).
        _, record = self._measure("import sys; sys.exit(77)")
        self.assertEqual(record["status"], "BLOCKED")
        self.assertEqual(record["delivery_verdict"]["result"], "BLOCKED")
        self.assertEqual(record["delivery_verdict"]["mandatory_blocked"], ["probe"])
        self.assertFalse(record["delivery_verdict"]["accredited"])

        _, record = self._measure("import sys; print('NOT_RUN: no podman'); sys.exit(77)")
        self.assertEqual(record["status"], "NOT_RUN")
        self.assertEqual(record["delivery_verdict"]["result"], "NOT_RUN")
        self.assertEqual(record["delivery_verdict"]["mandatory_not_run"], ["probe"])
        self.assertFalse(record["delivery_verdict"]["accredited"])

        # Selective adapter (build_run_from_test_affected over planner rows).
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            logs = root / "logs"
            logs.mkdir()
            (logs / "bare77.log").write_text("no marker here\n", encoding="utf-8")
            (logs / "declared77.log").write_text("NOT_RUN: podman missing\n", encoding="utf-8")
            rpt = root / "report.json"
            rpt.write_text(
                json.dumps(
                    {
                        "schema": "hodei.test-affected/v1",
                        "mode": "run",
                        "result": "BLOCKED",
                        "duration_ms": 10,
                        "limits": "none",
                        "repository": {"commit": "1234567", "branch": "feat", "base": {"commit": "0"}},
                        "affected_crates": [{"name": "bare77"}, {"name": "declared77"}],
                        "gates": [
                            {
                                "gate": "bare77", "kind": "scripts", "status": "BLOCKED",
                                "duration_ms": 1, "exit_code": 77,
                                "phases": [{"phase": "execution", "status": "BLOCKED", "duration_ms": 1}],
                            },
                            {
                                "gate": "declared77", "kind": "scripts", "status": "BLOCKED",
                                "duration_ms": 1, "exit_code": 77,
                                "phases": [{"phase": "execution", "status": "BLOCKED", "duration_ms": 1}],
                            },
                        ],
                    }
                ),
                encoding="utf-8",
            )
            run = tch.build_run_from_test_affected(rpt, logs_dir=logs, recorded_at="2026-12-01T11:00:00Z")
            by_stage = {p["stage"]: p["status"] for p in run["phases"] if p["name"] == "execution"}
            self.assertEqual(by_stage["bare77"], "BLOCKED")
            self.assertEqual(by_stage["declared77"], "NOT_RUN")
            self.assertEqual(run["gate_counts"].get("BLOCKED"), 1)
            self.assertEqual(run["gate_counts"].get("NOT_RUN"), 1)
            verdict = run["delivery_verdict"]
            self.assertEqual(verdict["result"], "BLOCKED")
            self.assertEqual(verdict["mandatory_blocked"], ["bare77"])
            self.assertEqual(verdict["mandatory_not_run"], ["declared77"])
            self.assertFalse(verdict["accredited"])

    def test_selective_script_gate_bare77_blocked_declared77_not_run(self):
        # Real selective executor (scripts/test-affected.sh), generic gate
        # branch: executed exit 77 splits exactly like full mode (HSP-505).
        spec = importlib.util.spec_from_file_location(
            "hsp505_affected_fixture", SCRIPT_PATH.parent / "test_test_affected.py"
        )
        assert spec is not None and spec.loader is not None
        fixture = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(fixture)
        cases = [
            ("bare", "#!/usr/bin/env bash\nexit 77\n", "BLOCKED"),
            ("declared", "#!/usr/bin/env bash\necho 'NOT_RUN: podman missing'\nexit 77\n", "NOT_RUN"),
        ]
        for label, probe, expected in cases:
            with self.subTest(label=label), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                gate = {
                    "gate": "probe", "kind": "scripts", "package": None,
                    "command": "bash scripts/probe.sh", "reason": "fixture",
                    "isolation": "isolated", "parallelizable": True,
                    "shared_resources": [], "test_threads": None,
                }
                plan = {
                    "gates": [gate], "compile_plan": [],
                    "lanes": {"parallel_isolated": ["probe"], "serial_exclusive": []},
                }
                bin_dir, trace_dir = fixture._make_executor_repo(
                    root, plan, "import sys\nsys.exit(0)\n", {"scripts/probe.sh": probe}
                )
                proc = fixture._run_affected_sh(root, bin_dir, trace_dir)
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                report = json.loads(fixture._only_report(root).read_text())
                self.assertEqual(report["result"], expected)
                self.assertFalse(report["delivery_verdict"]["accredited"])
                by_gate = {g["gate"]: g for g in report["gates"]}
                self.assertEqual(by_gate["probe"]["status"], expected)
                phases = {p["phase"]: p["status"] for p in by_gate["probe"]["phases"]}
                self.assertEqual(phases["execution"], expected)

    def test_pipeline_and_hsp472_declare_the_visible_skip_classification(self):
        repo = Path(__file__).resolve().parent.parent
        pipeline = (repo / "pipeline.kts").read_text(encoding="utf-8")
        # Cargo tests run with --show-output so a gated test's SKIPPED
        # marker reaches the classifier instead of being captured away.
        self.assertIn("--show-output", pipeline)
        self.assertIn('command.startsWith("cargo test")', pipeline)
        self.assertIn("_finalize_failed_run", pipeline)
        # HSP-505: the OCI preflight is measured, and the measured OCI shell
        # returns the suite's captured code instead of ending in echo.
        self.assertIn("e2e:oci-preflight", pipeline)
        self.assertIn("code=\\$?", pipeline)
        self.assertNotIn("echo \\$?", pipeline)

        it_source = (repo / "tests" / "hsp472_audit_outbox_it.rs").read_text(encoding="utf-8")
        self.assertIn("SKIPPED: set {GATE}=1", it_source)
        self.assertIn("record a visible", it_source)
        self.assertIn("NOT_RUN", it_source)


class ParallelCostTests(unittest.TestCase):
    """HSP-591: wall time vs accumulated work on overlapping branches."""

    def _parallel_run(self, tmp, name, sha, ts, wall, jobs, cache, gates):
        path = Path(tmp) / f"{name}.json"
        path.write_text(
            json.dumps(
                {
                    "schema": "hodei.test-affected/v1",
                    "mode": "run",
                    "duration_ms": wall,
                    "wall_duration_ms": wall,
                    "limits": "bounded",
                    "effective_jobs": jobs,
                    "cache_temperature": cache,
                    "configuration": "release",
                    "repository": {"commit": sha, "branch": "main", "base": {"commit": "0000000"}},
                    "affected_crates": [{"name": "crate-a"}],
                    "gates": gates,
                }
            ),
            encoding="utf-8",
        )
        resources = tch.collect_initial_resources(
            limits="bounded",
            host_override={"cpu_cores": 8, "mem_total_kib": 16000000, "cpu_governor": "performance"},
        )
        return tch.build_run_from_test_affected(path, recorded_at=ts, initial_resources=resources)

    def _serial_and_parallel(self, tmp):
        serial = self._parallel_run(
            tmp, "serial", "aaaa1111", "2026-12-21T10:00:00Z", 1000, 1, "warm",
            [
                {"gate": "clippy:crate-a", "kind": "clippy", "status": "PASS", "duration_ms": 600, "exit_code": 0},
                {"gate": "test:crate-a", "kind": "test", "status": "PASS", "duration_ms": 400, "exit_code": 0},
            ],
        )
        parallel = self._parallel_run(
            tmp, "parallel", "bbbb2222", "2026-12-21T10:05:00Z", 650, 4, "cold",
            [
                {"gate": "clippy:crate-a", "kind": "clippy", "status": "PASS", "duration_ms": 600, "exit_code": 0},
                {"gate": "test:crate-a", "kind": "test", "status": "PASS", "duration_ms": 600, "exit_code": 0},
                {"gate": "test:crate-b", "kind": "test", "status": "PASS", "duration_ms": 400, "exit_code": 0},
            ],
        )
        return serial, parallel

    def test_overlapping_branches_show_wall_and_accumulated_separately(self):
        with tempfile.TemporaryDirectory() as tmp:
            serial, parallel = self._serial_and_parallel(tmp)
            self.assertEqual(serial["wall_duration_ms"], 1000)
            self.assertEqual(serial["accumulated_work_ms"], 1000)
            self.assertEqual(serial["overlap_ms"], 0)
            self.assertEqual(parallel["wall_duration_ms"], 650)
            self.assertEqual(parallel["accumulated_work_ms"], 1600)
            self.assertEqual(parallel["overlap_ms"], 950)
            # Compatible alias: total stays the accumulated sum.
            self.assertEqual(parallel["total_duration_ms"], 1600)
            self.assertNotEqual(serial["run_id"], parallel["run_id"])
            self.assertEqual(tch.validate_run(serial), [])
            self.assertEqual(tch.validate_run(parallel), [])
            self.assertEqual(parallel["comparability_key"]["effective_jobs"], 4)
            self.assertEqual(parallel["comparability_key"]["cache_temperature"], "cold")

    def test_varied_factor_indicates_cause_without_attributing_savings(self):
        with tempfile.TemporaryDirectory() as tmp:
            serial, parallel = self._serial_and_parallel(tmp)
            comparison = tch.compute_trends([serial, parallel])[1]["baseline_comparison"]
            self.assertEqual(comparison["status"], "NO_COMPARABLE_BASELINE")
            self.assertEqual(comparison["reason"], "PARALLELISM_MISMATCH")
            self.assertIsNone(comparison["savings_pct"])
            self.assertIsNone(comparison["wall_savings_pct"])

            same_jobs_cold = self._parallel_run(
                tmp, "same-jobs", "cccc3333", "2026-12-21T10:10:00Z", 650, 1, "cold",
                [{"gate": "test:crate-a", "kind": "test", "status": "PASS", "duration_ms": 1600, "exit_code": 0}],
            )
            cache_cmp = tch.compute_trends([serial, same_jobs_cold])[1]["baseline_comparison"]
            self.assertEqual(cache_cmp["reason"], "CACHE_TEMPERATURE_MISMATCH")
            self.assertIsNone(cache_cmp["savings_pct"])

            equivalent = self._parallel_run(
                tmp, "equivalent", "dddd4444", "2026-12-21T10:15:00Z", 700, 1, "warm",
                [{"gate": "test:crate-a", "kind": "test", "status": "PASS", "duration_ms": 800, "exit_code": 0}],
            )
            ok = tch.compute_trends([serial, equivalent])[1]["baseline_comparison"]
            self.assertEqual(ok["status"], "COMPARABLE")
            self.assertEqual(ok["accumulated_delta_ms"], -200)
            self.assertEqual(ok["delta_ms"], -200)
            self.assertEqual(ok["wall_delta_ms"], -300)
            self.assertEqual(ok["wall_savings_pct"], 30.0)

    def test_concurrent_and_unknown_limits_are_excluded_and_declared(self):
        with tempfile.TemporaryDirectory() as tmp:
            serial, parallel = self._serial_and_parallel(tmp)
            contaminated = json.loads(json.dumps(parallel))
            contaminated["concurrent_trial"] = True
            contaminated["initial_resources"] = dict(contaminated["initial_resources"], limits="UNKNOWN")
            metrics = tch.summarize_phases([serial, contaminated])
            execution = metrics["execution"]
            self.assertEqual(execution["samples"], 1)
            self.assertEqual(execution["excluded_concurrent"], 2)
            self.assertEqual(execution["excluded_unknown_limits"], 0)
            # One included sample is reported but below the interpretable
            # minimum (HSP-591 amendment B).
            self.assertFalse(execution["interpretable"])
            self.assertIsNotNone(execution["p50_ms"])
            self.assertIn("CONCURRENT_TRIAL_EXCLUDED", execution["reasons"])
            self.assertIn("TOO_FEW_SAMPLES", execution["reasons"])

            only_bad = tch.summarize_phases([contaminated])
            self.assertEqual(only_bad["execution"]["samples"], 0)
            self.assertFalse(only_bad["execution"]["interpretable"])
            self.assertIsNone(only_bad["execution"]["p50_ms"])
            self.assertIsNone(only_bad["execution"]["p95_ms"])

    def test_summaries_are_read_only(self):
        with tempfile.TemporaryDirectory() as tmp:
            serial, parallel = self._serial_and_parallel(tmp)
            runs = [serial, parallel]
            snapshot = json.loads(json.dumps(runs))
            tch.compute_trends(runs)
            tch.summarize_phases(runs)
            self.assertEqual(runs, snapshot)

    def test_second_write_with_same_run_id_keeps_both_history_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            serial, _ = self._serial_and_parallel(tmp)
            root = Path(tmp) / "target" / "reports"
            other = json.loads(json.dumps(serial))
            other["wall_duration_ms"] = 999
            self.assertEqual(tch._write_run(dict(serial), root, root, render=False), 0)
            self.assertEqual(tch._write_run(other, root, root, render=False), 0)
            files = sorted((root / "runs").glob("*.json"))
            self.assertEqual(len(files), 2)
            ids = {json.loads(p.read_text(encoding="utf-8"))["run_id"] for p in files}
            self.assertEqual(len(ids), 2)

    def test_too_few_samples_are_reported_but_not_interpretable(self):
        def one_run(idx):
            return {
                "schema": tch.SCHEMA,
                "run_id": f"run-{idx}",
                "recorded_at": f"2026-12-21T10:0{idx}:00Z",
                "mode": "pipeline",
                "commit": {"sha": f"abc000{idx}", "short": f"abc000{idx}", "branch": "main", "base_commit": ""},
                "selected_suite": "pipeline:full",
                "phases": [tch._make_phase("execution", "gate", 100 * (idx + 1), "PASSED")],
                "total_duration_ms": 100 * (idx + 1),
                "counts_unit": "stages",
                "test_counts": {"PASSED": 1, "FAILED": 0, "NOT_RUN": 0},
                "initial_resources": {"cpu_cores": 8, "mem_total_kib": 16000000, "limits": "bounded"},
                "failures": [],
            }

        for n in (1, 2):
            bucket = tch.summarize_phases([one_run(i) for i in range(n)])["execution"]
            self.assertEqual(bucket["samples"], n)
            self.assertFalse(bucket["interpretable"])
            self.assertIn("TOO_FEW_SAMPLES", bucket["reasons"])
            self.assertIsNotNone(bucket["p50_ms"])
            self.assertIsNotNone(bucket["p95_ms"])

        bucket = tch.summarize_phases([one_run(i) for i in range(3)])["execution"]
        self.assertTrue(bucket["interpretable"])
        self.assertNotIn("TOO_FEW_SAMPLES", bucket["reasons"])

    def test_html_never_mixes_wall_and_accumulated_magnitudes(self):
        with tempfile.TemporaryDirectory() as tmp:
            serial, parallel = self._serial_and_parallel(tmp)
            legacy = json.loads(json.dumps(serial))
            legacy["run_id"] = "legacy-1"
            legacy["recorded_at"] = "2026-12-21T09:00:00Z"
            legacy["wall_duration_ms"] = "UNKNOWN"
            html_text = tch.render_html([legacy, serial, parallel], Path(tmp) / "index.html").read_text(
                encoding="utf-8"
            )
            self.assertIn("Latest Wall / Accumulated Work", html_text)
            self.assertNotIn("Latest Total Time", html_text)
            self.assertNotIn("wallOrAccum", html_text)
            self.assertIn("Blue line: wall time only", html_text)
            self.assertIn("accumulated-only point, not a wall point", html_text)
            self.assertIn("wall UNKNOWN", html_text)

    def test_write_run_identical_rerecord_reuses_existing_id(self):
        with tempfile.TemporaryDirectory() as tmp:
            serial, _ = self._serial_and_parallel(tmp)
            root = Path(tmp) / "target" / "reports"
            self.assertEqual(tch._write_run(dict(serial), root, root, render=False), 0)
            self.assertEqual(tch._write_run(dict(serial), root, root, render=False), 0)
            self.assertEqual(len(list((root / "runs").glob("*.json"))), 1)
            other = json.loads(json.dumps(serial))
            other["wall_duration_ms"] = 999
            self.assertEqual(tch._write_run(other, root, root, render=False), 0)
            self.assertEqual(tch._write_run(dict(other), root, root, render=False), 0)
            self.assertEqual(len(list((root / "runs").glob("*.json"))), 2)
            self.assertEqual(list((root / "runs").glob(".tmp-*.json")), [])

    def test_write_run_parallel_collision_keeps_every_writer(self):
        with tempfile.TemporaryDirectory() as tmp:
            serial, _ = self._serial_and_parallel(tmp)
            root = Path(tmp) / "target" / "reports"
            from concurrent.futures import ThreadPoolExecutor

            def record(wall):
                run = json.loads(json.dumps(serial))
                run["wall_duration_ms"] = wall
                return tch._write_run(run, root, root, render=False)

            with ThreadPoolExecutor(max_workers=8) as pool:
                results = list(pool.map(record, range(1000, 1008)))
            self.assertEqual(results, [0] * 8)
            files = sorted((root / "runs").glob("*.json"))
            self.assertEqual(len(files), 8)
            ids = set()
            for path in files:
                data = json.loads(path.read_text(encoding="utf-8"))
                ids.add(data["run_id"])
                self.assertEqual(tch.validate_run(data), [])
            self.assertEqual(len(ids), 8)
            self.assertEqual(list((root / "runs").glob(".tmp-*.json")), [])

    def test_configuration_unknown_spellings_never_compare_equal(self):
        self.assertEqual(tch._normalize_configuration("unknown"), "UNKNOWN")
        self.assertEqual(tch._normalize_configuration(" Unknown "), "UNKNOWN")

        def keyed(idx, configuration):
            run = _run(1000, at=f"2026-12-21T10:0{idx}:00Z")
            run["initial_resources"] = dict(run["initial_resources"], cpu_governor="performance")
            run["comparability_key"] = {
                "selected_suite": run["selected_suite"],
                "mode": "run",
                "counts_unit": "tests",
                "limits_class": "bounded",
                "cpu_cores": 8,
                "mem_total_kib": 16000000,
                "cpu_governor": "performance",
                "effective_jobs": 2,
                "cache_temperature": "warm",
                "configuration": configuration,
            }
            return run

        comparison = tch.compute_trends([keyed(0, "unknown"), keyed(1, "UNKNOWN")])[1]["baseline_comparison"]
        self.assertEqual(comparison["reason"], "CONFIGURATION_MISMATCH")
        self.assertIsNone(comparison["savings_pct"])

    def test_cpu_governor_is_a_comparability_factor(self):
        with tempfile.TemporaryDirectory() as tmp:
            serial, _ = self._serial_and_parallel(tmp)
            self.assertEqual(serial["comparability_key"]["cpu_governor"], "performance")
            other_gov = json.loads(json.dumps(serial))
            other_gov["run_id"] = "gov-2"
            other_gov["recorded_at"] = "2026-12-21T10:20:00Z"
            other_gov["comparability_key"] = dict(
                other_gov["comparability_key"], cpu_governor="powersave"
            )
            comparison = tch.compute_trends([serial, other_gov])[1]["baseline_comparison"]
            self.assertEqual(comparison["reason"], "CPU_GOVERNOR_MISMATCH")
            self.assertIsNone(comparison["savings_pct"])

    def test_test_affected_emits_known_comparability_factors(self):
        repo = Path(__file__).resolve().parent.parent
        planner = (repo / "scripts" / "test-affected.py").read_text(encoding="utf-8")
        shell = (repo / "scripts" / "test-affected.sh").read_text(encoding="utf-8")
        self.assertIn('"effective_jobs": effective_jobs', planner)
        self.assertIn('"cache_temperature": getattr(args, "cache_temperature", "unknown")', planner)
        self.assertIn('"configuration": getattr(args, "configuration", "UNKNOWN")', planner)
        self.assertIn('--effective-jobs "${MAX_JOBS}"', shell)
        self.assertIn("HODEI_CACHE_TEMPERATURE", shell)
        self.assertIn("HODEI_CONFIGURATION", shell)

    def test_pipeline_kts_declares_cost_comparability_factors(self):
        repo = Path(__file__).resolve().parent.parent
        pipeline = (repo / "pipeline.kts").read_text(encoding="utf-8")
        self.assertIn("costComparabilityFlags", pipeline)
        self.assertIn("--effective-jobs", pipeline)
        self.assertIn("--cache-temperature", pipeline)
        self.assertIn("--configuration", pipeline)
        self.assertIn("HODEI_EFFECTIVE_JOBS", pipeline)


if __name__ == "__main__":
    unittest.main()
