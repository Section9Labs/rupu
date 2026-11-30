from runtime_acceptance_common import validate_name, candidate_identity, sandbox_profile
'Controlled local-provider acceptance: genuine session workers, no external inference.'
import argparse, concurrent.futures, http.server, json, os, pathlib, secrets, signal, socket, subprocess, threading, time, urllib.request, urllib.error, urllib.parse, uuid
ap = argparse.ArgumentParser()
ap.add_argument('--runtime', required=True)
ap.add_argument('--name', required=True)
args = ap.parse_args()
validate_name(args.name)
root = pathlib.Path('/private/tmp/rupu-c18-delegate-' + args.name)
root.mkdir(mode=448, exist_ok=False)
home = root / '.rupu'
home.mkdir()
project = root / 'project'
project.mkdir()
(project / 'README.md').write_text('Disposable local provider acceptance project. No private source.\n')
requests = []
request_lock = threading.Lock()
cases = []
runtime = pathlib.Path(args.runtime).resolve()
sessions = []
processes = []
logs = []
report = {'candidate': candidate_identity(args.runtime), 'qualification': 'Controlled local OpenAI-compatible provider; actual session/runtime and HTTP/SSE execution, not external provider or SSO acceptance', 'external_provider_requests': 0, 'cases': cases}
started = time.monotonic()

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, *a):
        pass

    def do_GET(self):
        raw = json.dumps({'object': 'list', 'data': [{'id': 'c18-model', 'object': 'model', 'created': 0, 'owned_by': 'fixture'}]}).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get('Content-Length', '0'))))
        messages = body.get('messages', [])
        user = next((m.get('content', '') for m in reversed(messages) if m.get('role') == 'user'), '')
        user = json.dumps(user) if not isinstance(user, str) else user
        kind = 'delegate' if 'C18_DELEGATE' in user else 'delay' if 'C18_CHILD' in user else 'normal'
        if kind == 'delegate' and messages and (messages[-1].get('role') == 'tool'):
            kind = 'normal'
        receipt = {'ordinal': len(requests) + 1, 'scenario': kind, 'marker': user, 'path': self.path, 'stream': body.get('stream'), 'tools': [t.get('function', {}).get('name') for t in body.get('tools', [])], 'began': time.monotonic(), 'closed': False, 'peer_closed': False}
        with request_lock:
            requests.append(receipt)
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Cache-Control', 'no-cache')
        self.send_header('Connection', 'close')
        self.end_headers()
        self.close_connection = True

        def event(delta, finish=None):
            value = {'id': 'chatcmpl-c18-' + str(receipt['ordinal']), 'object': 'chat.completion.chunk', 'created': 0, 'model': 'c18-model', 'choices': [{'index': 0, 'delta': delta, 'finish_reason': finish}]}
            self.wfile.write(('data: ' + json.dumps(value) + '\n\n').encode())
            self.wfile.flush()
        try:
            event({'role': 'assistant'})
            if kind == 'delegate':
                label = 'A' if 'C18_DELEGATE_A' in user else 'B'
                arguments = {'kind': 'subagent', 'name': 'c18-child', 'prompt': 'C18_CHILD_' + label + ': Wait until this bounded child is stopped.', 'wait': True, 'timeout_secs': 300}
                event({'tool_calls': [{'index': 0, 'id': 'call_c18_delegate', 'type': 'function', 'function': {'name': 'dispatch', 'arguments': json.dumps(arguments)}}]})
                event({}, 'tool_calls')
            elif kind == 'delay':
                event({'content': 'Controlled response is waiting.'})
                deadline = time.monotonic() + 60
                while time.monotonic() < deadline:
                    time.sleep(0.1)
                    self.wfile.write(b': controlled wait\n\n')
                    self.wfile.flush()
                event({'content': ' Wait ceiling reached.'})
                event({}, 'stop')
            else:
                for part in ['C18 ', 'controlled ', 'stream ', 'completed.']:
                    event({'content': part})
                    time.sleep(0.15)
                event({}, 'stop')
            self.wfile.write(b'data: [DONE]\n\n')
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError, OSError):
            receipt['peer_closed'] = True
        finally:
            receipt['closed'] = True
            receipt['ended'] = time.monotonic()
