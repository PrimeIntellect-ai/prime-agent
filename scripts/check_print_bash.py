#!/usr/bin/env python3
"""Actual print-mode exit with a lingering background command (T-0327).

A loopback HTTP gate holds the background process forever. Print mode must
NOT wait for it: the run answers with its final text and exits while the
command is still held, and the exit teardown reaps the process group (the
owned-process sweep proves it). A completion that lands while the run is
otherwise held still steers a wake turn — that lane is covered by the Rust
e2es, not here.
"""
import argparse
import http.server
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import threading

from lifecycle_lib import env_for, digest
from lifecycle_lib import OwnedProcesses, TAG, finish
from check_restore_notice import texts, probe_from

START = 'PRINT_BASH_STARTED='


class Provider(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self):
        super().__init__(('127.0.0.1', 0), Handler)
        self.release = threading.Event()
        self.requests = []
        self.errors = []
        self.released_during_run = False


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_GET(self):
        if self.path != '/background':
            self.send_error(404)
            return
        # The gate never opens while the run lives: a process still waiting
        # here when print exits proves the run did not wait for it.
        if not self.server.release.wait(75):
            self.send_error(504)
            return
        payload = b'BG_DONE'
        self.send_response(200)
        self.send_header('Content-Length', str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def do_POST(self):
        if self.path != '/v1/chat/completions':
            self.send_error(404)
            return
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.server.requests.append(body)
        count = len(self.server.requests)
        offered = {tool['function']['name'] for tool in body.get('tools', [])}
        name = next((n for n in ('python_repl', 'ipython') if n in offered), None)
        if count == 1:
            command = shlex.join(['python3', '-c',
                f"import urllib.request; print(urllib.request.urlopen('http://127.0.0.1:{self.server.server_port}/background', timeout=90).read().decode())"])
            code = 'h = bash(' + repr(command) + ")\nprint('PRINT_BASH_STARTED=' + __import__('json').dumps({'pid': h.pid}))"
        elif count == 2:
            code = None
        else:
            self.server.errors.append('unexpected provider sequence: the run must answer after one turn')
            self.send_error(422)
            return
        if code and name is None:
            self.server.errors.append('no python tool offered')
            self.send_error(422)
            return
        if code:
            delta = {'tool_calls': [{'index': 0, 'id': 'print_bash_' + str(count), 'type': 'function',
                'function': {'name': name, 'arguments': json.dumps({'code': code})}}]}
            reason = 'tool_calls'
        else:
            delta, reason = {'content': 'DONE FAST'}, 'stop'
        def chunk(delta, reason=None):
            return {'id': 'print-bash-fixture', 'object': 'chat.completion.chunk', 'created': 1,
                'model': 'print-bash-fixture', 'choices': [{'index': 0, 'delta': delta, 'finish_reason': reason}]}
        wire = ''.join('data: ' + json.dumps(row) + '\n\n' for row in (
            chunk({'role': 'assistant', **delta}), chunk({}, reason))) + 'data: [DONE]\n\n'
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(wire.encode())))
        self.end_headers()
        self.wfile.write(wire.encode())


def validate(observed):
    assert observed['exited_while_command_held'] is True
    assert observed['request_count'] == 2
    assert observed['final_answer'] == 'DONE FAST'
    assert observed['notice_count'] == 0


def observe(binary, root, observed):
    env = env_for(root)
    env[TAG] = str(root)
    provider = Provider()
    thread = threading.Thread(target=provider.serve_forever, daemon=True)
    thread.start()
    (root / 'agent/settings.json').write_text(json.dumps({'prewarmPythonKernel': False}))
    (root / 'agent/models.json').write_text(json.dumps({'providers': {'fixture': {
        'api': 'openai-completions', 'apiKey': 'fixture-only',
        'baseUrl': f'http://127.0.0.1:{provider.server_port}/v1', 'models': [{
            'id': 'print-bash-fixture', 'name': 'Print bash fixture', 'reasoning': False,
            'contextWindow': 128000, 'maxTokens': 4096}]}}}))
    scope = OwnedProcesses(binary, root, root / 'unused.sock')
    process = None
    events = []
    answers = []
    stderr_path = root / 'stderr.log'
    stderr = stderr_path.open('w')
    try:
        command = [str(binary), '--mode', 'json', '--provider', 'fixture', '--model',
                   'print-bash-fixture', '--session-dir', str(root / 'sessions'), 'Run the print bash fixture.']
        process = subprocess.Popen(command, cwd=root, env=env, stdout=subprocess.PIPE,
            stderr=stderr, text=True, start_new_session=True)
        scope.register(process, command)
        def read_events():
            for line in process.stdout:
                try:
                    event = json.loads(line)
                except ValueError:
                    events.append({'unparsed': line})
                    continue
                events.append(event)
                message = event.get('message', {})
                if event.get('type') == 'message_end' and message.get('role') == 'assistant':
                    answers.append(' '.join(texts(message.get('content'))))
        reader = threading.Thread(target=read_events, daemon=True)
        reader.start()
        # The run must exit while the gate still holds the background
        # command (the old behavior waited it out — T-0327).
        process.wait(timeout=30)
        reader.join(timeout=5)
        assert not reader.is_alive(), 'stdout reader never finished'
        assert process.returncode == 0, process.returncode
        assert not provider.errors, provider.errors
        assert not provider.release.is_set(), 'the gate must never open during the run'
        provider.released_during_run = False
        started = probe_from(provider.requests, START)
        rows = [json.loads(line) for path in (root / 'sessions').rglob('*.jsonl')
                for line in path.read_text().splitlines()]
        notices = [row for row in rows if row.get('type') == 'custom_message'
                   and row.get('customType') == 'async_bash_completion']
        observed.update(exited_while_command_held=True,
            request_count=len(provider.requests), final_answer=answers[-1] if answers else None,
            started_pid=started['pid'], notice_count=len(notices))
        validate(observed)
    finally:
        if process is not None and process.poll() is None:
            process.kill()
            process.wait(timeout=10)
        observed['provider_requests'] = provider.requests
        observed['events'] = events
        observed['answers'] = answers
        finish(scope, None, None, observed)
        provider.release.set()
        stderr.close()
        observed['stderr'] = stderr_path.read_text(errors='replace')[-10000:]
        provider.shutdown()
        provider.server_close()
        thread.join(timeout=2)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--receipt', type=Path, required=True)
    args = parser.parse_args()
    result = {'verified': False, 'scope': __doc__, 'not_verified': [
        'a completion landing while the run is otherwise held (Rust e2e)',
        'inline child background wake (Rust e2e)',
        'late agent-message receipt delivery (Rust regression)', 'prompt/frame content']}
    try:
        assert sys.platform == 'linux'
        with tempfile.TemporaryDirectory(prefix='pa-print-bash-', dir='/tmp') as folder:
            binary = Path(os.environ['PA_RUST_BINARY']).resolve()
            observed = result['run'] = {'binary_sha256': digest(binary)}
            try:
                observe(binary, Path(folder) / 'rust', observed)
                observed['behavior_verified'] = True
            except Exception as error:
                observed['error'] = str(error)
            assert observed.get('behavior_verified') and observed.get('cleanup_verified') \
                and 'error' not in observed, 'actual print bash observation failed'
        result['verified'] = True
    except Exception as error:
        result['error'] = str(error)
    args.receipt.parent.mkdir(parents=True, exist_ok=True)
    args.receipt.write_text(json.dumps(result, ensure_ascii=False, indent=2))
    return 0 if result['verified'] else 1


if __name__ == '__main__':
    sys.exit(main())
