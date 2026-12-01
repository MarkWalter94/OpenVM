"""Guest component tests using temporary guest folders, without desktop APIs."""
import hashlib
import importlib.machinery
import importlib.util
import pathlib
import tempfile
import unittest
import threading
import urllib.error
import urllib.request
from unittest import mock

loader = importlib.machinery.SourceFileLoader('guest_tools', str(pathlib.Path(__file__).with_name('TOOLS.PY')))
spec = importlib.util.spec_from_loader(loader.name, loader)
guest = importlib.util.module_from_spec(spec)
loader.exec_module(guest)

class OpticalMount(unittest.TestCase):
    def test_only_optical_tools_disc_requested_readonly_without_auth_prompt(self):
        import stat
        from types import SimpleNamespace
        with mock.patch.object(guest.pathlib.Path, 'resolve', return_value=pathlib.Path('/dev/sr2')), \
             mock.patch.object(guest.pathlib.Path, 'stat', return_value=SimpleNamespace(st_mode=stat.S_IFBLK)), \
             mock.patch.object(guest.subprocess, 'run') as run:
            guest.mount_tools_cd()
        args, options = run.call_args
        self.assertIn('/org/freedesktop/UDisks2/block_devices/sr2', args[0])
        self.assertIn("{'options': <'ro'>, 'auth.no_user_interaction': <true>}", args[0])
        self.assertEqual(options['timeout'], 8)
        self.assertNotIn('shell', options)

    def test_disks_usb_regular_files_and_missing_labels_never_mount(self):
        import stat
        from types import SimpleNamespace
        for device, mode in [('/dev/sda', stat.S_IFBLK), ('/dev/sdb1', stat.S_IFBLK), ('/dev/sr0', stat.S_IFREG)]:
            with self.subTest(device=device, mode=mode), \
                 mock.patch.object(guest.pathlib.Path, 'resolve', return_value=pathlib.Path(device)), \
                 mock.patch.object(guest.pathlib.Path, 'stat', return_value=SimpleNamespace(st_mode=mode)), \
                 mock.patch.object(guest.subprocess, 'run') as run:
                guest.mount_tools_cd()
                run.assert_not_called()
        with mock.patch.object(guest.pathlib.Path, 'resolve', side_effect=FileNotFoundError), \
             mock.patch.object(guest.subprocess, 'run') as run:
            guest.mount_tools_cd()
            run.assert_not_called()

    def test_unavailable_desktop_or_timeout_does_not_crash_tools(self):
        import stat
        from types import SimpleNamespace
        for error in [FileNotFoundError(), guest.subprocess.TimeoutExpired('gdbus', 8)]:
            with mock.patch.object(guest.pathlib.Path, 'resolve', return_value=pathlib.Path('/dev/sr0')), \
                 mock.patch.object(guest.pathlib.Path, 'stat', return_value=SimpleNamespace(st_mode=stat.S_IFBLK)), \
                 mock.patch.object(guest.subprocess, 'run', side_effect=error):
                guest.mount_tools_cd()

