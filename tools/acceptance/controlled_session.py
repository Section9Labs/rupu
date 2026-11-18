from runtime_acceptance_common import validate_name, candidate_identity, sandbox_profile
'Controlled local-provider acceptance: genuine session workers, no external inference.'
import argparse, concurrent.futures, http.server, json, os, pathlib, secrets, signal, socket, subprocess, threading, time, urllib.request, urllib.error, urllib.parse, uuid
ap = argparse.ArgumentParser()
ap.add_argument('--runtime', required=True)
ap.add_argument('--name', required=True)
ap.add_argument('--pilot-only', action='store_true')
ap.add_argument('--normal-command-only', action='store_true')
args = ap.parse_args()
validate_name(args.name)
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
                command = '/bin/sleep 20 & printf "%s %s" "$$" "$!" > fixture-command-pids; ' + ('exit 0' if 'C18_TOOL_EXIT' in user else 'wait')
                calls = [{'index': 0, 'id': 'call_c18_wait', 'type': 'function', 'function': {'name': 'bash', 'arguments': json.dumps({'command': command})}}]
                if 'C18_TOOL_REDIRECT' in user:
                    command = '/bin/sleep 20 >/dev/null 2>&1 & printf "%s %s" "$$" "$!" > fixture-command-pids; exit 0'
                    calls[0]['function']['arguments'] = json.dumps({'command': command})
                else:
                    calls.append({'index': 1, 'id': 'call_c18_later', 'type': 'function', 'function': {'name': 'bash', 'arguments': json.dumps({'command': 'printf unexpected > fixture-later-must-not-exist'})}})
                event({'tool_calls': calls})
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

def verify_tool_interruption(run):
    events = [json.loads(line) for line in pathlib.Path(run['transcript_path']).read_text().splitlines() if line.strip()]
    results = [e['data'] for e in events if e['type'] == 'tool_result']
    audit = [e['data'] for e in events if e['type'] == 'tool_audit']
    first = next((e for e in results if e['call_id'] == 'call_c18_wait'))
    later = next((e for e in results if e['call_id'] == 'call_c18_later'))
    assert first.get('error') == 'tool_interrupted_outcome_unknown', first
    assert first['structured'] == {'schema': 'tool.interruption.v1', 'state': 'interrupted', 'side_effects': 'unknown', 'retry': 'operator_review_required'}, first
    assert later['structured']['state'] == 'not_started' and later['structured']['side_effects'] == 'none', later
    assert any((a.get('decision') == 'interrupted:outcome_unknown' for a in audit))
    assert (project / 'fixture-command-pids').exists(), 'Earlier effect was not preserved'
    assert not (project / 'fixture-later-must-not-exist').exists(), 'Later tool was wrongly dispatched'
    return {'results': results, 'audit': audit, 'earlier_marker_preserved': True, 'later_tool_not_dispatched': True}

def process(pid):
    return subprocess.run(['/bin/ps', '-p', str(pid), '-o', 'pid=,ppid=,stat=,comm='], capture_output=True, text=True).stdout.strip()

def stopped(pid):
    state = process(pid)
    return not state or state.split()[2].startswith('Z')