server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
server.daemon_threads = True
threading.Thread(target=server.serve_forever, daemon=True).start()
provider = f'http://127.0.0.1:{server.server_port}/v1'
(home / 'config.toml').write_text(f'default_provider = "fixture"\ndefault_model = "c18-model"\n[providers.fixture]\nkind = "openai-compatible"\nbase_url = "{provider}"\ndefault_model = "c18-model"\nstream = true\ntimeout_ms = 30000\nmax_retries = 0\n[[providers.fixture.models]]\nid = "c18-model"\ncontext_window = 32768\nmax_output = 1024\n')
(root / 'auth.json').write_text('{}')
(root / 'auth.json').chmod(384)
token = secrets.token_urlsafe(32)
(root / 'token').write_text(token)
(root / 'token').chmod(384)
profile = sandbox_profile() + '\n(allow network-inbound (local ip "localhost:*"))\n(allow network-outbound (remote ip "localhost:*"))\n'
(root / 'service.sb').write_text(profile)
env = {k: v for k, v in os.environ.items() if k in ['HOME', 'USER', 'LOGNAME', 'LANG', 'TMPDIR']}
env.update(PATH='/usr/bin:/bin:/usr/sbin:/sbin', RUPU_HOME=str(home), RUPU_AUTH_FILE=str(root / 'auth.json'), RUPU_AUTH_BACKEND='file', RUPU_FIXTURE_API_KEY='local-fixture-only-not-a-credential')

def wait_for(fn, seconds=15):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = fn()
        if value:
            return value
        time.sleep(0.05)
    raise TimeoutError('Bounded condition was not observed')

def start_cp(n):
    ready = root / f'ready-{n}.json'
    launch = str(uuid.uuid4())
    log = (root / f'cp-{n}.log').open('x')
    logs.append(log)
    cp = subprocess.Popen(['/usr/bin/sandbox-exec', '-f', str(root / 'service.sb'), str(runtime), 'cp', 'serve', '--bind', '127.0.0.1:0', '--no-open', '--no-mcp', '--token-file', str(root / 'token'), '--ready-file', str(ready), '--launch-id', launch], env=env, cwd=project, stdout=log, stderr=subprocess.STDOUT)
    processes.append(cp)
    wait_for(lambda: ready.exists() if cp.poll() is None else (_ for _ in ()).throw(RuntimeError('CP startup failed')), 10)
    r = json.loads(ready.read_text())
    assert r['pid'] == cp.pid and r['launch_id'] == launch
    return (cp, r['endpoint'])

def api(path, body=None):
    req = urllib.request.Request(endpoint + path, headers={'Authorization': 'Bearer ' + token, 'Content-Type': 'application/json'}, data=None if body is None else json.dumps(body).encode())
    try:
        with urllib.request.urlopen(req, timeout=15) as r:
            return (r.status, json.loads(r.read()))
    except urllib.error.HTTPError as e:
        return (e.code, json.loads(e.read()))

def record(sid):
    return json.loads((home / 'sessions' / sid / 'session.json').read_text())

def start_session(prompt, tools=[]):
    status, value = api('/api/projects/' + ws + '/sessions?host=local', {'prompt': prompt, 'provider': 'fixture', 'model': 'c18-model', 'mode': 'bypass' if tools else 'readonly', 'tools': tools, 'tool_ceiling': tools, 'mcp_tools': [], 'skill_preset': 'none', 'skills': [], 'preload_skills': []})
    assert status == 200, (status, value)
    sid = value['session_id']
    sessions.append(sid)
    r = wait_for(lambda: record(sid) if (home / 'sessions' / sid / 'session.json').exists() and record(sid).get('active_run_id') else None)
    return (sid, r)

def terminal(sid, rid):
    r = record(sid)
    if r.get('active_run_id') == rid:
        return None
    match = next((x for x in r.get('runs', []) if x.get('run_id') == rid), None)
    return {'session': r, 'run': match} if match else None

def capture_sse(path, rid, last=None, one=False):
    query = urllib.parse.urlencode({'path': path, 'run': rid, 'host': 'local'})
    headers = {'Authorization': 'Bearer ' + token}
    if last is not None:
        headers['Last-Event-ID'] = str(last)
    req = urllib.request.Request(endpoint + '/api/transcript/stream?' + query, headers=headers)
    events = []
    current = {}
    with urllib.request.urlopen(req, timeout=12) as response:
        while True:
            raw = response.readline()
            if not raw:
                break
            line = raw.decode().strip()
            if not line:
                if current:
                    events.append(current)
                    if one or current.get('event') == 'end':
                        break
                    current = {}
            elif ':' in line:
                k, v = line.split(':', 1)
                current[k] = v.strip()
    return events

def process(pid):
    return subprocess.run(['/bin/ps', '-p', str(pid), '-o', 'pid=,ppid=,stat=,comm='], capture_output=True, text=True).stdout.strip()

def stopped(pid):
    state = process(pid)
    return not state or state.split()[2].startswith('Z')
