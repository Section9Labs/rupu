from runtime_acceptance_common import validate_name, candidate_identity, sandbox_profile
'Controlled local-provider acceptance: genuine session workers, no external inference.'
import argparse, concurrent.futures, http.server, json, os, pathlib, secrets, signal, socket, subprocess, threading, time, urllib.request, urllib.error, urllib.parse, uuid
ap = argparse.ArgumentParser()
ap.add_argument('--runtime', required=True)
ap.add_argument('--name', required=True)
ap.add_argument('--units', type=int, default=3)
ap.add_argument('--hold', action='store_true')
args = ap.parse_args()
validate_name(args.name)
assert 1 <= args.units <= 1000
root = pathlib.Path('/private/tmp/rupu-c18-controlled-' + args.name)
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
report = {'candidate': candidate_identity(args.runtime), 'qualification': 'Controlled local OpenAI-compatible provider; actual workflow agent transcripts, not external provider or SSO acceptance', 'external_provider_requests': 0, 'cases': cases}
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
        kind = 'tool' if 'C18_TOOL' in user else 'delay' if any((x in user for x in ['C18_DELAY', 'C18_CRASH'])) else 'normal'
        if kind == 'tool' and messages and (messages[-1].get('role') == 'tool'):
            kind = 'normal'
        receipt = {'ordinal': len(requests) + 1, 'scenario': kind, 'path': self.path, 'stream': body.get('stream'), 'tools': [t.get('function', {}).get('name') for t in body.get('tools', [])], 'began': time.monotonic(), 'closed': False, 'peer_closed': False}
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
            if kind == 'tool':
                command = '/bin/sleep 20 & printf "%s %s" "$$" "$!" > fixture-command-pids; wait'
                event({'tool_calls': [{'index': 0, 'id': 'call_c18_wait', 'type': 'function', 'function': {'name': 'bash', 'arguments': json.dumps({'command': command})}}]})
                event({}, 'tool_calls')
            elif kind == 'delay':
                event({'content': 'Controlled response is waiting.'})
                deadline = time.monotonic() + 25
                while time.monotonic() < deadline:
                    time.sleep(0.1)
                    self.wfile.write(b': controlled wait\n\n')
                    self.wfile.flush()
                event({'content': ' Wait ceiling reached.'})
                event({}, 'stop')
            else:
                for part in ['C18 ', 'controlled ', 'stream ', 'completed.']:
                    event({'content': part})
                    time.sleep(0.01)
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
worker = None
try:
    agents = home / 'agents'
    agents.mkdir()
    (agents / 'c18-echo.md').write_text('---\nname: c18-echo\nprovider: fixture\nmodel: c18-model\ntools: []\nmaxTurns: 1\npermissionMode: readonly\n---\nReturn the short controlled acceptance sentence. No tools.\n')
    workflow = {'name': 'c18-controlled-agent-population-' + str(args.units), 'description': 'Controlled local-provider runtime population acceptance, not substantive code review or external inference.', 'max_concurrency': 2, 'steps': [{'id': 'controlled_agents', 'agent': 'c18-echo', 'actions': [], 'for_each': json.dumps(list(range(args.units))), 'max_parallel': 2, 'prompt': 'C18_POPULATION: Acknowledge dispatched operator acceptance unit {{ item }}.'}]}
    (root / 'workflow.yaml').write_text(json.dumps(workflow, indent=2))
    log = (root / 'workflow.log').open('x')
    logs.append(log)
    worker = subprocess.Popen(['/usr/bin/sandbox-exec', '-f', str(root / 'service.sb'), str(runtime), 'workflow', 'run', '--file', str(root / 'workflow.yaml'), '--mode', 'readonly', '--plain'], env=env, cwd=project, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
    processes.append(worker)
    try:
        code = worker.wait(timeout=600 if args.units > 3 else 45)
    except subprocess.TimeoutExpired:
        os.killpg(worker.pid, signal.SIGTERM)
        worker.wait(timeout=15)
        raise
    assert code == 0, ('workflow exit', code)
    transcripts = []
    for path in (home / 'transcripts').glob('*.jsonl'):
        records = [json.loads(line) for line in path.read_text().splitlines() if line.strip()]
        starts = [r.get('data', r) for r in records if r.get('type') == 'run_start']
        ends = [r.get('data', r) for r in records if r.get('type') == 'run_complete']
        messages = [r.get('data', r) for r in records if r.get('type') == 'assistant_message']
        transcripts.append({'path': str(path), 'starts': starts, 'ends': ends, 'assistant_messages': messages, 'bytes': path.stat().st_size})
    assert len(transcripts) == args.units, ('transcript count', len(transcripts))
    assert all((t['ends'] and t['ends'][-1]['status'] == 'ok' for t in transcripts)), transcripts[:1]
    assert all((any((m.get('content') == 'C18 controlled stream completed.' for m in t['assistant_messages'])) for t in transcripts))
    assert len(requests) == args.units, ('provider requests', len(requests))
    runs = [json.loads(p.read_text()) for p in (home / 'runs').glob('*/run.json')]
    run = next((r for r in runs if r.get('workflow_name') == workflow['name']))
    assert run['status'] == 'completed'
    report.update(status='passed', units=args.units, run_id=run['id'], workspace_id=run['workspace_id'], workflow_status=run['status'], transcripts=transcripts, controlled_provider_requests=len(requests), execution_seconds=round(time.monotonic() - started, 3))
    (root / 'result.json').write_text(json.dumps(report, indent=2))
    print(json.dumps({k: v for k, v in report.items() if k not in ['transcripts', 'cases']}, indent=2), flush=True)
    if args.hold:
        cp, endpoint = start_cp(1)
        receipt = {'endpoint': endpoint, 'credential_file': str(root / 'token'), 'home': str(home), 'run_id': run['id'], 'workspace_id': run['workspace_id'], 'stop_sentinel': str(root / 'stop-requested'), 'pid': cp.pid}
        (root / 'receipt.json').write_text(json.dumps(receipt, indent=2))
        print('Read-only population CP ready:', endpoint, flush=True)
        deadline = time.monotonic() + 7200
        while time.monotonic() < deadline and (not (root / 'stop-requested').exists()) and (cp.poll() is None):
            time.sleep(0.5)
except Exception as e:
    report['status'] = 'failed'
    report['error'] = repr(e)
    raise
finally:
    for p in reversed(processes):
        if p is worker:
            try:
                os.killpg(p.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        elif p.poll() is None:
            p.terminate()
        try:
            p.wait(timeout=15)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()
    server.shutdown()
    server.server_close()
    for log in logs:
        log.close()
    report['elapsed_seconds'] = round(time.monotonic() - started, 3)
    report['provider_requests'] = requests
    (root / 'result.json').write_text(json.dumps(report, indent=2))
    print('Population fixture finished:', report['status'], flush=True)