try:
    cp, endpoint = start_cp(1)
    status, proj = api('/api/projects?host=local', {'path': str(project)})
    assert status == 200, (status, proj)
    ws = proj.get('id') or proj.get('ws_id')
    assert ws, proj
    sid, r = start_session('C18_NORMAL: Return the fixed short acceptance sentence. No tools.')
    rid = r['active_run_id']
    path = r['active_transcript_path']
    first = capture_sse(path, rid, one=True)
    last = next((int(e['id']) for e in first if 'id' in e))
    rest = capture_sse(path, rid, last=last)
    done = wait_for(lambda: terminal(sid, rid))
    assert done['run']['status'] == 'ok', done['run']
    assert 'C18 controlled stream completed.' in pathlib.Path(path).read_text()
    ids = [int(e['id']) for e in rest if 'id' in e]
    assert ids and min(ids) > last and (ids == sorted(set(ids)))
    cases.append({'name': 'stream_disconnect_reconnect', 'session_id': sid, 'run_id': rid, 'initial_id': last, 'resumed_events': len(ids), 'run': done['run'], 'events': rest})
    if not args.pilot_only:
        sid, r = start_session('C18_TOOL_REDIRECT: Run a bounded shell that exits with a redirected background child.', ['bash'])
        rid = r['active_run_id']
        marker = project / 'fixture-command-pids'
        wait_for(marker.exists)
        pids = [int(x) for x in marker.read_text().split()]
        done = wait_for(lambda: terminal(sid, rid))
        assert done['run']['status'] == 'ok', done['run']
        cases.append({'name': 'normal_completion_redirected_background_child', 'session_id': sid, 'run_id': rid, 'pids': pids, 'after_completion': [process(p) for p in pids], 'run': done['run']})
        wait_for(lambda: all(stopped(p) for p in pids), 5)
        cases[-1]['after_cleanup_wait'] = [process(p) for p in pids]
        marker.unlink()
    if not args.pilot_only and not args.normal_command_only:
        before = len(requests)
        sid, r = start_session('C18_DELAY: Keep the controlled response open until operator cancellation.')
        rid = r['active_run_id']
        wait_for(lambda: len(requests) > before and requests[-1]['scenario'] == 'delay')
        wrong_status, _ = api('/api/sessions/' + sid + '/commands?host=local', {'command': '/cancel', 'expected_run_id': 'run_not_this_turn'})
        assert wrong_status == 409, wrong_status
        assert not requests[-1]['peer_closed']
        status, result = api('/api/sessions/' + sid + '/commands?host=local', {'command': '/cancel', 'expected_run_id': rid})
        assert status == 200, (status, result)
        done = wait_for(lambda: terminal(sid, rid))
        assert done['run']['status'] == 'aborted', done['run']
        wait_for(lambda: requests[-1]['peer_closed'], 5)
        cases.append({'name': 'delayed_provider_cancel', 'session_id': sid, 'run_id': rid, 'receipt': result, 'run': done['run'], 'provider_peer_closed': True, 'wrong_expected_run_rejected': wrong_status})
        tool_requests_before = len(requests)
        sid, r = start_session('C18_TOOL: Invoke the fixed bounded bash test command once.', ['bash'])
        rid = r['active_run_id']
        marker = project / 'fixture-command-pids'
        wait_for(marker.exists)
        pids = [int(x) for x in marker.read_text().split()]
        assert len(pids) == 2
        before_states = [process(p) for p in pids]
        assert all(before_states)
        status, result = api('/api/sessions/' + sid + '/commands?host=local', {'command': '/cancel', 'expected_run_id': rid})
        assert status == 200, (status, result)
        done = wait_for(lambda: terminal(sid, rid))
        assert done['run']['status'] == 'aborted', done['run']
        wait_for(lambda: all((stopped(p) for p in pids)), 5)
        cases.append({'name': 'tool_cancel', 'session_id': sid, 'run_id': rid, 'pids': pids, 'before': before_states, 'after': [process(p) for p in pids], 'run': done['run'], 'interruption': verify_tool_interruption(done['run'])})
        assert len(requests) == tool_requests_before + 1, 'Another provider request followed tool cancellation'
        marker.unlink()
        tool_requests_before = len(requests)
        sid, r = start_session('C18_TOOL_EXIT: Invoke the bounded command whose shell exits while its untracked child retains output pipes.', ['bash'])
        rid = r['active_run_id']
        wait_for(marker.exists)
        pids = [int(x) for x in marker.read_text().split()]
        assert len(pids) == 2
        wait_for(lambda: stopped(pids[0]))
        assert not stopped(pids[1])
        before_states = [process(p) for p in pids]
        status, result = api('/api/sessions/' + sid + '/commands?host=local', {'command': '/cancel', 'expected_run_id': rid})
        assert status == 200, (status, result)
        done = wait_for(lambda: terminal(sid, rid))
        assert done['run']['status'] == 'aborted', done['run']
        wait_for(lambda: stopped(pids[1]), 5)
        child_stopped = stopped(pids[1])
        cases.append({'name': 'untracked_background_child_cancel', 'session_id': sid, 'run_id': rid, 'pids': pids, 'before': before_states, 'after': [process(p) for p in pids], 'descendant_stopped': child_stopped, 'run': done['run'], 'interruption': verify_tool_interruption(done['run'])})
        api('/api/sessions/' + sid + '/stop?host=local', {})
        assert len(requests) == tool_requests_before + 1, 'Another provider request followed exited-shell tool cancellation'
        marker.unlink()
        tool_requests_before = len(requests)
        sid, r = start_session('C18_TOOL: Invoke the fixed bounded tool while its disposable worker is killed.', ['bash'])
        rid = r['active_run_id']
        wait_for(marker.exists)
        pids = [int(x) for x in marker.read_text().split()]
        assert len(pids) == 2 and all((not stopped(p) for p in pids))
        r = record(sid)
        pid = r.get('active_pid') or r.get('worker_pid')
        assert pid and pid != cp.pid
        command = subprocess.check_output(['/bin/ps', '-p', str(pid), '-o', 'command='], text=True)
        assert sid in command and 'rupu' in command, command
        os.kill(pid, signal.SIGKILL)
        wait_for(lambda: stopped(pid))
        wait_for(lambda: all((stopped(p) for p in pids)), 5)
        assert len(requests) == tool_requests_before + 1
        assert not (project / 'fixture-later-must-not-exist').exists()
        status, observed = api('/api/sessions/' + sid + '?host=local')
        assert status == 200 and observed['status'] == 'failed'
        cases.append({'name': 'tool_worker_abrupt_death_cleans_owned_commands', 'session_id': sid, 'run_id': rid, 'worker_pid': pid, 'command_pids': pids, 'commands_after': [process(p) for p in pids], 'later_tool_not_dispatched': True, 'api': observed})
        sid, r = start_session('C18_CRASH: Keep the controlled response open while its disposable worker is interrupted.')
        rid = r['active_run_id']
        wait_for(lambda: requests[-1]['scenario'] == 'delay')
        r = record(sid)
        pid = r.get('active_pid') or r.get('worker_pid')
        assert pid and pid != cp.pid
        command = subprocess.check_output(['/bin/ps', '-p', str(pid), '-o', 'command='], text=True)
        assert sid in command and 'rupu' in command, command
        os.kill(pid, signal.SIGKILL)
        wait_for(lambda: stopped(pid))
        status, observed = api('/api/sessions/' + sid + '?host=local')
        assert status == 200
        assert observed.get('runtime_observation', {}).get('state') == 'exited', observed
        assert observed['status'] == 'failed', observed
        cases.append({'name': 'worker_crash_observation', 'session_id': sid, 'run_id': rid, 'worker_pid': pid, 'api': observed})
    before_restart = len(requests)
    cp.terminate()
    cp.wait(timeout=15)
    cp, endpoint = start_cp(2)
    restored = []
    for sid in sessions:
        status, value = api('/api/sessions/' + sid + '?host=local')
        assert status == 200
        restored.append({'session_id': sid, 'status': value.get('status'), 'runtime_observation': value.get('runtime_observation'), 'active_run_id': value.get('active_run_id')})
    time.sleep(0.5)
    assert len(requests) == before_restart, 'CP restart unexpectedly invoked provider'
    cases.append({'name': 'cp_relaunch_preserves_sessions_without_provider_replay', 'sessions': restored, 'provider_requests_before': before_restart, 'provider_requests_after': len(requests)})
    if not args.pilot_only and not args.normal_command_only:
        crashed = next((x for x in cases if x['name'] == 'worker_crash_observation'))
        sid = crashed['session_id']
        status, value = api('/api/sessions/' + sid + '/send?host=local', {'prompt': 'C18_NORMAL: Recover this disposable session with one short response.', 'skills': []})
        assert status == 200, (status, value)
        rid = value['run_id']
        assert rid != crashed['run_id']
        done = wait_for(lambda: terminal(sid, rid))
        assert done['run']['status'] == 'ok', done['run']
        old = next((x for x in done['session']['runs'] if x['run_id'] == crashed['run_id']))
        assert old.get('status') in ['error', 'aborted'], old
        cases.append({'name': 'explicit_recovery_turn_after_worker_crash', 'session_id': sid, 'new_run_id': rid, 'recovered_run': done['run'], 'previous_run': old})
    report['status'] = 'passed' if all((c.get('descendant_stopped', True) for c in cases)) else 'failed_background_child_cancel'
except Exception as e:
    report['status'] = 'failed'
    report['error'] = repr(e)
    raise
finally:
    for sid in sessions:
        try:
            api('/api/sessions/' + sid + '/stop?host=local', {})
        except Exception:
            pass
    for p in reversed(processes):
        if p.poll() is None:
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
    print(json.dumps({'status': report.get('status'), 'error': report.get('error'), 'cases': [x['name'] for x in cases], 'elapsed_seconds': report['elapsed_seconds'], 'controlled_provider_requests': len(requests), 'external_provider_requests': 0, 'evidence': str(root)}, indent=2))
