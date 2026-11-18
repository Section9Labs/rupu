"""Real parallel workflow agents exchange directed messages through a local model."""
import argparse
import http.server
import json
import os
from pathlib import Path
import secrets
import signal
import subprocess
import threading
import time
import urllib.error
import urllib.request
import uuid
from runtime_acceptance_common import candidate_identity, sandbox_profile, validate_name

ap = argparse.ArgumentParser()
ap.add_argument('--runtime', required=True)
ap.add_argument('--name', required=True)
ap.add_argument('--hold', action='store_true')
ap.add_argument('--native-gate', action='store_true', help='Wait up to180s for an operator message sent by the native app')
a = ap.parse_args()
validate_name(a.name)
root = Path('/private/tmp/rupu-c18-messages-' + a.name)
root.mkdir(mode=0o700)
home = root / '.rupu'
home.mkdir()
project = root / 'project'
project.mkdir()
(project / 'README.md').write_text('Disposable controlled messaging acceptance.\n')
report = {'candidate': candidate_identity(a.runtime), 'qualification': 'Actual parallel workflow agents, local controlled model, real message API/tool and transcript delivery; not native UI or external inference', 'external_provider_requests': 0}
operator_body = 'Operator asks the exact listener to record the bounded message acceptance.'
agent_body = 'Sender A reports that its bounded local work is ready for listener B.'
requests = []
lock = threading.Lock()
gates = {role: threading.Event() for role in ['sender', 'listener']}
processes = []
logs = []
worker = None
started = time.monotonic()

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    def log_message(self, *args):
        pass
    def do_GET(self):
        payload = json.dumps({'object': 'list', 'data': [{'id': 'c18-model', 'object': 'model', 'owned_by': 'fixture'}]}).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)
    def do_POST(self):
        payload = json.loads(self.rfile.read(int(self.headers.get('Content-Length', '0'))))
        text = json.dumps(payload.get('messages', []))
        role = 'listener' if 'C18_RECEIVER' in text else 'sender'
        with lock:
            turn = sum(r['role'] == role for r in requests) + 1
            receipt = {'role': role, 'turn': turn, 'body': payload, 'path': self.path, 'began': time.monotonic()}
            requests.append(receipt)
        if turn == 1 and not gates[role].wait(180 if a.native_gate else 20):
            self.send_error(504, 'Bounded acceptance gate timed out')
            return
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Connection', 'close')
        self.end_headers()
        self.close_connection = True
        def event(delta, finish=None):
            value = {'id': f'c18-{role}-{turn}', 'object': 'chat.completion.chunk', 'created': 0, 'model': 'c18-model', 'choices': [{'index': 0, 'delta': delta, 'finish_reason': finish}]}
            self.wfile.write(('data: ' + json.dumps(value) + '\n\n').encode())
            self.wfile.flush()
        try:
            event({'role': 'assistant'})
            if turn == 1:
                name, arguments = ('msg.send', {'to': 'role:c18-listener', 'body': agent_body}) if role == 'sender' else ('board.read', {})
                event({'tool_calls': [{'index': 0, 'id': 'call_' + role, 'type': 'function', 'function': {'name': name, 'arguments': json.dumps(arguments)}}]})
                event({}, 'tool_calls')
            else:
                event({'content': 'Both bounded messages were received.' if role == 'listener' else 'The bounded directed message was sent.'})
                event({}, 'stop')
            self.wfile.write(b'data: [DONE]\n\n')
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            receipt['peer_closed'] = True

server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
server.daemon_threads = True
threading.Thread(target=server.serve_forever, daemon=True).start()
(home / 'config.toml').write_text(f'default_provider = "fixture"\ndefault_model = "c18-model"\n[providers.fixture]\nkind = "openai-compatible"\nbase_url = "http://127.0.0.1:{server.server_port}/v1"\ndefault_model = "c18-model"\nstream = true\ntimeout_ms = {210000 if a.native_gate else 30000}\nmax_retries = 0\n[[providers.fixture.models]]\nid = "c18-model"\ncontext_window = 32768\nmax_output = 1024\n')
(root / 'auth.json').write_text('{}')
(root / 'auth.json').chmod(0o600)
token = secrets.token_urlsafe(32)
(root / 'token').write_text(token)
(root / 'token').chmod(0o600)
(root / 'service.sb').write_text(sandbox_profile() + '\n(allow network-inbound (local ip "localhost:*"))\n(allow network-outbound (remote ip "localhost:*"))\n')
env = {key: value for key, value in os.environ.items() if key in ['HOME', 'USER', 'LOGNAME', 'LANG', 'TMPDIR']}
env.update(PATH='/usr/bin:/bin:/usr/sbin:/sbin', RUPU_HOME=str(home), RUPU_AUTH_FILE=str(root / 'auth.json'), RUPU_AUTH_BACKEND='file', RUPU_FIXTURE_API_KEY='local-fixture-only-not-a-credential')

