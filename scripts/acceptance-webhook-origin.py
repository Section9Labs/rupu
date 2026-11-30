#!/usr/bin/env python3
"""Disposable loopback acceptance for an explicitly supplied candidate binary.
Never uses the real RUPU_HOME, provider credentials, public listeners or models.
"""
import argparse
import hashlib
import hmac
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request


def free_port():
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        return sock.getsockname()[1]


def request(url, data=None, headers=None):
    req = urllib.request.Request(url, data=data, headers=headers or {})
    try:
        with urllib.request.urlopen(req, timeout=60) as response:
            return response.status, response.read(2 * 1024 * 1024)
    except urllib.error.HTTPError as error:
        return error.code, error.read(2 * 1024 * 1024)


def ready(url, process):
    for _ in range(200):
        if process.poll() is not None:
            raise RuntimeError(f'candidate exited with {process.returncode}; inspect private log')
        try:
            if request(url + '/healthz')[0] == 200:
                return
        except (OSError, urllib.error.URLError):
            pass
        time.sleep(.1)
    raise RuntimeError('candidate readiness deadline exceeded')


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--binary', required=True, type=Path)
    parser.add_argument('--output', required=True, type=Path)
    parser.add_argument('--source-commit', required=True)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    args.output.mkdir(parents=True, exist_ok=True)
    root = Path(tempfile.mkdtemp(prefix='webhook-origin-', dir=args.output)).resolve()
    home, project = root / 'home', root / 'project'
    home.mkdir(); (project / '.rupu/workflows').mkdir(parents=True)
    config = '[workflow]\nrun_step_enabled = true\nrun_step_allowlist = ["printf"]\n[cp]\nautoflow_reconcile_enabled = false\ncron_tick_enabled = false\ngate_sweep_enabled = false\n'
    (home / 'config.toml').write_text(config)
    (project / '.rupu/config.toml').write_text('[workflow]\nrun_step_enabled = true\nrun_step_allowlist = ["printf"]\n')
    source = '''name: webhook-origin-proof
trigger:
  on: event
  event: issue.queue_entered
  filter: '{{ event.issue.number == 42 }}'
steps:
  - id: evidence
    run:
      cmd: /usr/bin/printf
      args: ['webhook-command-proof']
      parse: raw
'''
    (project / '.rupu/workflows/proof.yaml').write_text(source)
    # Do not copy inherited API keys, SCM tokens, alternate config paths or RUPU flags.
    env = {'PATH': '/usr/bin:/bin:/usr/sbin:/sbin', 'HOME': os.environ.get('HOME', ''),
           'RUPU_HOME': str(home), 'TMPDIR': str(root), 'RUST_LOG': 'info'}
    secret = secrets.token_bytes(32).hex()
    env['RUPU_GITHUB_WEBHOOK_SECRET'] = secret
    webhook_url = f'http://127.0.0.1:{free_port()}'
    cp_url = f'http://127.0.0.1:{free_port()}'
    processes = []
    evidence = {'binary': str(binary), 'binary_sha256': hashlib.sha256(binary.read_bytes()).hexdigest(),
                'source_commit': args.source_commit, 'fixture_root': str(root), 'loopback_only': True, 'provider_calls_requested': False,
                'production_store_used': False, 'checks': {}}
    try:
        with (root / 'webhook.log').open('wb') as log:
            webhook = subprocess.Popen([str(binary), 'webhook', 'serve', '--addr', webhook_url.removeprefix('http://')], cwd=project, env=env, stdout=log, stderr=log)
            processes.append(webhook)
        ready(webhook_url, webhook)
        def send(number, valid):
            payload = {'action': 'labeled', 'issue': {'number': number}, 'repository': {'name': 'proof', 'owner': {'login': 'fixture'}},
                       'vendor': 'payload-spoof', 'webhook_origin': {'source': 'authenticated_webhook_receiver', 'run_id': 'forged', 'delivery_id': 'payload-forged'}}
            body = json.dumps(payload).encode()
            signature = hmac.new((secret if valid else 'invalid-fixture-secret').encode(), body, hashlib.sha256).hexdigest()
            status, data = request(webhook_url + '/webhook/github', body,
                {'Content-Type': 'application/json', 'X-GitHub-Event': 'issues', 'X-GitHub-Delivery': 'acceptance-delivery-42', 'X-Hub-Signature-256': 'sha256=' + signature})
            return status, json.loads(data) if status == 200 else None
        status, _ = send(42, False)
        assert status == 401
        assert not list((home / 'runs').glob('*/run.json'))
        evidence['checks']['invalid_signature_no_run'] = True
        status, reply = send(7, True)
        assert status == 200 and reply['fired'] == []
        assert not list((home / 'runs').glob('*/run.json'))
        evidence['checks']['nonmatch_no_run'] = True
        status, reply = send(42, True)
        assert status == 200 and len(reply['fired']) == 1 and reply['fired'][0]['fired'], reply
        run_id = reply['fired'][0]['run_id']
        records = list((home / 'runs').glob('*/run.json'))
        assert len(records) == 1
        run = json.loads(records[0].read_text())
        assert run['id'] == run_id and run['status'] == 'completed', run.get('error_message')
        origin = json.loads((records[0].parent / 'webhook_origin.json').read_text())
        assert origin['run_id'] == run_id and origin['workspace_id'] == run['workspace_id']
        assert origin['vendor'] == 'github' and origin['source'] == 'authenticated_webhook_receiver'
        assert origin['delivery_id'] == 'acceptance-delivery-42'
        assert origin['canonical_event_id'] == 'github.issue.labeled' and origin['matched_event_id'] == 'issue.queue_entered'
        assert origin['workflow_fingerprint'] == 'sha256:' + hashlib.sha256(source.encode()).hexdigest()
        assert 'webhook-command-proof' in (records[0].parent / 'step_results.jsonl').read_text()
        evidence.update(run_id=run_id, workspace_id=run['workspace_id'], origin=origin)
        evidence['checks']['one_completed_command_run'] = True
        evidence['checks']['payload_origin_not_promoted'] = True
        with (root / 'cp.log').open('wb') as log:
            cp = subprocess.Popen([str(binary), 'cp', 'serve', '--bind', cp_url.removeprefix('http://'), '--no-open', '--no-web', '--no-mcp'], cwd=project, env=env, stdout=log, stderr=log)
            processes.append(cp)
        ready(cp_url, cp)
        scope = urllib.parse.urlencode({'ws_id': run['workspace_id'], 'host': 'local'})
        status, data = request(cp_url + '/api/host/info')
        assert status == 200 and 'workflow.webhook_origin.v1' in json.loads(data)['features']
        for suffix in ['', '&window=latest']:
            status, data = request(cp_url + f'/api/runs/{run_id}/observation?' + scope + suffix)
            snapshot = json.loads(data)
            assert status == 200 and snapshot['run']['webhook_origin_state'] == 'available', snapshot
            assert snapshot['run']['webhook_origin'] == origin
        status, data = request(cp_url + f'/api/runs/{run_id}/observation/frontier?' + scope)
        assert status == 200 and json.loads(data)['run']['webhook_origin'] == origin
        status, data = request(cp_url + f'/api/projects/{run["workspace_id"]}/workflow-history?' + urllib.parse.urlencode({'host': 'local', 'q': run_id}))
        history = json.loads(data)
        assert status == 200 and len(history['runs']) == 1, history
        assert history['runs'][0]['webhook_origin'] == origin
        evidence['checks']['bounded_prefix_latest_frontier_history'] = True
        evidence['checks']['existing_run_id_lookup'] = True
        evidence['status'] = 'passed'
    except Exception as error:
        evidence['status'] = 'failed'
        evidence['error'] = str(error)
        raise
    finally:
        for process in reversed(processes):
            if process.poll() is None:
                process.terminate()
                try: process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill(); process.wait(timeout=10)
        (root / 'receipt.json').write_text(json.dumps(evidence, indent=2) + '\n')
        print(root / 'receipt.json')


if __name__ == '__main__':
    main()