class Files(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.temp.name)
        self.files = guest.GuestFiles(self.root)
    def tearDown(self):
        self.files.clear()
        for fd in self.files.roots.values(): guest.os.close(fd)
        self.temp.cleanup()
    def begin(self, data, name='payload.zip', replace=None):
        request = dict(op='begin', share='inbox', path=[name], size=len(data), sha256=hashlib.sha256(data).hexdigest())
        if replace is not None: request['replace'] = replace
        return self.files.call(request)['transfer']
    def upload(self, data, name='payload.zip', replace=None):
        token = self.begin(data, name, replace)
        self.files.call(dict(op='write', transfer=token, offset=0, data=data.hex()))
        self.files.call(dict(op='commit', transfer=token))
    def test_verified_commit_cancel_and_no_replace(self):
        data = b'payload' * 5000
        token = self.begin(data)
        self.assertFalse((self.root/'inbox/payload.zip').exists())
        self.files.call(dict(op='write', transfer=token, offset=0, data=data.hex()))
        self.files.call(dict(op='commit', transfer=token))
        self.assertEqual((self.root/'inbox/payload.zip').read_bytes(), data)
        # A create-only begin on an existing name is refused before any data.
        with self.assertRaises(guest.FileError) as refused: self.begin(b'new')
        self.assertEqual(refused.exception.code, 'already_exists')
        self.assertEqual(self.files.transfers, {})
        # A name that appears after begin is still never overwritten, and the slot is freed.
        token = self.begin(b'new', 'late.zip')
        (self.root/'inbox/late.zip').write_bytes(b'other')
        self.files.call(dict(op='write', transfer=token, offset=0, data=b'new'.hex()))
        with self.assertRaises(guest.FileError) as refused: self.files.call(dict(op='commit', transfer=token))
        self.assertEqual(refused.exception.code, 'already_exists')
        self.assertEqual(self.files.transfers, {})
        self.assertEqual((self.root/'inbox/late.zip').read_bytes(), b'other')
        self.assertEqual((self.root/'inbox/payload.zip').read_bytes(), data)
        self.assertEqual(sorted(p.name for p in (self.root/'inbox').iterdir()), ['late.zip', 'payload.zip'])
    def test_replace_publishes_atomically(self):
        self.upload(b'old')
        self.upload(b'replacement', replace=True)
        self.assertEqual((self.root/'inbox/payload.zip').read_bytes(), b'replacement')
        self.assertEqual([p.name for p in (self.root/'inbox').iterdir()], ['payload.zip'])
        self.assertEqual(self.files.transfers, {})
    def test_specific_commit_codes_free_the_slot(self):
        token = self.begin(b'abc')
        self.files.call(dict(op='write', transfer=token, offset=0, data='6162'))
        with self.assertRaises(guest.FileError) as refused: self.files.call(dict(op='commit', transfer=token))
        self.assertEqual(refused.exception.code, 'size_mismatch')
        token = self.begin(b'abc')
        self.files.call(dict(op='write', transfer=token, offset=0, data='646566'))
        with self.assertRaises(guest.FileError) as refused: self.files.call(dict(op='commit', transfer=token))
        self.assertEqual(refused.exception.code, 'checksum_mismatch')
        self.assertEqual(self.files.transfers, {})
        self.assertEqual(list((self.root/'inbox').iterdir()), [])
    def test_abandoned_slots_are_reaped(self):
        tokens = [self.begin(b'x', 'f%d' % i) for i in range(guest.MAX_TRANSFERS)]
        with self.assertRaises(guest.FileError) as refused: self.begin(b'x', 'extra')
        self.assertEqual(refused.exception.code, 'transfer_limit')
        self.files.reap(guest.time.monotonic() + guest.TRANSFER_IDLE + 1)
        self.assertEqual(self.files.transfers, {})
        self.assertEqual(list((self.root/'inbox').iterdir()), [])
        self.assertTrue(self.begin(b'x', 'extra') not in tokens)
    def test_orphaned_stages_are_removed_at_start(self):
        # A Tools process killed mid-upload leaves its staging files behind.
        sub = self.root/'inbox'/'build'; sub.mkdir()
        (self.root/'inbox'/'.lightvm-transfer-aa').write_bytes(b'x')
        (sub/'.lightvm-transfer-bb').write_bytes(b'y')
        (self.root/'outbox'/'.lightvm-transfer-cc').write_bytes(b'z')
        (self.root/'inbox'/'.lightvm-transfer-').write_bytes(b'kept')
        (self.root/'inbox'/'report.txt').write_bytes(b'kept')
        outside = pathlib.Path(self.temp.name + '-outside'); outside.mkdir()
        (outside/'.lightvm-transfer-dd').write_bytes(b'kept')
        (self.root/'inbox'/'link').symlink_to(outside, target_is_directory=True)
        try:
            restarted = guest.GuestFiles(self.root)
            for fd in restarted.roots.values(): guest.os.close(fd)
            self.assertEqual(sorted(p.name for p in (self.root/'inbox').iterdir()), ['.lightvm-transfer-', 'build', 'link', 'report.txt'])
            self.assertEqual(list(sub.iterdir()), [])
            self.assertEqual(list((self.root/'outbox').iterdir()), [])
            self.assertTrue((outside/'.lightvm-transfer-dd').exists())
        finally:
            (outside/'.lightvm-transfer-dd').unlink(); outside.rmdir()
    def test_list_reports_name_size_and_kind(self):
        self.upload(b'abc')
        (self.root/'inbox/folder').mkdir()
        entries = self.files.call(dict(op='list', share='inbox', path=[]))['entries']
        self.assertEqual(sorted((e['name'], e['directory'], e['size']) for e in entries if not e['directory']), [('payload.zip', False, 3)])
        self.assertIn('folder', [e['name'] for e in entries if e['directory']])
    def test_bad_hash_and_gap_never_publish(self):
        token = self.begin(b'abc')
        with self.assertRaises(ValueError): self.files.call(dict(op='write', transfer=token, offset=1, data='616263'))
        token = self.begin(b'abc')
        self.files.call(dict(op='write', transfer=token, offset=0, data='646566'))
        with self.assertRaises(ValueError): self.files.call(dict(op='commit', transfer=token))
        self.assertEqual(list((self.root/'inbox').iterdir()), [])
    def test_symlink_and_reserved_paths_refused(self):
        (self.root/'outbox/link').symlink_to(self.root)
        with self.assertRaises(OSError): self.files.call(dict(op='read', share='outbox', path=['link','outside'], offset=0, length=10))
        for name in ('..', 'a/b', 'NUL', 'COM1.txt', 'x:stream', 'trail.'):
            with self.assertRaises(ValueError): guest.components([name])
    def test_streaming_read(self):
        data = b'outbox-data' * 10000
        (self.root/'outbox/output').write_bytes(data)
        result = bytearray()
        while len(result) < len(data):
            r = self.files.call(dict(op='read', share='outbox', path=['output'], offset=len(result), length=16384))
            result.extend(bytes.fromhex(r['data']))
        self.assertEqual(bytes(result), data)