try:
    agents = home / 'agents'
    agents.mkdir()
    (agents / 'c18-child.md').write_text('---\nname: c18-child\nprovider: fixture\nmodel: c18-model\ntools: []\nmaxTurns: 1\npermissionMode: readonly\n---\nPerform only the bounded controlled inference acceptance.\n')
    cp, endpoint = start_cp(1)
    status, proj = api('/api/projects?host=local', {'path': str(project)})
    assert status == 200, (status, proj)
    ws = proj.get('id') or proj.get('ws_id')
    parents = {}
    for label in ['A', 'B']:
        sid, record_at_start = start_session('C18_DELEGATE_' + label + ': Dispatch one bounded child and wait for it.', ['dispatch'])
        rid = record_at_start['active_run_id']
        receipt = wait_for(lambda: next((r for r in requests if r['scenario'] == 'delay' and 'C18_CHILD_' + label in r['marker']), None))
        current = record(sid)
        parents[label] = {'session_id': sid, 'run_id': rid, 'worker_pid': current.get('worker_pid'), 'child_provider': receipt}
    first, other = parents['A'], parents['B']
    assert first['worker_pid'] and other['worker_pid'] and first['worker_pid'] != other['worker_pid']
    cancel_began = time.monotonic()
    status, receipt = api('/api/sessions/' + first['session_id'] + '/commands?host=local', {'command': '/cancel', 'expected_run_id': first['run_id']})
    assert status == 200, receipt
    done = wait_for(lambda: terminal(first['session_id'], first['run_id']), 12)
    assert done['run']['status'] == 'aborted', done['run']
    wait_for(lambda: first['child_provider']['peer_closed'], 5)
    assert not stopped(first['worker_pid']), 'Session Stop killed the warm worker'
    assert record(first['session_id']).get('worker_pid') == first['worker_pid']
    assert record(other['session_id']).get('active_run_id') == other['run_id']
    assert not other['child_provider']['peer_closed'], 'Other session child was interrupted'
    events = [json.loads(line) for line in pathlib.Path(done['run']['transcript_path']).read_text().splitlines() if line.strip()]
    results = [e.get('data', e) for e in events if e.get('type') == 'tool_result']
    result = next(r for r in results if r.get('call_id') == 'call_c18_delegate')
    assert result['error'] == 'child_wait_cancelled', result
    wire = result['structured']
    assert wire['schema'] == 'tool.child_wait.v1' and wire['cleanup'] == 'unconfirmed' and wire['children'], wire
    assert all(c.get('handle') and c.get('run_id') for c in wire['children']), wire
    cases.append({'name': 'exact_delegate_wait_stop', 'session_id': first['session_id'], 'run_id': first['run_id'], 'run': done['run'], 'child_wait_result': result, 'provider_peer_closed': True, 'warm_worker_survived': first['worker_pid'], 'unrelated_session_still_active': other['session_id'], 'cancel_ms': round((time.monotonic() - cancel_began) * 1000, 3)})
    status, receipt = api('/api/sessions/' + other['session_id'] + '/commands?host=local', {'command': '/cancel', 'expected_run_id': other['run_id']})
    assert status == 200, receipt
    other_done = wait_for(lambda: terminal(other['session_id'], other['run_id']), 12)
    assert other_done['run']['status'] == 'aborted', other_done['run']
    wait_for(lambda: other['child_provider']['peer_closed'], 5)
    before_recovery = len(requests)
    child_requests_before = sum(r['scenario'] == 'delay' for r in requests)
    status, sent = api('/api/sessions/' + first['session_id'] + '/send?host=local', {'prompt': 'C18_NORMAL: Respond once without restarting any stopped child.', 'skills': []})
    assert status == 200, sent
    recovered = wait_for(lambda: terminal(first['session_id'], sent['run_id']), 12)
    assert recovered['run']['status'] == 'ok', recovered['run']
    assert sum(r['scenario'] == 'delay' for r in requests) == child_requests_before, 'A stopped child was replayed'
    assert len(requests) == before_recovery + 1, 'Recovery made unexpected provider calls'
    assert record(first['session_id']).get('worker_pid') == first['worker_pid']
    cases.append({'name': 'same_worker_recovery_without_child_replay', 'session_id': first['session_id'], 'run': recovered['run'], 'worker_pid': first['worker_pid'], 'new_provider_requests': 1, 'restarted_children': 0})
    report['status'] = 'passed'
except Exception as error:
    report.update(status='failed', error=repr(error))
    raise
finally:
    for sid in sessions:
        try:
            api('/api/sessions/' + sid + '/stop?host=local', {})
        except Exception:
            pass
    for process_handle in reversed(processes):
        if process_handle.poll() is None:
            process_handle.terminate()
            try:
                process_handle.wait(timeout=15)
            except subprocess.TimeoutExpired:
                process_handle.kill()
                process_handle.wait()
    server.shutdown()
    server.server_close()
    for log in logs:
        log.close()
    report['provider_requests'] = requests
    report['elapsed_seconds'] = round(time.monotonic() - started, 3)
    (root / 'result.json').write_text(json.dumps(report, indent=2))
    print(json.dumps({'status': report.get('status'), 'error': report.get('error'), 'cases': [c['name'] for c in cases], 'controlled_provider_requests': len(requests), 'external_provider_requests': 0, 'evidence': str(root)}, indent=2))
