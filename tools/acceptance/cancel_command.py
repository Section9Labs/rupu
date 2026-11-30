from runtime_acceptance_common import validate_name, candidate_identity, sandbox_profile
import argparse, json, os, pathlib, secrets, signal, subprocess, time, urllib.request, urllib.error, uuid
ap = argparse.ArgumentParser()
ap.add_argument('--runtime', required=True)
ap.add_argument('--name', required=True)
a = ap.parse_args()
validate_name(a.name)
root = pathlib.Path('/private/tmp/rupu-c18-command-cancel-' + a.name)
root.mkdir(mode=448, exist_ok=False)
home = root / '.rupu'
home.mkdir()
project = root / 'project'
project.mkdir()
(home / 'config.toml').write_text('[workflow]\nrun_step_enabled = true\nrun_step_allowlist = ["sleep"]\n')
(root / 'auth.json').write_text('{}')
(root / 'auth.json').chmod(384)
profile = sandbox_profile()
(root / 'worker.sb').write_text(profile)
(root / 'cp.sb').write_text(profile + '\n(allow network-inbound (local ip "localhost:*"))\n(allow network-outbound (remote ip "localhost:*"))\n')
(root / 'wait.yaml').write_text(json.dumps({'name': 'c18-bounded-command-cancel', 'steps': [{'id': 'bounded_wait', 'run': {'cmd': '/bin/sleep', 'args': ['20'], 'timeout_seconds': 22}}]}))
env = {k: v for k, v in os.environ.items() if k in ['HOME', 'USER', 'LOGNAME', 'LANG', 'TMPDIR']}
env.update(PATH='/usr/bin:/bin:/usr/sbin:/sbin', RUPU_HOME=str(home), RUPU_AUTH_FILE=str(root / 'auth.json'), RUPU_AUTH_BACKEND='file')
token = secrets.token_urlsafe(32)
(root / 'token').write_text(token)
(root / 'token').chmod(384)
children = []
logs = []
cp = None
worker = None
begun = time.monotonic()
report = {'candidate': candidate_identity(a.runtime), 'qualification': 'Real command workflow cancellation and isolated CP reconnect only; no provider inference', 'provider_requests': 0}

def start_cp(n):
    launch = str(uuid.uuid4())
    ready = root / ('ready-' + str(n) + '.json')
    log = (root / ('cp-' + str(n) + '.log')).open('x')
    logs.append(log)
    p = subprocess.Popen(['/usr/bin/sandbox-exec', '-f', str(root / 'cp.sb'), a.runtime, 'cp', 'serve', '--bind', '127.0.0.1:0', '--no-open', '--no-mcp', '--token-file', str(root / 'token'), '--ready-file', str(ready), '--launch-id', launch], env=env, cwd=project, stdout=log, stderr=subprocess.STDOUT)
    children.append(p)
    deadline = time.monotonic() + 5
    while not ready.exists():
        assert p.poll() is None, 'CP exited'
        assert time.monotonic() < deadline, 'CP readiness timeout'
        time.sleep(0.05)
    r = json.loads(ready.read_text())
    assert r['pid'] == p.pid and r['launch_id'] == launch
    return (p, r['endpoint'])

def request(endpoint, path, body=None):
    req = urllib.request.Request(endpoint + path, headers={'Authorization': 'Bearer ' + token, 'Content-Type': 'application/json'}, data=None if body is None else json.dumps(body).encode())
    try:
        with urllib.request.urlopen(req, timeout=5) as response:
            return (response.status, json.loads(response.read()))
    except urllib.error.HTTPError as e:
        return (e.code, json.loads(e.read()))

def process(pid):
    p = subprocess.run(['/bin/ps', '-p', str(pid), '-o', 'pid=,ppid=,stat=,comm='], capture_output=True, text=True)
    return p.stdout.strip()