class Images(unittest.TestCase):
    def setUp(self):
        class Desktop:
            data = guest.struct.pack('<4sII', b'LIMG', 101, 99) + b'\x42' * (101 * 99 * 4)
            writes = 0
            def image(self, data=None):
                if data is None: return self.data
                self.data = data
                self.writes += 1
        self.desktop = Desktop()
        self.images = guest.ClipboardImages(self.desktop)
    def test_verified_image_upload_and_stable_capture(self):
        data = self.desktop.data
        token = self.images.call(dict(op='begin', share='clipboard-write', path=['image'], size=len(data), sha256=hashlib.sha256(data).hexdigest()))['transfer']
        for offset in range(0, len(data), 16384):
            self.images.call(dict(op='write', transfer=token, offset=offset, data=data[offset:offset+16384].hex()))
        self.images.call(dict(op='commit', transfer=token))
        self.assertEqual(self.desktop.writes, 1)
        token = self.images.call(dict(op='begin', share='clipboard-read', path=['image'], size=0))['transfer']
        self.desktop.data = b'changed clipboard'
        got = bytearray()
        while True:
            reply = self.images.call(dict(op='read', share=token, path=['image'], offset=len(got), length=16384))
            got.extend(bytes.fromhex(reply['data']))
            if reply['eof']: break
        self.assertEqual(bytes(got), data)
        self.images.call(dict(op='cancel', transfer=token))
        self.assertIsNone(self.images.capture)
    def test_bad_digest_and_disconnect_do_not_replace_clipboard(self):
        data = self.desktop.data
        token = self.images.call(dict(op='begin', share='clipboard-write', path=['image'], size=len(data), sha256='0'*64))['transfer']
        for offset in range(0, len(data), 16384):
            self.images.call(dict(op='write', transfer=token, offset=offset, data=data[offset:offset+16384].hex()))
        with self.assertRaises(ValueError): self.images.call(dict(op='commit', transfer=token))
        self.assertEqual(self.desktop.writes, 0)
        self.images.clear()
        self.assertIsNone(self.images.upload)
    def test_image_dimensions_are_limited(self):
        for width, height in ((0, 1), (8193, 1), (4096, 4096)):
            with self.assertRaises(ValueError): self.images.dimensions(guest.struct.pack('<4sII', b'LIMG', width, height))

class ChannelRetry(unittest.TestCase):
    def run_call(self, op, outcomes):
        channel = guest.Channel({})
        channel.stream = mock.Mock()
        connects = []
        def connect():
            connects.append(1)
            channel.stream = mock.Mock()
        channel.connect = connect
        outcomes = iter(outcomes)
        def receive(stream, progress=None):
            outcome = next(outcomes)
            if isinstance(outcome, tuple):
                if progress is not None: progress['started'] = True
                raise outcome[0]
            if isinstance(outcome, Exception): raise outcome
            return outcome
        with mock.patch.object(guest, 'send'), mock.patch.object(guest, 'receive', receive):
            return channel.call(dict(op=op)), len(connects)
    def test_reused_connection_reconnects_once_before_any_reply(self):
        self.assertEqual(self.run_call('mkdir', [EOFError('closed'), {'result': 'ok'}]), ({'result': 'ok'}, 1))
    def test_partial_reply_is_replayed_only_for_reads(self):
        self.assertEqual(self.run_call('list', [(EOFError('cut'),), {'result': 'entries', 'entries': []}])[1], 1)
        with self.assertRaises(EOFError): self.run_call('commit', [(EOFError('cut'),), {'result': 'ok'}])
    def test_second_failure_is_reported(self):
        with self.assertRaises(EOFError): self.run_call('list', [EOFError('closed'), EOFError('closed')])

