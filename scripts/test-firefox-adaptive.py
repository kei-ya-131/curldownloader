"""Isolated Windows Firefox -> real Native Messaging -> portable EXE smoke test.

Only the native host name in the temporary XPI changes. The temporary HKCU
entry never replaces the user's registration. Run with Curl Downloader closed.
"""
import argparse
import contextlib
import ctypes
import hashlib
import http.server
import json
import os
from pathlib import Path
import re
import runpy
import shutil
import subprocess
import tempfile
import threading
import time
import uuid
import winreg
import zipfile

helpers = runpy.run_path(str(Path(__file__).with_name('test-firefox-blob-download.py')))
DATA = b"".join(bytes([n % 251]) * 4096 for n in range(2048))


class Source(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path != '/fixture.bin':
            html = b'<a id="test" href="/fixture.bin" download>Download</a>'
            self.send_response(200)
            self.send_header('Content-Type', 'text/html')
            self.end_headers()
            self.wfile.write(html)
            return
        requested = re.fullmatch(r'bytes=(\d+)-(\d*)', self.headers.get('Range', ''))
        start, end = 0, len(DATA) - 1
        if requested:
            start, end = int(requested[1]), int(requested[2] or end)
        self.send_response(206 if requested else 200)
        if requested:
            self.send_header('Content-Range', f'bytes {start}-{end}/{len(DATA)}')
        self.send_header('Content-Type', 'application/octet-stream')
        self.send_header('Content-Disposition', 'attachment; filename="fixture.bin"')
        self.send_header('Content-Length', str(end - start + 1))
        self.send_header('ETag', '"fixture"')
        self.end_headers()
        track = start < end and 'curl/' in self.headers.get('User-Agent', '').lower() or bool(requested and start < end)
        if track:
            with self.server.lock:
                self.server.active += 1
                self.server.peak = max(self.server.peak, self.server.active)
        try:
            for i in range(start, end + 1, 32768):
                self.wfile.write(DATA[i:min(i + 32768, end + 1)])
                time.sleep(.055 if self.server.slow else .015)
        except (ConnectionError, OSError):
            pass
        finally:
            if track:
                with self.server.lock:
                    self.server.active -= 1

    def log_message(self, *_args):
        pass


def wait_for(predicate, message, timeout=20):
    until = time.monotonic() + timeout
    while time.monotonic() < until:
        value = predicate()
        if value:
            return value
        time.sleep(.1)
    raise RuntimeError(message)


@contextlib.contextmanager
def child(args):
    process = subprocess.Popen(args, creationflags=subprocess.CREATE_NO_WINDOW,
                               stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                               stderr=subprocess.DEVNULL)
    try:
        yield process
    finally:
        if process.poll() is None:
            process.terminate()
        process.wait(timeout=15)


@contextlib.contextmanager
def registration(work, exe, package):
    name = 'curl_downloader_test_' + uuid.uuid4().hex
    manifest = work / (name + '.json')
    manifest.write_text(json.dumps(dict(name=name, description='Local download test',
        path=str(exe), type='stdio', allowed_extensions=['curl-downloader@kinkeil.local'])))
    test_xpi = work / 'test.xpi'
    with zipfile.ZipFile(package) as src, zipfile.ZipFile(test_xpi, 'w') as dst:
        for item in src.namelist():
            data = src.read(item)
            if item == 'native-session.js':
                assert data.count(b"connectNative('curl_downloader')") == 1
                data = data.replace(b"connectNative('curl_downloader')",
                                    f"connectNative('{name}')".encode())
            dst.writestr(item, data)
    path = 'Software\\Mozilla\\NativeMessagingHosts\\' + name
    key = winreg.CreateKey(winreg.HKEY_CURRENT_USER, path)
    try:
        with key:
            winreg.SetValueEx(key, '', 0, winreg.REG_SZ, str(manifest))
        yield test_xpi
    finally:
        winreg.DeleteKey(winreg.HKEY_CURRENT_USER, path)


def capture_window(pid, destination, tab):
    from PIL import ImageGrab
    from ctypes import wintypes
    user = ctypes.windll.user32
    user.SetProcessDPIAware()
    found = []

    @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    def visit(hwnd, unused):
        owner = wintypes.DWORD()
        user.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
        title = ctypes.create_unicode_buffer(128)
        user.GetWindowTextW(hwnd, title, len(title))
        if owner.value == pid and title.value == 'Curl Downloader' and user.IsWindowVisible(hwnd):
            found.append(hwnd)
        return True

    user.EnumWindows(visit, 0)
    assert len(found) == 1, 'Expected one visible isolated desktop window'
    hwnd = found[0]
    time.sleep(.7)
    if tab:
        user.SetForegroundWindow(hwnd)
        time.sleep(.3)
        initial = wintypes.POINT()
        user.GetCursorPos(ctypes.byref(initial))
        location = wintypes.POINT(*tab)
        user.ClientToScreen(hwnd, ctypes.byref(location))
        try:
            user.SetCursorPos(location.x, location.y)
            time.sleep(.4)
            if user.WindowFromPoint(location) != hwnd or user.GetForegroundWindow() != hwnd:
                raise RuntimeError("Test window is not the foreground target")
            user.mouse_event(2, 0, 0, 0, 0)
            user.mouse_event(4, 0, 0, 0, 0)
            time.sleep(.5)
        finally:
            user.SetCursorPos(initial.x, initial.y)
    ImageGrab.grab(window=hwnd).save(destination)


def run(args, work, server):
    kernel = ctypes.windll.kernel32
    kernel.OpenMutexW.restype = ctypes.c_void_p
    mutex = kernel.OpenMutexW(0x100000, False, r'Local\CurlDownloader-GUI-v1')
    if mutex:
        kernel.CloseHandle(ctypes.c_void_p(mutex))
        raise RuntimeError('Close the running Curl Downloader first')
    sid = re.search(rb'S-1-[\d-]+', subprocess.check_output(['whoami.exe', '/user', '/nh'])).group().decode()
    suffix = uuid.uuid4().hex
    os.environ['CURL_DOWNLOADER_PIPE_SUFFIX'] = suffix
    pipe = rf'\\.\pipe\curl-downloader-v1-{suffix}-{sid}'

    def has_pipe():
        return bool(kernel.WaitNamedPipeW(pipe, 1))
    exe = work / 'CurlDownloader.exe'
    shutil.copyfile(args.exe, exe)
    (work / 'portable.flag').touch()
    if args.site_rule:
        (work / 'data').mkdir(exist_ok=True)
        (work / 'data' / 'site-rules.json').write_text(json.dumps({
            '127.0.0.1': {'mode': 'single', 'limit': 1, 'per_second': 1}
        }), encoding='utf8')
    profile = work / 'profile'
    profile.mkdir()
    port = helpers['free_port']()
    prefs = {'marionette.port': port, 'network.proxy.type': 0, 'browser.download.folderList': 2,
             'browser.download.dir': str(work), 'browser.download.useDownloadDir': True,
             'browser.shell.checkDefaultBrowser': False, 'app.update.auto': False,
             'datareporting.policy.dataSubmissionEnabled': False, 'toolkit.telemetry.enabled': False}
    (profile / 'user.js').write_text(''.join(
        f'user_pref({json.dumps(k)}, {json.dumps(v)});\n' for k, v in prefs.items()))
    os.environ['TEMP'] = os.environ['TMP'] = str(work)
    startup = [exe, '--skip-native-registration']
    if not args.screenshot:
        startup.append('--minimized')
    with child(startup) as desktop:
        wait_for(lambda: desktop.poll() is None and has_pipe(), 'Desktop pipe not ready')
        with registration(work, exe, args.xpi) as package, child([
                args.firefox, '--headless', '--no-remote', '--marionette', '--profile', profile]) as firefox:
            client = helpers['Marionette'](port)
            try:
                session = client.command('WebDriver:NewSession')
                print('Firefox', session.get('capabilities', {}).get('browserVersion'), flush=True)
                client.command('Addon:Install', path=str(package), temporary=True)
                time.sleep(1)
                client.command('WebDriver:Navigate', url=f'http://127.0.0.1:{server.server_port}/')
                source = client.command('WebDriver:GetWindowHandle')['value']
                client.script("document.getElementById('test').click();")
                def settings():
                    handles = client.command('WebDriver:GetWindowHandles')
                    if isinstance(handles, dict):
                        handles = handles['value']
                    return next((h for h in handles if h != source), None)
                client.command('WebDriver:SwitchToWindow', handle=wait_for(settings, 'No settings page'))
                wait_for(lambda: client.script("return !!document.getElementById('filename')?.value"),
                         'Settings did not load')
                value = client.script("return document.getElementById('download-mode').value")
                assert value == ('single' if args.site_rule else 'smart'), value
                if args.site_rule:
                    assert client.script("return !document.getElementById('site-rule').hidden")
                client.script("""
                    const mode = document.getElementById('download-mode');
                    if (mode.value !== """ + json.dumps(args.mode) + """) {
                        mode.value = """ + json.dumps(args.mode) + """;
                        mode.dispatchEvent(new Event('change'));
                        document.getElementById('segments').value = '4';
                    }
                    document.getElementById('filename').value = 'native.bin';
                    document.getElementById('target-dir').value = """ + json.dumps(str(work)) + """;
                    document.getElementById('submit-external').click();
                """)
                target = work / 'native.bin'
                if args.screenshot and args.mode != 'fixed':
                    wait_for(lambda: server.peak >= 1, 'Transfer did not start')
                    capture_window(desktop.pid, args.screenshot, args.segment_tab)
                wait_for(target.is_file, 'Firefox did not finish the native download', 40)
                digest = hashlib.sha256(target.read_bytes()).hexdigest()
                assert digest == hashlib.sha256(DATA).hexdigest()
                # File publication precedes the final state commit. Avoid opening
                # the old state during replacement on Windows.
                time.sleep(1)
                state = work / 'data' / 'state.json'
                def completed():
                    try:
                        tasks = json.loads(state.read_text(encoding='utf8'))['tasks']
                    except (FileNotFoundError, PermissionError):
                        # Windows may briefly lock the file during atomic replacement.
                        return None
                    return next((t for t in tasks if t['status'] == 'Completed'), None)
                task = wait_for(completed, 'Missing completed desktop task')
                assert task['mode'] == args.mode, task['mode']
                assert task['requested_segments'] == (1 if args.mode == 'single' else 4)
                assert task['origin'] == 'Firefox'
                if args.site_rule:
                    assert task['explicit_mode'] == (args.mode != 'single')
                    assert json.loads((work / 'data' / 'site-rules.json').read_text())['127.0.0.1']['mode'] == 'single'
                if args.mode == 'fixed':
                    assert task['actual_segments'] == 4 and 1 <= server.peak <= 4
                elif not args.screenshot or args.mode == 'single':
                    assert task['actual_segments'] == 1 and task['traffic']['requests'] == 2
                assert task['traffic']['received'] == len(DATA)
                assert task['traffic']['duplicate'] == 0
                if args.screenshot and args.mode == 'fixed':
                    capture_window(desktop.pid, args.screenshot, args.segment_tab)
                print(f"PASS {task['mode']} peak={server.peak} segments={task['actual_segments']} SHA256={digest}")
            finally:
                with contextlib.suppress(OSError, EOFError, RuntimeError):
                    client.command('Marionette:Quit', flags=['eForceQuit'])
                client.reader.close()
                client.sock.close()
                firefox.wait(timeout=15)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--mode', choices=['smart', 'fixed', 'capped', 'single'], default='fixed')
    parser.add_argument('--site-rule', action='store_true', help='Preconfigure a single-stream rule for the loopback origin')
    parser.add_argument('--screenshot', type=Path, help='Capture the visible test window using Pillow')
    parser.add_argument('--segment-tab', nargs=2, type=int, help='Client coordinates of the segment tab')
    parser.add_argument('--exe', type=Path, required=True)
    parser.add_argument('--xpi', type=Path, required=True)
    parser.add_argument('--firefox', default=r'C:\Program Files\Mozilla Firefox\firefox.exe')
    with tempfile.TemporaryDirectory(prefix='curl-firefox-adaptive-') as temp, \
            http.server.ThreadingHTTPServer(('127.0.0.1', 0), Source) as fixture:
        fixture.active = fixture.peak = 0
        fixture.lock = threading.Lock()
        threading.Thread(target=fixture.serve_forever, daemon=True).start()
        try:
            options = parser.parse_args()
            fixture.slow = bool(options.screenshot and options.mode != 'fixed')
            run(options, Path(temp), fixture)
        finally:
            fixture.shutdown()