try:
    cp, endpoint = start_cp(1)
    log = (root / 'worker.log').open('x')
    logs.append(log)
    worker = subprocess.Popen(['/usr/bin/sandbox-exec', '-f', str(root / 'worker.sb'), a.runtime, 'workflow', 'run', '--file', str(root / 'wait.yaml'), '--mode', 'bypass', '--plain'], env=env, cwd=project, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
    children.append(worker)
    deadline = time.monotonic() + 5
    run = None
    sleep_pid = None
    while time.monotonic() < deadline:
        records = list((home / 'runs').glob('*/run.json'))
        if records:
            run = json.loads(records[0].read_text())
        listing = subprocess.check_output(['/bin/ps', '-axo', 'pid=,ppid=,comm='], text=True)
        rows = [line.split(maxsplit=2) for line in listing.splitlines() if len(line.split(maxsplit=2)) == 3]
        descendants = {worker.pid}
        while True:
            expanded = descendants | {int(row[0]) for row in rows if int(row[1]) in descendants}
            if expanded == descendants:
                break
            descendants = expanded
        found = [int(row[0]) for row in rows if int(row[0]) in descendants and row[2] == '/bin/sleep']
        if run and found:
            sleep_pid = found[0]
            break
        assert worker.poll() is None, 'Worker exited before cancel'
        time.sleep(0.05)
    assert run and sleep_pid, 'Actual running sleep child not observed'
    report.update(run_id=run['id'], worker_pid=worker.pid, command_pid=sleep_pid, command_before_cancel=process(sleep_pid))
    cancel_started = time.monotonic()
    status, response = request(endpoint, '/api/runs/' + run['id'] + '/cancel?host=local', {'reason': 'Bounded disposable command cancellation acceptance'})
    report['cancel_http'] = status
    report['cancel_response_status'] = response.get('run', {}).get('status')
    for _ in range(40):
        if worker.poll() is not None and (not process(sleep_pid)):
            break
        time.sleep(0.05)
    report.update(worker_exit=worker.poll(), command_after_cancel=process(sleep_pid), cancel_observation_ms=round((time.monotonic() - cancel_started) * 1000, 2))
    cp.terminate()
    cp.wait(timeout=3)
    cp, endpoint = start_cp(2)
    status, restored = request(endpoint, '/api/runs/' + run['id'] + '?host=local')
    report.update(reconnect_http=status, reconnect_status=restored.get('run', {}).get('status'), new_cp_pid=cp.pid)
    s, repeated = request(endpoint, '/api/runs/' + run['id'] + '/cancel?host=local', {'reason': 'Duplicate cancel acceptance'})
    report['repeat_cancel_http'] = s
    assert report['cancel_http'] == 200 and report['cancel_response_status'] == 'cancelled', report
    assert report['worker_exit'] is not None and (not report['command_after_cancel']), report
    assert report['reconnect_http'] == 200 and report['reconnect_status'] == 'cancelled' and (report['repeat_cancel_http'] == 409), report
    report['status'] = 'passed'
except Exception as error:
    report['status'] = 'failed'
    report['error'] = repr(error)
    raise
finally:
    for p in reversed(children):
        if p is worker:
            try:
                os.killpg(p.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        elif p.poll() is None:
            p.terminate()
        try:
            p.wait(timeout=2)
        except subprocess.TimeoutExpired:
            if p is worker:
                os.killpg(p.pid, signal.SIGKILL)
            else:
                p.kill()
            p.wait()
    for log in logs:
        log.close()
    report['elapsed_seconds'] = round(time.monotonic() - begun, 3)
    report['owned_process_cleanup'] = all((p.poll() is not None for p in children))
    if report.get('command_pid'):
        for _ in range(20):
            state = process(report['command_pid'])
            if not state or ' Z' in state:
                break
            time.sleep(0.05)
        report['command_after_cleanup'] = process(report['command_pid'])
    (root / 'result.json').write_text(json.dumps(report, indent=2))
    print(json.dumps(report, indent=2))