def wait_for(function, seconds=15):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        result = function()
        if result:
            return result
        time.sleep(0.05)
    raise TimeoutError('Bounded acceptance condition not observed')

def api(path, body=None):
    request = urllib.request.Request(endpoint + path, headers={'Authorization': 'Bearer ' + token, 'Content-Type': 'application/json'}, data=None if body is None else json.dumps(body).encode())
    try:
        with urllib.request.urlopen(request, timeout=10) as response:
            return response.status, json.loads(response.read())
    except urllib.error.HTTPError as error:
        return error.code, json.loads(error.read())

try:
    agents = home / 'agents'
    agents.mkdir()
    for role, tool in [('sender', 'msg.send'), ('listener', 'board.read')]:
        (agents / f'c18-{role}.md').write_text(f'---\nname: c18-{role}\nprovider: fixture\nmodel: c18-model\ntools: ["{tool}"]\nmaxTurns: 3\npermissionMode: bypass\n---\nExecute the bounded controlled message test only.\n')
    workflow = {'name': 'c18-actual-directed-messages', 'messaging': True, 'steps': [{'id': 'pair', 'max_parallel': 2, 'parallel': [{'id': 'sender', 'agent': 'c18-sender', 'prompt': 'C18_SENDER: Send the bounded message to listener.'}, {'id': 'listener', 'agent': 'c18-listener', 'prompt': 'C18_RECEIVER: Wait for bounded operator and agent messages.'}]}]}
    (root / 'workflow.yaml').write_text(json.dumps(workflow, indent=2))
    ready = root / 'ready.json'
    launch = str(uuid.uuid4())
    log = (root / 'cp.log').open('x')
    logs.append(log)
    cp = subprocess.Popen(['/usr/bin/sandbox-exec', '-f', str(root / 'service.sb'), a.runtime, 'cp', 'serve', '--bind', '127.0.0.1:0', '--no-open', '--no-mcp', '--token-file', str(root / 'token'), '--ready-file', str(ready), '--launch-id', launch], env=env, cwd=project, stdout=log, stderr=subprocess.STDOUT)
    processes.append(cp)
    wait_for(ready.exists)
    ready_value = json.loads(ready.read_text())
    assert ready_value['pid'] == cp.pid and ready_value['launch_id'] == launch
    endpoint = ready_value['endpoint']
    log = (root / 'workflow.log').open('x')
    logs.append(log)
    worker = subprocess.Popen(['/usr/bin/sandbox-exec', '-f', str(root / 'service.sb'), a.runtime, 'workflow', 'run', '--file', str(root / 'workflow.yaml'), '--mode', 'bypass', '--plain'], env=env, cwd=project, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
    processes.append(worker)
    wait_for(lambda: len(requests) == 2)
    run_path = next((home / 'runs').glob('*/run.json'))
    run = json.loads(run_path.read_text())
    path = '/api/runs/' + run['id'] + '/messages?host=local'
    status, view = api(path)
    assert status == 200, view
    recipient = next(p for p in view['participants'] if p['agent'] == 'c18-listener')
    sender = next(p for p in view['participants'] if p['agent'] == 'c18-sender')
    report.update(run_id=run['id'], workspace_id=run['workspace_id'], initial_view=view)
    if a.native_gate:
        status, created = api('/api/projects/' + run['workspace_id'] + '/sessions?host=local', {'idle': True, 'provider': 'fixture', 'model': 'c18-model', 'mode': 'readonly', 'tools': [], 'tool_ceiling': [], 'mcp_tools': [], 'skill_preset': 'none', 'skills': [], 'preload_skills': []})
        assert status == 200, created
        sid = created['session_id']
        status, association = api('/api/sessions/' + sid + '/workflows?host=local', {'run_id': run['id']})
        assert status == 200 and association['association']['origin'] == 'attached', association
        window = max(1, min(170, min(request['began'] for request in requests) + 175 - time.monotonic()))
        native_ready = {'endpoint': endpoint, 'credential_file': str(root / 'token'), 'session_id': sid, 'run_id': run['id'], 'workspace_id': run['workspace_id'], 'recipient': recipient, 'fixed_message': operator_body, 'deadline_epoch': time.time() + window, 'qualification': 'New idle-session association while actual workflow is active; harness does not send the operator message'}
        (root / 'native-ready.json').write_text(json.dumps(native_ready, indent=2))
        print('Native message barrier ready:', str(root / 'native-ready.json'), flush=True)
        def native_message():
            status, current = api(path)
            assert status == 200
            return next((message for message in current['messages'] if message.get('kind') == 'operator' and message.get('body') == operator_body and message.get('to') == recipient['address']), None)
        sent = wait_for(native_message, window)
        assert sent['delivery']['resolved'] == [recipient['address']], sent
        report.update(native_gate=True, native_session_id=sid, native_association=association, operator_receipt=sent, operator_send_origin='external operator send observed; native origin requires capture-driver evidence; harness performed no message POST')
    else:
        stale_status, stale = api(path, {'to': recipient['address'], 'expected_run_id': 'run_wrong_active_owner', 'body': 'This stale message must not be recorded.'})
        assert stale_status == 409, (stale_status, stale)
        status, sent = api(path, {'to': recipient['address'], 'expected_run_id': recipient['run_id'], 'body': operator_body})
        assert status == 202 and sent['delivery']['resolved'] == [recipient['address']], (status, sent)
        report.update(stale_refusal=stale, operator_receipt=sent)
    gates['sender'].set()
    def agent_message():
        status, value = api(path)
        assert status == 200
        return next((m for m in value['messages'] if m['body'] == agent_body), None)
    actual_agent_message = wait_for(agent_message)
    assert actual_agent_message['from'] == sender['address']
    gates['listener'].set()
    code = worker.wait(timeout=30)
    assert code == 0, code
    assert json.loads(run_path.read_text())['status'] == 'completed'
    status, final = api(path)
    assert status == 200
    operator_message = next(m for m in final['messages'] if m['id'] == sent['id'])
    agent_message = next(m for m in final['messages'] if m['body'] == agent_body)
    for message in [operator_message, agent_message]:
        assert any(seen['by'] == recipient['address'] for seen in message['seen']), message
    listener_requests = [r for r in requests if r['role'] == 'listener']
    assert len(listener_requests) == 2
    second_prompt = json.dumps(listener_requests[1]['body']['messages'])
    assert operator_body in second_prompt and agent_body in second_prompt
    transcripts = []
    for transcript in (home / 'transcripts').glob('*.jsonl'):
        events = [json.loads(line) for line in transcript.read_text().splitlines() if line.strip()]
        messages = [e.get('data', e) for e in events if e.get('type') == 'message']
        transcripts.append({'path': str(transcript), 'messages': messages})
    directions = [m['direction'] for t in transcripts for m in t['messages'] if m['id'] == agent_message['id']]
    assert sorted(directions) == ['received', 'sent'], directions
    received_operator = [m for t in transcripts for m in t['messages'] if m['id'] == operator_message['id'] and m['direction'] == 'received']
    assert len(received_operator) == 1
    assert len(requests) == 4, len(requests)
    report.update(status='passed', final_messages=final, transcripts=transcripts, provider_requests=requests, controlled_provider_requests=len(requests), execution_seconds=round(time.monotonic() - started, 3))
    (root / 'result.json').write_text(json.dumps(report, indent=2))
    if a.hold:
        receipt = {'endpoint': endpoint, 'credential_file': str(root / 'token'), 'home': str(home), 'run_id': run['id'], 'workspace_id': run['workspace_id'], 'stop_sentinel': str(root / 'stop-requested'), 'pid': cp.pid, 'launch_id': launch}
        (root / 'receipt.json').write_text(json.dumps(receipt, indent=2))
        print('Directed message fixture ready:', endpoint, flush=True)
        deadline = time.monotonic() + 7200
        while time.monotonic() < deadline and not (root / 'stop-requested').exists() and cp.poll() is None:
            time.sleep(0.5)
except Exception as error:
    report.update(status='failed', error=repr(error))
    raise
finally:
    for gate in gates.values():
        gate.set()
    for process in reversed(processes):
        if process.poll() is None:
            if process is worker:
                os.killpg(process.pid, signal.SIGTERM)
            else:
                process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
    server.shutdown()
    server.server_close()
    for log in logs:
        log.close()
    report['provider_requests'] = requests
    report['elapsed_seconds'] = round(time.monotonic() - started, 3)
    (root / 'result.json').write_text(json.dumps(report, indent=2))
    print(json.dumps({key: report.get(key) for key in ['status', 'error', 'run_id', 'controlled_provider_requests', 'external_provider_requests', 'elapsed_seconds']}, indent=2))