class ClockSync(unittest.TestCase):
    HOST = 1798761599000
    def test_drift_within_threshold_is_only_reported(self):
        calls = []
        reply = guest.clock_set(dict(unix_ms=self.HOST, threshold_ms=2000), now_ns=lambda: (self.HOST - 1500) * 1000000, settime=calls.append)
        self.assertEqual(reply, dict(result='clock', drift_ms=-1500, set=False))
        self.assertEqual(calls, [])
    def test_clock_set_beyond_threshold(self):
        calls = []
        reply = guest.clock_set(dict(unix_ms=self.HOST, threshold_ms=2000), now_ns=lambda: (self.HOST - 90000) * 1000000, settime=calls.append)
        self.assertEqual(reply, dict(result='clock', drift_ms=-90000, set=True))
        self.assertEqual(calls, [self.HOST * 1000000])
    def test_without_root_the_drift_is_still_reported(self):
        def denied(_):
            raise PermissionError(1, 'Operation not permitted')
        reply = guest.clock_set(dict(unix_ms=self.HOST, threshold_ms=2000), now_ns=lambda: (self.HOST + 5000) * 1000000, settime=denied)
        self.assertEqual(reply, dict(result='clock', drift_ms=5000, set=False, code='clock_denied'))
    def test_implausible_host_times_are_never_applied(self):
        for command in (dict(unix_ms=0, threshold_ms=2000), dict(unix_ms=self.HOST, threshold_ms=0),
                        dict(unix_ms=True, threshold_ms=2000), dict(unix_ms=str(self.HOST), threshold_ms=2000)):
            with self.subTest(command=command):
                self.assertEqual(guest.clock_set(command, settime=self.fail), dict(result='error', code='clock_invalid'))

class TypeText(unittest.TestCase):
    def test_x11_text_goes_through_stdin_with_newlines_normalized(self):
        with mock.patch.dict(guest.os.environ, {}, clear=True), mock.patch.object(guest.subprocess, 'run') as run:
            self.assertEqual(guest.Desktop.type_text('Caff\u00e8 -n\r\nriga\t\U0001F600'), dict(result='ok'))
        args, options = run.call_args
        self.assertEqual(args[0], ['xdotool', 'type', '--clearmodifiers', '--delay', '8', '--file', '-'])
        self.assertEqual(options['input'], 'Caff\u00e8 -n\nriga\t\U0001F600'.encode())
        self.assertNotIn('shell', options)
    def test_long_x11_text_fits_the_host_deadline(self):
        with mock.patch.dict(guest.os.environ, {}, clear=True), mock.patch.object(guest.subprocess, 'run') as run:
            guest.Desktop.type_text('a' * 1000)
            self.assertEqual(run.call_args[0][0][4], '3')
            guest.Desktop.type_text('a' * 4096)
            self.assertEqual(run.call_args[0][0][4], '0')
    def test_wayland_uses_wtype(self):
        with mock.patch.dict(guest.os.environ, {'WAYLAND_DISPLAY': 'wayland-0'}, clear=True), mock.patch.object(guest.subprocess, 'run') as run:
            guest.Desktop.type_text('x')
        self.assertEqual(run.call_args[0][0], ['wtype', '-'])
    def test_missing_helper_is_unsupported(self):
        with mock.patch.object(guest.subprocess, 'run', side_effect=FileNotFoundError('xdotool')):
            self.assertEqual(guest.Desktop.type_text('x'), dict(result='error', code='unsupported'))
    def test_limits_and_control_characters_are_refused_before_typing(self):
        with mock.patch.object(guest.subprocess, 'run') as run:
            for text in ('', 'a' * 4097, 'a\x1b', 'a\x85', 'a\ud800', None):
                with self.subTest(text=text if text is None else text[:8]):
                    self.assertEqual(guest.Desktop.type_text(text), dict(result='error', code='type_limit'))
            self.assertEqual(guest.Desktop.type_text('\u20ac' * 4096), dict(result='ok'))
            self.assertEqual(guest.Desktop.type_text('\U0001F600' * 4097), dict(result='error', code='type_limit'))
        self.assertEqual(run.call_count, 1)

class WebDAV(unittest.TestCase):
    def test_invalid_paths_are_refused_before_any_host_request(self):
        class Channel:
            def call(self, request):
                raise AssertionError("invalid paths must not reach the host")
        server = guest.http.server.HTTPServer(('127.0.0.1', 0), guest.webdav_handler(Channel(), {'Builds'}))
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            for path in ('/Builds/%2e%2e/escape', '/Builds/a%5cb', '/Unapproved/secret'):
                with self.assertRaises(urllib.error.HTTPError) as error:
                    urllib.request.urlopen('http://127.0.0.1:%d%s' % (server.server_port, path), timeout=2)
                self.assertEqual(error.exception.code, 403)
                error.exception.close()
        finally:
            server.shutdown()
            server.server_close()
            worker.join()

if __name__ == '__main__': unittest.main()
