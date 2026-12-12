#!/usr/bin/env python3
"""Deterministic Darwin contracts; Linux mocks are not native runtime evidence."""
import importlib.util
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
from pathlib import Path
import subprocess
import tempfile
import textwrap
import socket
import threading
import sys
sys.dont_write_bytecode = True
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('macos_ffmpeg', ROOT / 'scripts/macos-ffmpeg.py')
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)


def uuid(path):
    name = path.name.split('.')[0][3:]
    return f'12345678-1111-2222-3333-{m.POLICY["libraries"].index(name):012}'


def links(paths):
    return {path.name: dict(uuid=uuid(path), sha256='11' * 32, map_sha256='cc' * 32,
                            members=['xz.o'] if name == 'avcodec' else [])
            for name, path in paths.items()}


class CandidateContracts(unittest.TestCase):
    def test_pinned_download_retries_are_configurable_and_bounded(self):
        def successful_download(*args, **kwargs):
            return Path(args[args.index('-o') + 1]).write_bytes(b'pinned')

        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / 'pinned.tar.xz'
            with patch.dict(m.os.environ, {
                'IRIS_FFMPEG_FETCH_RETRIES': '1',
                'IRIS_FFMPEG_FETCH_RETRY_DELAY_SECONDS': '3',
            }), patch.object(m, 'run', side_effect=successful_download) as run:
                m.download_pinned('https://example.invalid/pinned.tar.xz', output)
            args = run.call_args.args
            self.assertIn('--remove-on-error', args)
            self.assertEqual(args[args.index('--max-filesize') + 1], str(m.MAX_PINNED_DOWNLOAD_BYTES))
            self.assertNotIn('--retry-all-errors', args)
            self.assertEqual(args[args.index('--proto') + 1], '=https')
            self.assertEqual(args[args.index('--proto-redir') + 1], '=https')
            self.assertIn('--tlsv1.2', args)
            self.assertIn('https://example.invalid/pinned.tar.xz', args)
            self.assertGreater(run.call_args.kwargs['seconds'], 0)
            self.assertLessEqual(run.call_args.kwargs['seconds'], m.setting('IRIS_FFMPEG_FETCH_SECONDS', 300))

            with patch.dict(m.os.environ, {'IRIS_FFMPEG_FETCH_RETRIES': '0'}), \
                    patch.object(m, 'run', side_effect=successful_download) as run:
                m.download_pinned('https://example.invalid/pinned.tar.xz', output)
            self.assertNotIn('--retry', run.call_args.args)
            self.assertNotIn('--retry-all-errors', run.call_args.args)
            for name, value in (('IRIS_FFMPEG_FETCH_RETRIES', '-1'),
                                ('IRIS_FFMPEG_FETCH_RETRY_DELAY_SECONDS', '-1')):
                with patch.dict(m.os.environ, {name: value}), self.assertRaises(ValueError):
                    m.download_pinned('https://example.invalid/pinned.tar.xz', output)

    def test_pinned_download_enforces_byte_budget_and_cleans_oversize(self):
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / 'large'

            def oversized(*args, **kwargs):
                Path(args[args.index('-o') + 1]).write_bytes(b'too large')

            with patch.object(m, 'run', side_effect=oversized), self.assertRaisesRegex(ValueError, 'byte budget'):
                m.download_pinned('https://example.invalid/pinned', output, max_bytes=4)
            self.assertFalse(output.exists())

    def test_pinned_download_retry_behavior(self):
        # Real curl, local synthetic bytes only. The runner substitutes HTTP
        # solely for this loopback test; production keeps HTTPS-only options.
        payload = b'synthetic pinned archive'
        for responses in ((403,), (404,), (418,), (429,), (501,), (503, 200),
                          ('disconnect', 200), ('partial', 200),
                          ('partial', 'partial')):
            with self.subTest(responses=responses), tempfile.TemporaryDirectory() as tmp:
                requests = []

                class Handler(BaseHTTPRequestHandler):
                    def do_GET(self):
                        response = responses[min(len(requests), len(responses) - 1)]
                        requests.append(self.path)
                        if response == 'disconnect':
                            self.connection.shutdown(socket.SHUT_RDWR)
                            self.connection.close()
                            return
                        partial = response == 'partial'
                        self.send_response(200 if partial else response)
                        self.send_header('Content-Length', str(len(payload) + (10 if partial else 0)))
                        self.end_headers()
                        self.wfile.write(payload)

                    def log_message(self, *args):
                        pass

                with HTTPServer(('127.0.0.1', 0), Handler) as server:
                    thread = threading.Thread(target=server.serve_forever,
                                              kwargs={'poll_interval': 0.01}, daemon=True)
                    thread.start()
                    real_run = m.run

                    def loopback_run(*args, **kwargs):
                        args = list(args)
                        self.assertEqual(args[args.index('--proto') + 1], '=https')
                        self.assertEqual(args[args.index('--proto-redir') + 1], '=https')
                        args[args.index('--proto') + 1] = '=http'
                        args[args.index('--proto-redir') + 1] = '=http'
                        args[args.index('https://example.invalid/pinned')] = (
                            f'http://127.0.0.1:{server.server_port}/pinned')
                        return real_run(*args, '--noproxy', '*', **kwargs)

                    output = Path(tmp) / 'archive'
                    try:
                        with patch.dict(m.os.environ, {
                            'IRIS_FFMPEG_FETCH_RETRIES': '1',
                            'IRIS_FFMPEG_FETCH_RETRY_DELAY_SECONDS': '3',
                            'IRIS_FFMPEG_FETCH_SECONDS': '5',
                        }), patch.object(m, 'run', side_effect=loopback_run), \
                                patch.object(m, 'time', wraps=m.time) as clock:
                            sleep = clock.sleep
                            sleep.return_value = None
                            if responses[-1] == 200:
                                m.download_pinned('https://example.invalid/pinned', output)
                                self.assertEqual(output.read_bytes(), payload)
                            else:
                                with self.assertRaises(m.CommandFailure):
                                    m.download_pinned('https://example.invalid/pinned', output)
                                self.assertFalse(output.exists())
                            self.assertEqual(len(requests), len(responses))
                            if len(responses) == 2:
                                sleep.assert_called_once_with(3)
                            else:
                                sleep.assert_not_called()
                    finally:
                        server.shutdown()
                        thread.join(timeout=2)
                        self.assertFalse(thread.is_alive())

    def test_pinned_download_deadline_and_cleanup(self):
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / 'partial'
            output.write_bytes(b'incomplete')
            failure = m.CommandFailure('curl', 56, 'connection reset')
            with patch.dict(m.os.environ, {
                'IRIS_FFMPEG_FETCH_RETRIES': '1',
                'IRIS_FFMPEG_FETCH_RETRY_DELAY_SECONDS': '3',
                'IRIS_FFMPEG_FETCH_SECONDS': '5',
            }), patch.object(m, 'run', side_effect=failure) as run, \
                    patch.object(m.time, 'monotonic', side_effect=[0, 0, 4, 5]), \
                    patch.object(m.time, 'sleep') as sleep:
                with self.assertRaisesRegex(ValueError, 'exceeded fetch deadline'):
                    m.download_pinned('https://example.invalid/pinned', output)
                self.assertEqual(run.call_count, 1)
                self.assertEqual(run.call_args.kwargs['seconds'], 5)
                sleep.assert_called_once_with(1)
                self.assertFalse(output.exists())

    def test_pinned_download_non_retryable_failures_and_disabled_retries(self):
        for retries, error in ((0, m.CommandFailure('curl', 56, 'reset')),
                               (1, m.CommandFailure('curl', 60, 'untrusted certificate')),
                               (1, m.CommandFailure('curl', 23, 'write error')),
                               (1, InterruptedError('cancelled'))):
            with self.subTest(retries=retries, error=str(error)), tempfile.TemporaryDirectory() as tmp:
                output = Path(tmp) / 'partial'
                output.write_bytes(b'incomplete')
                with patch.dict(m.os.environ, {'IRIS_FFMPEG_FETCH_RETRIES': str(retries)}), \
                        patch.object(m, 'run', side_effect=error) as run:
                    with self.assertRaises(type(error)):
                        m.download_pinned('https://example.invalid/pinned', output)
                    self.assertEqual(run.call_count, 1)
                    self.assertFalse(output.exists())

    def test_command_cancellation_is_not_an_optional_comparison_failure(self):
        for error in (InterruptedError('TERM'), KeyboardInterrupt(), m.subprocess.TimeoutExpired('synthetic', 1)):
            with self.subTest(error=type(error).__name__), patch.object(m.subprocess, 'Popen') as popen, \
                    patch.object(m.os, 'killpg') as kill:
                process = popen.return_value
                process.pid = 123
                process.wait.side_effect = [error, 0]
                with self.assertRaises(ValueError if isinstance(error, m.subprocess.TimeoutExpired) else type(error)):
                    m.run('synthetic')
                kill.assert_called_once_with(123, m.signal.SIGKILL)
                self.assertEqual(process.wait.call_count, 2)

    def test_shared_pin_and_signature_refusal(self):
        self.assertEqual(m.POLICY, json.loads((ROOT / 'packaging/linux/ffmpeg.json').read_text()))
        self.assertEqual(m.MACOS_POLICY['platform'], 'macOS')
        self.assertEqual(m.MACOS_POLICY['source']['sha256'], m.POLICY['sha256'])
        self.assertNotIn('system_packages', m.MACOS_POLICY['source'])
        self.assertNotIn('system_sonames', m.MACOS_POLICY['source'])
        fingerprint = m.POLICY['fingerprint']
        valid = f'[GNUPG:] VALIDSIG {fingerprint} 2026-01-01 1 0 4 0 1 10 00 {fingerprint}\n'
        m.common.signature(valid)
        m.common.signature(valid.replace(fingerprint, 'A' * 40, 1))
        for bad in ('', valid + valid, valid.replace(fingerprint, 'A' * 40),
                    valid + '[GNUPG:] BADSIG bad\n', valid + '[GNUPG:] EXPKEYSIG expired\n'):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                m.common.signature(bad)

    def test_generated_and_native_configuration_refusal(self):
        config = '\n'.join(f'#define CONFIG_{k} {v}' for k, v in
                           dict(GPL=0, VERSION3=0, NONFREE=0, SHARED=1, STATIC=0,
                                PIC=1, ZLIB=1, BZLIB=1, LZMA=1, ICONV=1).items())
        codecs = '\n'.join(f'#define CONFIG_{k} 1' for k in m.POLICY['required_decoders'])
        m.generated_config(config, codecs)
        for line in config.splitlines():
            with self.subTest(line=line), self.assertRaises(ValueError):
                m.generated_config(config.replace(line, ''), codecs)
        with self.assertRaises(ValueError):
            m.generated_config(config.replace('CONFIG_GPL 0', 'CONFIG_GPL 1'), codecs)
        with self.assertRaises(ValueError):
            m.generated_config(config, codecs.replace('CONFIG_PNG_DECODER 1', 'CONFIG_PNG_DECODER 0'))
        flags = ' '.join(m.POLICY['configure_flags'])
        self.assertEqual(m.selected_flags('--prefix=/private --libdir=/private/lib ' + flags),
                         m.POLICY['configure_flags'])
        for bad in (flags + ' --enable-gpl', flags.replace('--enable-lzma', '--disable-lzma')):
            with self.assertRaises(ValueError):
                m.selected_flags(bad)

    def test_liblzma_pin_and_signature_identity(self):
        self.assertEqual(m.LZMA['version'], '5.8.4')
        self.assertEqual(m.LZMA['url'], 'https://github.com/tukaani-project/xz/releases/download/v5.8.4/xz-5.8.4.tar.xz')
        self.assertEqual(m.LZMA['sha256'], '4ce24038fd4221e0d13bc1a2de7a4db56e90b92b3bf75321f6c14be73f65de4b')
        self.assertEqual(m.LZMA['signature_url'], m.LZMA['url'] + '.sig')
        self.assertEqual(m.LZMA['key_url'], 'https://github.com/Larhzu.gpg')
        self.assertEqual(m.LZMA['fingerprint'], '3690C240CE51B4670D30AD1C38EE757D69184620')
        self.assertEqual(m.LZMA['license'], dict(scope='liblzma', spdx='0BSD', metadata_file='COPYING',
                         file='COPYING.0BSD', sha256='0b01625d853911cd0e2e088dcfb743261034a091bb379246cb25a14cc4c74bf1'))
        primary = m.LZMA['fingerprint']
        valid = f'[GNUPG:] VALIDSIG {"A" * 40} 2026-01-01 1 0 4 0 1 10 00 {primary}\n'
        self.assertEqual(m.lzma_signature(valid)['primary_fingerprint'], primary)
        for bad in ('', valid + valid, valid.replace(primary, 'B' * 40),
                    valid + '[GNUPG:] BADSIG bad\n', valid + '[GNUPG:] EXPKEYSIG expired\n',
                    valid + '[GNUPG:] REVKEYSIG revoked\n'):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                m.lzma_signature(bad)

    def test_liblzma_build_contract_and_fail_closed_inputs(self):
        # Synthetic bytes test orchestration only; no upstream signature/native claims.
        for failure in (None, 'archive', 'key', 'signature', 'license', 'metadata', 'spdx', 'dylib'):
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as tmp:
                work = Path(tmp).resolve()
                docs = work / 'docs'
                docs.mkdir()
                archive = docs / 'xz-source.tar.xz'
                license = docs / 'xz-COPYING.0BSD'
                archive.write_text('synthetic archive')
                license.write_text('synthetic license')
                pin = dict(m.LZMA, sha256=m.digest(archive), license=dict(m.LZMA['license'], sha256=m.digest(license)))
                primary = pin['fingerprint']
                calls = []

                def run(*args, **kwargs):
                    args = tuple(str(a) for a in args)
                    calls.append(args)
                    if args[0] == 'curl':
                        downloaded = Path(args[args.index('-o') + 1])
                        downloaded.write_text('corrupt' if failure == 'archive' and downloaded == archive
                                              else 'synthetic archive' if downloaded == archive else 'synthetic')
                    if '--list-keys' in args:
                        return f"{'sub' if failure == 'key' else 'pub'}:-:255:22:x::::::\nfpr:::::::::{primary}:"
                    if '--verify' in args:
                        return '' if failure == 'signature' else f'[GNUPG:] VALIDSIG {primary} 2026-01-01 1 0 4 0 1 10 00 {primary}'
                    if args[0] == 'tar':
                        source = work / f"xz-{pin['version']}"
                        source.mkdir()
                        (source / 'COPYING').write_text('unknown' if failure == 'metadata' else
                                                       'liblzma is under the BSD Zero Clause License (0BSD).')
                        (source / 'COPYING.0BSD').write_text('corrupt' if failure == 'license' else 'synthetic license')
                    if args[:2] == ('cmake', '--install'):
                        prefix = work / 'liblzma'
                        (prefix / 'lib').mkdir(parents=True)
                        (prefix / 'include').mkdir()
                        (prefix / 'lib/liblzma.a').write_text('static')
                        (prefix / 'include/lzma.h').write_text('header')
                        if failure == 'dylib':
                            (prefix / 'lib/liblzma.dylib').touch()
                    return 'cmake version test'

                if failure == 'spdx':
                    pin['license']['spdx'] = 'unknown'
                with patch.object(m, 'LZMA', pin), patch.object(m, 'run', side_effect=run):
                    if failure:
                        with self.assertRaises(ValueError):
                            m.build_lzma(work, work / 'sdk', {'CC': 'clang'}, docs)
                        if failure != 'dylib':
                            self.assertFalse(any(c[0] == 'cmake' for c in calls))
                        if failure in ('archive', 'key', 'signature'):
                            self.assertFalse(any(c[0] == 'tar' for c in calls))
                        continue
                    prefix = m.build_lzma(work, work / 'sdk', {'CC': 'clang'}, docs)
                configure = next(c for c in calls if c[:2] == ('cmake', '-S'))
                for flag in ('-DBUILD_SHARED_LIBS=OFF', '-DCMAKE_POSITION_INDEPENDENT_CODE=ON',
                             '-DBUILD_TESTING=OFF', '-DXZ_NLS=OFF', '-DXZ_DOC=OFF',
                             '-DXZ_TOOL_XZ=OFF', '-DXZ_TOOL_XZDEC=OFF', '-DXZ_TOOL_LZMADEC=OFF',
                             '-DXZ_TOOL_LZMAINFO=OFF', '-DXZ_TOOL_SCRIPTS=OFF', '-DCMAKE_INSTALL_LIBDIR=lib'):
                    self.assertIn(flag, configure)
                self.assertIn(f'-DCMAKE_INSTALL_PREFIX={prefix}', configure)
                install = next(c for c in calls if c[:2] == ('cmake', '--install'))
                self.assertEqual(install[-2:], ('--component', 'liblzma_Development'))
                evidence = json.loads((docs / 'liblzma-build.json').read_text())
                self.assertTrue(evidence['signature']['verified'])
                self.assertEqual(evidence['static_archive_sha256'], m.digest(prefix / 'lib/liblzma.a'))
                self.assertEqual(evidence['cmake'], 'cmake version test')

    def test_link_map_checks_archive_target_members_and_strip_identity(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            target = root / 'libavcodec/libavcodec.62.dylib'
            target.parent.mkdir()
            target.touch()
            installed = root / 'libavcodec.62.1.2.dylib'
            installed.write_bytes(b'stripped')
            archive = root / 'liblzma.a'
            archive.write_bytes(b'archive')
            (root / 'liblzma-build.json').write_text(json.dumps(dict(static_archive_sha256=m.digest(archive))))
            link_map = target.with_suffix('.dylib.map')
            text = (f'# Path: {target}\n# Arch: arm64\n# Object files:\n[  0] linker synthesized\n'
                    f'[  1] libavcodec/a.o\n[  2] {archive}(xz.c.o)\n# Sections:\n')

            def collect(ids=None):
                with patch.object(m, 'run', return_value='xz.c.o'), \
                        patch.object(m, 'link_uuid', side_effect=ids or uuid):
                    return m.collect_links(root, {'avcodec': installed}, archive, root, 'arm64')

            with self.assertRaisesRegex(ValueError, 'missing FFmpeg link'):
                collect()
            for old, new in ((str(target), target.name), ('# Sections:', ''), ('[  2]', '[  3]'),
                             (str(archive), '/other/liblzma.a'), ('xz.c.o', 'unknown.o'), ('arm64', 'x86_64'),
                             ('(xz.c.o)', ''), ('# Object files:', '# Symbols:')):
                link_map.write_text(text.replace(old, new))
                with self.assertRaises(ValueError):
                    collect()
            link_map.write_text(text)
            with self.assertRaisesRegex(ValueError, 'installed dylib differs'):
                collect(['original', 'different'])
            self.assertEqual(collect()['links'][installed.name]['members'], ['xz.c.o'])

    def test_static_lzma_provenance_binds_all_staged_dylibs(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            codec, resample = root / 'libavcodec.62.dylib', root / 'libswresample.5.dylib'
            codec.write_bytes(b'synthetic final codec bytes')
            resample.write_bytes(b'synthetic final resampler bytes')
            archive = 'ab' * 32
            paths = {'avcodec': codec, 'swresample': resample}
            manifest = dict(
                liblzma=dict(source=m.LZMA, static_archive_sha256=archive, links=links(paths)),
                # `libraries` is the pre-signing build identity; `staged_libraries`
                # is the hash of the bytes actually shipped and reported.
                libraries={p.name: '11' * 32 for p in paths.values()},
                staged_libraries={codec.name: m.digest(codec), resample.name: m.digest(resample)})
            deps = {codec: (['/usr/lib/libz.1.dylib'], [], '@loader_path/' + codec.name),
                    resample: (['/usr/lib/libz.1.dylib'], [], '@loader_path/' + resample.name)}

            def verify(arg_paths=None, arg_manifest=None, arg_deps=None, expected=None):
                with patch.object(m, 'macho', side_effect=lambda path: (arg_deps or deps)[path]), \
                        patch.object(m, 'link_uuid', side_effect=uuid):
                    if expected:
                        with self.assertRaisesRegex(ValueError, expected):
                            m.static_lzma_libraries(arg_paths or paths, arg_manifest or manifest)
                    else:
                        return m.static_lzma_libraries(arg_paths or paths, arg_manifest or manifest)

            result = verify()
            expected = {codec.name: dict(sha256=m.digest(codec), source_sha256=m.LZMA['sha256'],
                                         static_archive_sha256=archive),
                        resample.name: dict(sha256=m.digest(resample))}
            self.assertEqual(result, expected)
            self.assertNotIn(str(root), json.dumps(result))
            self.assertNotIn('symbols', json.dumps(result))

            verify(arg_paths={'avcodec': codec},
                   expected='unexpected static liblzma dylib coverage set')
            bad = json.loads(json.dumps(manifest))
            bad['liblzma']['static_archive_sha256'] = 'unreviewed archive hash'
            verify(arg_manifest=bad, expected='static liblzma build provenance')
            bad = json.loads(json.dumps(manifest))
            bad['liblzma']['source'] = dict(m.LZMA, sha256='ee' * 64)
            verify(arg_manifest=bad, expected='static liblzma build provenance')
            for field, value, reason in [('uuid', '00000000-1111-2222-3333-444444444444', 'UUID mismatch'),
                                         ('sha256', 'bb' * 32, 'invalid link map binding'),
                                         ('members', [], 'no linked static'),
                                         ('members', ['/private/x.o'], 'invalid link map members')]:
                bad = json.loads(json.dumps(manifest))
                bad['liblzma']['links'][codec.name][field] = value
                verify(arg_manifest=bad, expected=reason)
            del bad['liblzma']['links'][resample.name]
            verify(arg_manifest=bad, expected='incomplete link map')
            dynamic = dict(deps)
            dynamic[codec] = (['/usr/lib/liblzma.5.dylib'], [], '@loader_path/' + codec.name)
            verify(arg_deps=dynamic, expected='dynamic liblzma dependency')
            original = codec.read_bytes()
            try:
                codec.write_bytes(original + b'tampered after evidence')
                verify(expected='static liblzma dylib bytes changed')
            finally:
                codec.write_bytes(original)
            self.assertEqual(verify(), expected)

    def test_check_report_binds_complete_build_provenance_and_refuses_changed_record(self):
        with tempfile.TemporaryDirectory() as tmp:
            app = Path(tmp) / 'Iris.app'
            docs = app / 'Contents/Resources/ffmpeg'
            frameworks = app / 'Contents/Frameworks'
            macos = app / 'Contents/MacOS'
            docs.mkdir(parents=True)
            frameworks.mkdir()
            macos.mkdir()
            (macos / 'Iris').write_text('synthetic executable')
            (docs / 'source.tar.xz').write_text('synthetic source')
            (docs / 'signature.status').write_text('synthetic signature')
            (docs / 'config.h').write_text('synthetic generated config')
            (docs / 'config_components.h').write_text('synthetic generated codecs')
            for name, relative, _ in m.common.RUST_NOTICES:
                (docs / name).write_bytes((ROOT / relative).read_bytes())
            paths = {name: frameworks / f'lib{name}.62.dylib' for name in m.POLICY['libraries']}
            for path in paths.values():
                path.write_bytes(b'synthetic staged dylib')
            evidence = dict(source=m.LZMA, signature=dict(verified=True),
                            license_metadata_sha256='ab' * 64,
                            static_archive_sha256='cd' * 32)
            record = dict(evidence, cmake='cmake version test', links=links(paths))
            (docs / 'liblzma-build.json').write_text(json.dumps(record, indent=2))
            manifest = dict(policy=m.MACOS_POLICY, signature_verified=True, tools={}, liblzma=record,
                            enabled_codecs=[],
                            documents={p.name: m.digest(p) for p in docs.iterdir()},
                            libraries={p.name: '11' * 32 for p in paths.values()},
                            staged_libraries={p.name: m.digest(p) for p in paths.values()})
            (docs / 'manifest.json').write_text(json.dumps(manifest))
            pin = dict(m.POLICY, sha256=m.digest(docs / 'source.tar.xz'))

            def checked():
                with patch.object(m, 'POLICY', pin), patch.object(m, 'run', return_value='synthetic sha'), \
                        patch.object(m, 'macho', side_effect=lambda path: (
                            ['/usr/lib/libz.1.dylib'], [], '@loader_path/' + path.name)), \
                        patch.object(m, 'closure', return_value=[(macos / 'Iris', 'dep', paths['avcodec'])]), \
                        patch.object(m, 'generated_config', return_value=[]), \
                        patch.object(m.common, 'signature'), \
                        patch.object(m, 'link_uuid', side_effect=uuid), \
                        patch.object(m, 'lzma_evidence', return_value=evidence), \
                        patch.object(m, 'runtime', return_value=[]):
                    return m.check(app, Path(tmp) / 'sdk')

            report = checked()
            self.assertEqual(report['static_libraries'], {
                path.name: dict(sha256=manifest['staged_libraries'][path.name],
                                source_sha256=m.LZMA['sha256'],
                                static_archive_sha256='cd' * 32) if path == paths['avcodec']
                else dict(sha256=m.digest(path)) for path in paths.values()})
            record['static_archive_sha256'] = 'ff' * 32
            (docs / 'liblzma-build.json').write_text(json.dumps(record, indent=2))
            stored = json.loads((docs / 'manifest.json').read_text())
            stored['documents']['liblzma-build.json'] = m.digest(docs / 'liblzma-build.json')
            (docs / 'manifest.json').write_text(json.dumps(stored))
            with self.assertRaisesRegex(ValueError, 'staged liblzma build record differs from manifest'):
                checked()

    def test_candidate_rejects_ambient_liblzma_and_dynamic_edge(self):
        with patch.dict(m.os.environ, dict(CPATH='/opt/homebrew/include', LIBRARY_PATH='/opt/homebrew/lib',
                        CFLAGS='ambient', LDFLAGS='ambient', PKG_CONFIG_PATH='ambient',
                        PKG_CONFIG_LIBDIR='ambient', PKG_CONFIG_SYSROOT_DIR='ambient',
                        CMAKE_PREFIX_PATH='ambient', CPPFLAGS='ambient')):
            env = m.candidate_env(Path('/sdk'), '/clang')
        self.assertEqual(env['CFLAGS'], '-isysroot /sdk')
        self.assertEqual(env['LDFLAGS'], '-isysroot /sdk')
        for key in ('CPATH', 'LIBRARY_PATH', 'CMAKE_PREFIX_PATH', 'PKG_CONFIG_SYSROOT_DIR', 'CPPFLAGS'):
            self.assertNotIn(key, env)
        self.assertEqual(env['PKG_CONFIG_LIBDIR'], '')
        self.assertEqual(env['PKG_CONFIG_PATH'], '')
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            exe = root / 'Iris'
            exe.touch()
            with patch.object(m, 'macho', return_value=(['/usr/lib/liblzma.5.dylib'], [], None)):
                with self.assertRaisesRegex(ValueError, 'statically linked'):
                    m.closure(exe, [], root / 'sdk')

    def test_ffmpeg_build_uses_only_pinned_liblzma_prefix(self):
        class Configured(Exception):
            pass
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp).resolve()
            lzma, sdk = work / 'liblzma', work / 'sdk'
            seen = []

            def run(*args, **kwargs):
                seen.append(args)
                if args[0] == 'curl':
                    Path(args[args.index('-o') + 1]).write_bytes(b'synthetic pinned input')
                    return ''
                if args[:2] == ('xcrun', '-f'):
                    return '/clang'
                if args[:2] == ('pkg-config', '--modversion'):
                    return m.LZMA['version']
                if args[:2] == ('pkg-config', '--variable=libdir'):
                    return str(lzma / 'lib')
                if '--list-keys' in args:
                    return f"fpr:::::::::{m.POLICY['fingerprint']}:"
                if '--verify' in args:
                    fp = m.POLICY['fingerprint']
                    return f'[GNUPG:] VALIDSIG {fp} 2026-01-01 1 0 4 0 1 10 00 {fp}'
                if args[0] == './configure':
                    self.assertEqual(list(args[3:]), m.POLICY['configure_flags'])
                    env = kwargs['env']
                    self.assertEqual(m.shlex.split(env['CFLAGS']), ['-isysroot', str(sdk), '-I' + str(lzma / 'include')])
                    self.assertEqual(m.shlex.split(env['LDFLAGS']), ['-isysroot', str(sdk), '-L' + str(lzma / 'lib'), '-liconv'])
                    for key in ('PKG_CONFIG_PATH', 'PKG_CONFIG_LIBDIR'):
                        self.assertEqual(env[key], str(lzma / 'lib/pkgconfig'))
                    raise Configured()
                return ''

            with patch.object(m, 'build_lzma', return_value=lzma), patch.object(m, 'digest', return_value=m.POLICY['sha256']), \
                    patch.object(m, 'run', side_effect=run), self.assertRaises(Configured):
                m.build(work / 'candidate', sdk)
            probe = next(c for c in seen if c[0] == '/clang')
            self.assertIn(lzma / 'lib/liblzma.a', probe)
            self.assertNotIn('-llzma', probe)

    def test_candidate_failure_cleans_all_scratch_and_writes_bounded_json(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            app = root / 'dist/macos/Iris.app'
            output = root / 'audit/candidate.json'

            def failed_build(prefix, sdk):
                prefix.mkdir()
                (prefix / 'source.tar.xz').write_text('temporary')
                (prefix.parent / 'cargo').mkdir()
                app.mkdir(parents=True)
                raise ValueError('synthetic prerequisite failure')

            with patch.object(m, 'ROOT', root), patch.object(m.sys, 'platform', 'darwin'), \
                    patch.object(m, 'run', return_value=str(root / 'sdk')), \
                    patch.object(m, 'build', side_effect=failed_build), \
                    patch.object(m, 'parse_preview', return_value={}), \
                    patch.dict(m.REDACTIONS), self.assertRaisesRegex(ValueError, 'synthetic'):
                m.validate(output)
            self.assertFalse(app.parent.exists())
            self.assertFalse((root / 'target/macos-runtime-validation').exists())
            self.assertEqual(json.loads(output.read_text())['status'], 'failed')
            self.assertLessEqual(output.stat().st_size, 266240)

    def test_load_commands_exclude_id_include_weak_and_rpaths(self):
        text = '''example:
Load command 0
          cmd LC_ID_DYLIB
         name @rpath/liba.1.dylib (offset 24)
Load command 1
          cmd LC_LOAD_WEAK_DYLIB
         name @rpath/libb.1.dylib (offset 24)
Load command 2
          cmd LC_RPATH
         path @loader_path/../Frameworks (offset 12)
'''
        with patch.object(m, 'run', return_value=text):
            self.assertEqual(m.macho(Path('liba')), (['@rpath/libb.1.dylib'],
                             ['@loader_path/../Frameworks'], '@rpath/liba.1.dylib'))
        with patch.object(m, 'run', return_value=text.replace('LC_LOAD_WEAK_DYLIB', 'LC_UNKNOWN_DYLIB')):
            with self.assertRaises(ValueError):
                m.macho(Path('liba'))

    def test_system_matches_exact_install_name_not_filename(self):
        with tempfile.TemporaryDirectory() as tmp:
            sdk = Path(tmp)
            # Stub filename differs from the versioned install name it provides.
            stub = sdk / 'usr/lib/libz.tbd'
            stub.parent.mkdir(parents=True)
            stub.write_text("install-name: /usr/lib/libz.1.dylib\n")
            record = m.system(Path('/usr/lib/libz.1.dylib'), sdk)
            self.assertEqual(record['sdk_stub'], 'usr/lib/libz.tbd')
            self.assertEqual(record['sdk_stub_sha256'], m.digest(stub))
            self.assertIsNone(m.system(Path('/opt/homebrew/lib/libz.1.dylib'), sdk))
            with self.assertRaises(ValueError):
                m.system(Path('/usr/lib/libunknown.dylib'), sdk)
            stub.write_text('# install-name: /usr/lib/libz.1.dylib\n')
            with self.assertRaises(ValueError):
                m.system(Path('/usr/lib/libz.1.dylib'), sdk)

    def test_system_prefers_exact_sdk_stub_over_sanitizer_alias(self):
        with tempfile.TemporaryDirectory() as tmp:
            sdk = Path(tmp)
            libdir = sdk / 'usr/lib'
            libdir.mkdir(parents=True)
            canonical = libdir / 'libSystem.B.tbd'
            sanitizer = libdir / 'libSystem.B_asan.tbd'
            install = 'install-name: /usr/lib/libSystem.B.dylib\n'
            sanitizer.write_text(install)
            canonical.write_text(install)

            record = m.system(Path('/usr/lib/libSystem.B.dylib'), sdk)

            self.assertEqual(record['sdk_stub'], 'usr/lib/libSystem.B.tbd')
            self.assertEqual(record['sdk_stub_sha256'], m.digest(canonical))

            canonical.unlink()
            with self.assertRaisesRegex(ValueError, 'no matching SDK stub'):
                m.system(Path('/usr/lib/libSystem.B.dylib'), sdk)

    def test_system_framework_stub_and_ambiguous_or_missing_fail_closed(self):
        with tempfile.TemporaryDirectory() as tmp:
            sdk = Path(tmp)
            framework = sdk / 'System/Library/Frameworks/CoreFoundation.framework'
            versioned = framework / 'Versions/A'
            versioned.mkdir(parents=True)
            install = ('/System/Library/Frameworks/CoreFoundation.framework/'
                       'Versions/A/CoreFoundation')
            stub = framework / 'CoreFoundation.tbd'
            stub.write_text(f"install-name: {install}\n")
            record = m.system(Path(install), sdk)
            self.assertEqual(record['sdk_stub'],
                             'System/Library/Frameworks/CoreFoundation.framework/CoreFoundation.tbd')
            self.assertEqual(record['sdk_stub_sha256'], m.digest(stub))
            # A second stub claiming the same install name is ambiguous.
            duplicate = versioned / 'CoreFoundation.tbd'
            duplicate.write_text(f"install-name: {install}\n")
            with self.assertRaisesRegex(ValueError, 'ambiguous') as caught:
                m.system(Path(install), sdk)
            self.assertIn(install, str(caught.exception))
            self.assertIn('CoreFoundation.tbd', str(caught.exception))
            self.assertIn('Versions/A/CoreFoundation.tbd', str(caught.exception))
            self.assertNotIn(str(sdk), str(caught.exception))
            duplicate.unlink()
            with self.assertRaises(ValueError):
                m.system(Path('/System/Library/Frameworks/Missing.framework/Versions/A/Missing'), sdk)
            self.assertIsNone(m.system(Path('/opt/homebrew/lib/libz.1.dylib'), sdk))

    def test_loader_executable_and_inherited_runpaths_with_cycle(self):
        with tempfile.TemporaryDirectory() as tmp:
            # closure resolves its loader paths; mock keys must match on macOS,
            # where TemporaryDirectory may live behind /var -> /private/var.
            root = Path(tmp).resolve()
            exe, a, b = root / 'MacOS/Iris', root / 'Frameworks/liba.dylib', root / 'Frameworks/libb.dylib'
            for path in (exe, a, b):
                path.parent.mkdir(exist_ok=True)
                path.touch()
            graph = {exe: (['@rpath/liba.dylib'], ['@executable_path/../Frameworks'], None),
                     a: (['@rpath/libb.dylib'], [], None),
                     b: (['@loader_path/liba.dylib'], [], None)}
            with patch.object(m, 'macho', side_effect=graph.__getitem__):
                edges = m.closure(exe, [a, b], root / 'sdk')
                self.assertEqual([e[2] for e in edges], [a, b, a])
                b.unlink()
                with self.assertRaisesRegex(ValueError, 'unresolved'):
                    m.closure(exe, [a, b], root / 'sdk')

    def test_missing_tokens_external_first_match_and_basename_collision_fail(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            exe, a, other = root / 'Iris', root / 'one/liba.dylib', root / 'two/liba.dylib'
            for path in (exe, a, other):
                path.parent.mkdir(exist_ok=True)
                path.touch()
            with patch.object(m, 'macho', return_value=(['@rpath/missing.dylib'], [], None)):
                with self.assertRaisesRegex(ValueError, 'unresolved'):
                    m.closure(exe, [a], root / 'sdk')
            graph = {exe: (['@rpath/liba.dylib'], [str(other.parent), str(a.parent)], None)}
            with patch.object(m, 'macho', side_effect=graph.__getitem__):
                with self.assertRaisesRegex(ValueError, 'outside exact'):
                    m.closure(exe, [a], root / 'sdk')
            graph = {exe: ([str(a), str(other)], [], None), a: ([str(a)], [], None), other: ([str(other)], [], None)}
            with patch.object(m, 'macho', side_effect=graph.__getitem__):
                with self.assertRaisesRegex(ValueError, 'basename collision'):
                    m.closure(exe, [a, other], root / 'sdk')

    def test_library_inventory_rejects_extra_dylibs_and_static_archives(self):
        with tempfile.TemporaryDirectory() as tmp:
            prefix = Path(tmp)
            libdir = prefix / 'lib'
            libdir.mkdir()
            for name in m.POLICY['libraries']:
                real = libdir / f'lib{name}.1.2.3.dylib'
                real.touch()
                (libdir / f'lib{name}.dylib').symlink_to(real.name)
            self.assertEqual(set(m.libraries(prefix)), set(m.POLICY['libraries']))
            extra = libdir / 'libunexpected.1.dylib'
            extra.touch()
            with self.assertRaisesRegex(ValueError, 'unknown candidate dylib'):
                m.libraries(prefix)
            extra.unlink()
            (libdir / 'libavcodec.a').touch()
            with self.assertRaisesRegex(ValueError, 'unexpected static candidate'):
                m.libraries(prefix)

    def test_runtime_uses_staged_functions_and_refuses_license_abi_flags(self):
        class Function:
            def __init__(self, value):
                self.value = value
            def __call__(self):
                return self.value
        class Library:
            def __getattr__(self, name):
                return Function(values[name.rsplit('_', 1)[1]])
        values = dict(configuration=' '.join(m.POLICY['configure_flags']).encode(),
                      license=b'LGPL version 2.1 or later', version=(62 << 16) | (28 << 8) | 103)
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'libavcodec.62.dylib'
            path.touch()
            with patch.object(m.ctypes, 'CDLL', return_value=Library()) as cdll:
                self.assertEqual(m.runtime({'avcodec': path})[0]['version'], [62, 28, 103])
                cdll.assert_called_once_with(str(path))
                for key, bad in (('license', b'GPL'), ('version', 0), ('configuration', b'--enable-gpl')):
                    good = values[key]
                    values[key] = bad
                    with self.subTest(key=key), self.assertRaises(ValueError):
                        m.runtime({'avcodec': path})
                    values[key] = good

    def test_runtime_identity_queries_a_fresh_process_and_validates_records(self):
        expected = {f'lib{name}.1.2.3.dylib': f'{i:02x}' * 32
                    for i, name in enumerate(m.POLICY['libraries'], 1)}
        records = [dict(library=name, sha256=sha, configuration=list(m.POLICY['configure_flags']),
                        license='LGPL version 2.1 or later',
                        version=m.POLICY['avcodec_version'] if name.startswith('libavcodec.') else [1, 2, 3])
                   for name, sha in expected.items()]
        prefix = Path('/tmp/pinned runtime prefix')
        answer = m.subprocess.CompletedProcess([], 0, json.dumps(records), '')

        def query(output=answer):
            if isinstance(output, BaseException):
                return patch.object(m.subprocess, 'run', side_effect=output)
            return patch.object(m.subprocess, 'run', return_value=output)

        with query() as run:
            got = m.runtime_identity(prefix)
        self.assertEqual(got, records)
        self.assertEqual({r['library']: r['sha256'] for r in got}, expected)
        self.assertEqual(run.call_args.args[0], [sys.executable,
                         str(ROOT / 'scripts/macos-ffmpeg.py'), 'runtime-identity', str(prefix)])
        self.assertTrue(run.call_args.kwargs['capture_output'])

        candidate = [dict(r, version=m.common.candidate_policy()['avcodec_version'])
                     if r['library'].startswith('libavcodec.') else r for r in records]
        with query(m.subprocess.CompletedProcess([], 0, json.dumps(candidate), '')) as run:
            self.assertEqual(m.runtime_identity(prefix, candidate=True), candidate)
            self.assertEqual(run.call_args.args[0][-1], '--candidate')
            with self.assertRaisesRegex(ValueError, 'unexpected avcodec ABI'):
                m.runtime_identity(prefix)
        with query(), self.assertRaisesRegex(ValueError, 'unexpected avcodec ABI'):
            m.runtime_identity(prefix, candidate=True)

        bad_outputs = [json.dumps(value) for value in (
            {}, records[:-1], records + records[:1],
            [{k: v for k, v in record.items() if k != 'version'} for record in records],
            [dict(record, extra=True) for record in records],
            [dict(record, library=record['library'], sha256='zz' * 32) for record in records],
            [dict(record, library='libunexpected.1.dylib') for record in records],
            [dict(record, configuration=['--enable-gpl']) for record in records],
            [dict(record, license='GPL') for record in records],
            [dict(record, version=[1]) for record in records],
            records[:1] + [dict(records[1], library=records[0]['library'])] + records[2:],
        )] + ['', json.dumps(records) + ' trailing']
        for output in bad_outputs:
            with self.subTest(output=output[:60]), query(m.subprocess.CompletedProcess([], 0, output, '')):
                with self.assertRaises(ValueError):
                    m.runtime_identity(prefix)
        failure = m.subprocess.CalledProcessError(1, ['python3'], output='', stderr='dylib load failed')
        with query(failure), self.assertRaisesRegex(ValueError, 'python3 failed: dylib load failed'):
            m.runtime_identity(prefix)

    def test_runtime_identity_cli_rejects_unexpected_arguments(self):
        script = ROOT / 'scripts/macos-ffmpeg.py'
        for args in (['runtime-identity'], ['runtime-identity', 'a', 'b'], ['prepare'], ['unknown']):
            with self.subTest(args=args):
                result = m.subprocess.run([sys.executable, str(script), *args],
                                          capture_output=True, text=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, '')
                self.assertIn('expected prepare PREFIX', result.stderr)

    def test_build_manifest_strictly_binds_fresh_runtime_records(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp).resolve()
            sdk = work / 'sdk'
            expected = {f'lib{name}.1.2.3.dylib': m.POLICY['sha256'] for name in m.POLICY['libraries']}
            records = [dict(library=name, sha256=sha, configuration=list(m.POLICY['configure_flags']),
                            license='LGPL version 2.1 or later',
                            version=m.POLICY['avcodec_version'] if name.startswith('libavcodec.') else [1, 2, 3])
                       for name, sha in expected.items()]

            def fake_lzma(work, sdk, env, docs):
                lzma = work / 'liblzma'
                (lzma / 'lib').mkdir(parents=True, exist_ok=True)
                (lzma / 'lib/liblzma.a').write_bytes(b'static')
                (docs / 'liblzma-build.json').write_text(json.dumps(dict(
                    static_archive_sha256=m.digest(lzma / 'lib/liblzma.a'))))
                return lzma

            def fake_fetch(url, output):
                output.write_bytes(b'synthetic')

            def fake_run(*args, **kwargs):
                if args[0] == 'uname':
                    return 'arm64'
                if args[0] == 'ar':
                    return 'xz.o'
                if args[0] == 'otool':
                    return 'cmd LC_UUID\n uuid ' + uuid(args[-1])
                if args[0] == 'make':
                    source = kwargs['cwd']
                    self.assertEqual(args[1:5], ('-f', 'Makefile', '-f', 'iris-maps.mk'))
                    flags = (source / args[4]).read_text().splitlines()
                    for name in m.POLICY['libraries']:
                        self.assertIn(f'{name}LINK_SO_ARGS += -Wl,-map,$@.map', flags)
                        target = source / f'lib{name}/lib{name}.1.dylib'
                        target.parent.mkdir(exist_ok=True)
                        target.touch()
                        member = f'[  2] {work}/liblzma/lib/liblzma.a[1](xz.o)\n' if name == 'avcodec' else ''
                        target.with_suffix('.dylib.map').write_text(
                            f'# Path: {target.relative_to(source)}\n# Arch: arm64\n# Object files:\n'
                            f'[  0] linker synthesized\n[  1] lib{name}/first.o\n{member}# Sections:\n')
                if '--version' in args:
                    return 'clang version 17'
                if args[:2] == ('xcrun', '-f'):
                    return '/clang'
                if args[:2] == ('pkg-config', '--modversion'):
                    return m.LZMA['version']
                if args[:2] == ('pkg-config', '--variable=libdir'):
                    return str(work / 'liblzma/lib')
                if '--list-keys' in args:
                    return f"fpr:::::::::{m.POLICY['fingerprint']}:"
                if '--verify' in args:
                    fp = m.POLICY['fingerprint']
                    return f'[GNUPG:] VALIDSIG {fp} 2026-01-01 1 0 4 0 1 10 00 {fp}'
                if args[0] == './configure':
                    out = Path(args[1].split('=', 1)[1])
                    libdir = out / 'lib'
                    libdir.mkdir(parents=True)
                    for name in expected:
                        (libdir / name).touch()
                        (libdir / f'lib{name.split(".")[0][3:]}.dylib').symlink_to(name)
                    source = kwargs['cwd']
                    (source / 'ffbuild').mkdir(parents=True, exist_ok=True)
                    config = dict(GPL=0, VERSION3=0, NONFREE=0, SHARED=1, STATIC=0,
                                  PIC=1, ZLIB=1, BZLIB=1, LZMA=1, ICONV=1)
                    (source / 'config.h').write_text(''.join(
                        f'#define CONFIG_{key} {value}\n' for key, value in config.items()))
                    (source / 'config_components.h').write_text(''.join(
                        f'#define CONFIG_{decoder} 1\n' for decoder in m.POLICY['required_decoders']))
                    (source / 'ffbuild/config.mak').write_text('# synthetic\n')
                    (source / 'COPYING.LGPLv2.1').write_text('synthetic LGPL\n')
                return ''

            prefix = work / 'candidate'
            answer = m.subprocess.CompletedProcess([], 0, json.dumps(records), '')

            def build(target, payload, *, candidate=False):
                policy = m.common.candidate_policy() if candidate else m.POLICY
                with patch.object(m, 'build_lzma', side_effect=fake_lzma), \
                        patch.object(m, 'download_pinned', side_effect=fake_fetch), \
                        patch.object(m, 'run', side_effect=fake_run), \
                        patch.object(m, 'digest', return_value=policy['sha256']), \
                        patch.object(m, 'closure'), \
                        patch.object(m.subprocess, 'run',
                                     return_value=m.subprocess.CompletedProcess([], 0, payload, '')) as query:
                    m.build(target, sdk, candidate=candidate)
                return query

            query = build(prefix, json.dumps(records))
            docs = prefix / 'share/iris-ffmpeg'
            manifest = json.loads((docs / 'manifest.json').read_text())
            self.assertEqual(manifest['runtime'], records)
            inventory = manifest['liblzma']['links']
            self.assertEqual({n for n, r in inventory.items() if r['members']}, {'libavcodec.1.2.3.dylib'})
            self.assertNotIn(str(work), json.dumps(inventory))
            self.assertEqual({r['library']: r['sha256'] for r in manifest['runtime']}, expected)
            self.assertEqual(manifest['libraries'], expected)
            self.assertEqual(manifest['documents'], {p.name: m.POLICY['sha256']
                             for p in docs.iterdir() if p.name != 'manifest.json'})
            self.assertNotIn('manifest.json', manifest['documents'])
            query.assert_called_once()
            self.assertEqual(query.call_args.args[0][-2:], ['runtime-identity', str(prefix)])

            mismatched = [dict(records[0], sha256='00' * 32)] + records[1:]
            for label, payload in (('mismatch', json.dumps(mismatched)),
                                   ('malformed', json.dumps(records[:-1]))):
                with self.subTest(label=label):
                    m.shutil.rmtree(work / 'gnupg')
                    target = work / f'candidate-{label}'
                    with self.assertRaisesRegex(ValueError, 'malformed runtime identity|runtime identity does not match'):
                        build(target, payload)
                    self.assertFalse((target / 'share/iris-ffmpeg/manifest.json').exists())

        with tempfile.TemporaryDirectory() as tmp:
            # The same builder and native checks choose the candidate only when explicit.
            work = Path(tmp).resolve()
            sdk = work / 'sdk'
            policy = m.common.candidate_policy()
            rows = [dict(r, sha256=policy['sha256'], version=policy['avcodec_version']
                         if r['library'].startswith('libavcodec.') else r['version']) for r in records]
            prefix = work / 'runtime'
            query = build(prefix, json.dumps(rows), candidate=True)
            query.assert_called_once()
            self.assertEqual(query.call_args.args[0][-3:], ['runtime-identity', str(prefix), '--candidate'])
            manifest = json.loads((prefix / 'share/iris-ffmpeg/manifest.json').read_text())
            self.assertEqual(manifest['runtime'], rows)
            self.assertEqual(manifest['policy']['source']['version'], '8.1.4')
            self.assertEqual(manifest['policy']['source']['sha256'], policy['sha256'])
            self.assertEqual(manifest['policy']['source']['configure_flags'], m.POLICY['configure_flags'])
            self.assertEqual(m.MACOS_POLICY['source']['version'], '8.1.3')

    def test_prepare_builds_and_validates_a_fresh_pinned_prefix(self):
        with tempfile.TemporaryDirectory() as tmp:
            prefix = (Path(tmp) / 'runtime').resolve()
            records = [{'library': 'libavcodec.62.dylib', 'version': [62, 28, 103]}]
            manifest = dict(policy=m.MACOS_POLICY, signature_verified=True,
                            libraries={'libavcodec.62.dylib': '11' * 32}, runtime=records)

            def fake_build(path, sdk):
                self.assertEqual(path, prefix)
                self.assertEqual(sdk, Path('/sdk').resolve())
                docs = path / 'share/iris-ffmpeg'
                docs.mkdir(parents=True)
                (docs / 'manifest.json').write_text(json.dumps(manifest))

            with patch.object(m.sys, 'platform', 'darwin'), patch.dict(m.os.environ, {}, clear=True), \
                    patch.object(m, 'run', return_value='/sdk') as run, \
                    patch.object(m, 'build', side_effect=fake_build) as build, \
                    patch.object(m, 'libraries', return_value={'avcodec': prefix / 'lib/libavcodec.dylib'}), \
                    patch.object(m, 'runtime', return_value=records):
                result = m.prepare(prefix)
            self.assertEqual(result['configuration_records'], 1)
            self.assertTrue(result['signature_verified'])
            run.assert_called_once_with('xcrun', '--sdk', 'macosx', '--show-sdk-path')
            build.assert_called_once_with(prefix, Path('/sdk').resolve())

    def test_prepare_refuses_ambient_dyld_reuse_and_runtime_drift(self):
        with tempfile.TemporaryDirectory() as tmp:
            prefix = Path(tmp) / 'runtime'
            with patch.object(m.sys, 'platform', 'darwin'), \
                    patch.dict(m.os.environ, {'DYLD_LIBRARY_PATH': '/homebrew/lib'}), \
                    patch.object(m, 'build') as build:
                with self.assertRaisesRegex(ValueError, 'ambient DYLD overrides'):
                    m.prepare(prefix)
                build.assert_not_called()
            prefix.mkdir()
            with patch.object(m.sys, 'platform', 'darwin'), patch.dict(m.os.environ, {}, clear=True), \
                    patch.object(m, 'build') as build:
                with self.assertRaisesRegex(ValueError, 'must be fresh'):
                    m.prepare(prefix)
                build.assert_not_called()
            prefix.rmdir()
            manifest = dict(policy=m.MACOS_POLICY, signature_verified=True,
                            libraries={}, runtime=[{'library': 'libavcodec.62.dylib'}])

            def fake_build(path, sdk):
                docs = path / 'share/iris-ffmpeg'
                docs.mkdir(parents=True)
                (docs / 'manifest.json').write_text(json.dumps(manifest))

            with patch.object(m.sys, 'platform', 'darwin'), patch.dict(m.os.environ, {}, clear=True), \
                    patch.object(m, 'run', return_value='/sdk'), \
                    patch.object(m, 'build', side_effect=fake_build), \
                    patch.object(m, 'libraries', return_value={}), \
                    patch.object(m, 'runtime', return_value=[{'library': 'other.dylib'}]):
                with self.assertRaisesRegex(ValueError, 'runtime identity changed'):
                    m.prepare(prefix)

    def test_report_only_workflow_keeps_current_and_candidate_json_only(self):
        workflow = (ROOT / '.github/workflows/macos-runtime-validation.yml').read_text()

        def step(name):
            return workflow.split(f'\n      - name: {name}\n', 1)[1].split('\n      - ', 1)[0]

        tooling = step('Install required candidate build tools')
        contracts = step('Check candidate contracts')
        baseline = step('Audit report-only Homebrew baseline')
        product = step('Audit pinned production package')
        candidate = step('Validate pinned candidate')
        # No other step or job can tolerate failure, including the pinned checks.
        self.assertEqual(workflow.count('continue-on-error'), 1)
        self.assertIn('        continue-on-error: true', baseline.splitlines())
        gate = "        if: ${{ !cancelled() && steps.candidate_contracts.outcome == 'success' }}"
        for pinned in (product, candidate):
            self.assertIn(gate, pinned.splitlines())
        self.assertIn('IRIS_MACOS_REPORT_ONLY=1 IRIS_MACOS_FFMPEG_BASELINE=1', baseline)
        self.assertIn('brew install pkg-config gnupg nasm cmake', tooling)
        self.assertNotIn('brew install ffmpeg', tooling)
        self.assertIn('brew install ffmpeg', baseline)
        self.assertIn('id: candidate_contracts', contracts)
        self.assertIn('id: homebrew_baseline', baseline)
        self.assertLess(workflow.index('      - name: Check candidate contracts'),
                        workflow.index('      - name: Audit report-only Homebrew baseline'))
        self.assertIn('exit_code=%s', baseline)
        self.assertIn('unavailable', baseline)
        self.assertIn('./scripts/package-macos-app.sh', product)
        self.assertIn('python3 scripts/macos-ffmpeg.py check dist/macos/Iris.app', product)
        self.assertIn('python3 scripts/release-audit.py macos --output audit/macos-product.json', product)
        self.assertIn('python3 scripts/release-audit.py macos --output audit/macos.json', baseline)
        self.assertIn('macos-ffmpeg.py validate audit/macos-candidate.json', candidate)
        for output in ('status', 'stage', 'exit_code'):
            self.assertIn(f'steps.homebrew_baseline.outputs.{output}', candidate)
        self.assertNotIn('actions/cache', workflow)
        self.assertNotIn('GH_TOKEN', workflow)
        self.assertEqual(workflow.count('actions/upload-artifact@'), 1)
        upload = step('Retain JSON evidence only')
        for report in ('macos', 'macos-product', 'macos-candidate'):
            self.assertIn(f'            audit/{report}.json', upload.splitlines())
        self.assertIn("trap 'rm -rf dist/macos target/package-macos' EXIT", workflow)
        self.assertIn("trap 'rm -rf dist/macos target/macos-runtime-validation' EXIT", workflow)
        self.assertIn('rm -rf dist/macos target/package-macos target/macos-runtime-validation', workflow)
        self.assertNotIn('dist/macos/Iris', upload)
        source = (ROOT / 'scripts/macos-ffmpeg.py').read_text()
        self.assertLess(source.index('common.signature(status, policy)'), source.index("run('tar'", source.index('def build(')))
        self.assertIn("CARGO_TARGET_DIR=str(target)", source)
        self.assertIn("PKG_CONFIG_LIBDIR=str(prefix / 'lib/pkgconfig')", source)
        self.assertIn("FFMPEG_DIR=str(prefix)", source)
        self.assertIn('shutil.rmtree(app.parent', source)
        self.assertIn('not the current release runtime', source)
        self.assertIn('not legal approval', source)
        self.assertIn('report_only_homebrew_package=report_only_homebrew_package()', source)

    def test_report_only_baseline_failures_write_bounded_evidence(self):
        workflow = (ROOT / '.github/workflows/macos-runtime-validation.yml').read_text()
        baseline = workflow.split('\n      - name: Audit report-only Homebrew baseline\n', 1)[1]
        run = baseline.split('        run: |\n', 1)[1].split('\n      - name:', 1)[0]
        script = textwrap.dedent(run)
        cases = (('provisioning', 23, 0, 0, 'Homebrew FFmpeg provisioning failed'),
                 ('package', 0, 17, 0, 'Homebrew baseline app packaging failed'),
                 ('audit', 0, 0, 19, 'Homebrew baseline audit failed'))
        for stage, brew_code, package_code, audit_code, summary in cases:
            with self.subTest(stage=stage), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                commands = root / 'bin'
                commands.mkdir()

                def executable(path, body):
                    path.write_text('#!/bin/sh\n' + body + '\n', encoding='utf-8')
                    path.chmod(0o755)

                executable(commands / 'brew', f'exit {brew_code}')
                if stage == 'audit':
                    executable(commands / 'python3', f'exit {audit_code}')
                (root / 'scripts').mkdir()
                executable(root / 'scripts/package-macos-app.sh', f'exit {package_code}')
                output = root / 'github-output'
                environment = dict(m.os.environ, PATH=str(commands) + m.os.pathsep + m.os.environ.get('PATH', ''),
                                   GITHUB_OUTPUT=str(output))
                try:
                    result = subprocess.run(['bash', '-e', '-o', 'pipefail', '-c', script], cwd=root,
                                            env=environment, capture_output=True, text=True, timeout=10)
                except FileNotFoundError:
                    self.skipTest('bash is required to exercise the GitHub workflow step')
                self.assertEqual(result.returncode, 1)
                fields = dict(line.split('=', 1) for line in output.read_text().splitlines())
                expected_exit = {'provisioning': brew_code, 'package': package_code, 'audit': audit_code}[stage]
                self.assertEqual(fields, dict(status='failure', stage=stage, exit_code=str(expected_exit)))
                report = json.loads((root / 'audit/macos.json').read_text())
                self.assertEqual(report['status'], 'unavailable')
                self.assertEqual(report['outcome'], dict(status='failure', stage=stage,
                                                         exit_code=int(fields['exit_code']), summary=summary))
                self.assertNotIn(str(root), json.dumps(report))


class ProductRuntime(unittest.TestCase):
    def test_release_selector_and_archive_signing_order(self):
        release = (ROOT / '.github/workflows/release.yml').read_text().split('  package-linux:')[0]
        self.assertNotIn('brew install ffmpeg', release)
        self.assertIn('brew install pkg-config gnupg nasm cmake', release)
        self.assertIn('cargo fetch --locked', release)
        self.assertIn('cache-targets: false', release)
        for name in ('IRIS_PREVIEW_CORPUS_MAX_BYTES', 'IRIS_PREVIEW_CORPUS_TIMEOUT_SECONDS',
                     'IRIS_PREVIEW_LATENCY_WARMUPS', 'IRIS_PREVIEW_LATENCY_SAMPLES'):
            self.assertIn(name, release)
        self.assertIn('macos-ffmpeg.py check dist/macos/Iris.app', release)
        shell = (ROOT / 'scripts/package-macos-app.sh').read_text()
        self.assertIn('"$baseline" == 1 && "${IRIS_MACOS_REPORT_ONLY:-}" == 1', shell)
        self.assertIn('"$sign_identity" == - && -z "$notary_profile"', shell)
        steps = ['macos-ffmpeg.py" product', 'codesign "${codesign_args[@]}"',
                 'macos-ffmpeg.py" check', 'ditto -c', 'notarytool submit', 'stapler staple',
                 'pkgbuild --component', 'productsign --sign "$installer_identity" "$pkg_path"',
                 'notarytool submit "$pkg_path" --keychain-profile "$installer_notary_profile" --wait',
                 'stapler staple "$pkg_path"']
        self.assertEqual(sorted(shell.index(step) for step in steps), [shell.index(step) for step in steps])
        self.assertNotIn('--deep', shell.split('codesign_args=(')[1].split(')')[0])
        self.assertIn('installer_identity="${IRIS_MACOS_INSTALLER_IDENTITY:-}"', shell)
        self.assertIn('installer_notary_profile="${IRIS_MACOS_INSTALLER_NOTARY_PROFILE:-$notary_profile}"', shell)
        self.assertIn('"$installer_identity" == "-" || -z "$installer_notary_profile"', shell)
        self.assertIn('created $pkg_path (signed and notarized installer)', shell)
        self.assertIn('created $pkg_path (unsigned installer; not notarized)', shell)

    def test_developer_id_signing_uses_secure_timestamp_for_both_notarizations(self):
        shell = (ROOT / 'scripts/package-macos-app.sh').read_text()
        args = shell.split('codesign_args=(', 1)[1].split(
            '\ncodesign "${codesign_args[@]}"', 1)[0]
        self.assertIn('if [[ "$sign_identity" == "-" ]]', args)
        self.assertIn('codesign_args+=(--timestamp=none)', args)
        self.assertIn('codesign_args+=(--options runtime --timestamp)', args)
        self.assertLess(args.index('--timestamp=none'),
                        args.index('--options runtime --timestamp'))
        zip_notary = ('xcrun notarytool submit "$zip_path" '
                      '--keychain-profile "$notary_profile" --wait')
        pkg_notary = ('xcrun notarytool submit "$pkg_path" '
                      '--keychain-profile "$installer_notary_profile" --wait')
        self.assertIn(zip_notary, shell)
        self.assertIn(pkg_notary, shell)
        self.assertLess(shell.index('codesign "${codesign_args[@]}"'), shell.index(zip_notary))
        self.assertLess(shell.index('productsign --sign "$installer_identity"'),
                        shell.index(pkg_notary))

    def test_signing_rebinds_only_verified_bytes_and_fails_closed(self):
        for identity, failure in (('-', None), ('', None), ('Developer ID synthetic', None),
                                  ('-', 'tamper'), ('-', 'sign'), ('-', 'verify')):
            with self.subTest(identity=identity, failure=failure), tempfile.TemporaryDirectory() as tmp:
                app = Path(tmp)
                docs, frameworks = app / 'Contents/Resources/ffmpeg', app / 'Contents/Frameworks'
                docs.mkdir(parents=True)
                frameworks.mkdir()
                lib = frameworks / 'libavcodec.1.dylib'
                lib.write_text('verified bytes')
                manifest = docs / 'manifest.json'
                original = json.dumps(dict(staged_libraries={lib.name: m.digest(lib)}))
                manifest.write_text(original)
                if failure == 'tamper':
                    lib.write_text('unverified replacement')
                def run(*args):
                    if (failure == 'sign' and '--sign' in args) or (failure == 'verify' and '--verify' in args):
                        raise ValueError('synthetic signing failure')
                    if '--sign' in args:
                        lib.write_text('signed bytes')
                with patch.object(m, 'run', side_effect=run) as command:
                    if failure:
                        with self.assertRaises(ValueError):
                            m.sign_runtime(app, identity)
                        self.assertEqual(manifest.read_text(), original)
                        if failure == 'tamper':
                            command.assert_not_called()
                    else:
                        m.sign_runtime(app, identity)
                        self.assertEqual(json.loads(manifest.read_text())['staged_libraries'], {lib.name: m.digest(lib)})
                        sign_args = command.call_args_list[0].args
                        if identity in ('-', ''):
                            self.assertEqual(sign_args, ('codesign', '--force', '--sign', identity,
                                                         '--timestamp=none', lib))
                        else:
                            self.assertEqual(sign_args, ('codesign', '--force', '--sign', identity,
                                                         '--options', 'runtime', '--timestamp', lib))
                        self.assertEqual(command.call_args_list[1].args, ('codesign', '--verify', '--strict', lib))

    def test_product_requires_corpus_staged_closure_and_audit_and_cleans_scratch(self):
        for failure in (None, 'build', 'closure', 'fetch', 'smoke', 'sign', 'audit', 'interrupt'):
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp).resolve()
                app = root / 'Iris.app'
                macos = app / 'Contents/MacOS'
                macos.mkdir(parents=True)
                (app / 'Contents/Frameworks').mkdir()
                (app / 'Contents/Resources').mkdir()
                envs, calls = [], []
                def build(prefix, sdk):
                    if failure == 'build':
                        raise ValueError('bad source/signature/config')
                def preview(env):
                    envs.append(env)
                    path = Path(env['CARGO_TARGET_DIR']) / 'release/examples/preview_corpus_smoke'
                    path.parent.mkdir(parents=True)
                    path.write_text('smoke')
                    return path
                def run(*args, **kwargs):
                    calls.append(tuple(str(a) for a in args))
                    if args[0] == 'cargo':
                        self.assertNotIn('--no-default-features', args)
                        self.assertIn('--offline', args)
                        (Path(kwargs['env']['CARGO_TARGET_DIR']) / 'release/Iris').write_text('product')
                    elif len(args) > 1 and str(args[1]).endswith('fetch-preview-corpus.py'):
                        if failure == 'fetch':
                            raise ValueError('corpus unavailable')
                    elif args[0] == macos / 'preview_corpus_smoke':
                        if failure == 'interrupt':
                            raise InterruptedError('cancelled')
                        if failure == 'smoke':
                            raise ValueError('incorrect preview')
                        return 'synthetic preview records'
                    return ''
                def edges(*args, **kwargs):
                    if failure == 'closure':
                        raise ValueError('external Homebrew edge')
                    return [(macos / 'Iris', '@loader_path/libavcodec.1.dylib',
                             app / 'Contents/Frameworks/libavcodec.1.dylib')]
                with patch.object(m, 'ROOT', root), patch.object(m.sys, 'platform', 'darwin'), \
                        patch.dict(m.os.environ, {'GITHUB_SHA': 'synthetic', 'FFMPEG_DIR': '/untrusted',
                                                 'IRIS_MACOS_SIGN_IDENTITY': '-'}, clear=True), \
                        patch.object(m, 'build', side_effect=build), patch.object(m, 'build_preview', side_effect=preview), \
                        patch.object(m, 'run', side_effect=run), patch.object(m, 'stage') as stage, \
                        patch.object(m, 'closure', side_effect=edges), \
                        patch.object(m, 'parse_preview', return_value={'correctness': True}), \
                        patch.object(m, 'sign_runtime', side_effect=ValueError('sign failed') if failure == 'sign' else None), \
                        patch.object(m, 'check', side_effect=ValueError('audit failed') if failure == 'audit' else None,
                                     return_value={'executables': {}, 'runtime': []}) as check:
                    if failure:
                        with self.assertRaises((ValueError, InterruptedError)):
                            m.product(app, root / 'sdk')
                        self.assertFalse((app / 'Contents/Resources/ffmpeg-runtime.json').exists())
                    else:
                        m.product(app, root / 'sdk')
                        report = json.loads((app / 'Contents/Resources/ffmpeg-runtime.json').read_text())
                        self.assertEqual(report['preview'], {'correctness': True})
                        self.assertNotIn('executables', report)
                        self.assertFalse((macos / 'preview_corpus_smoke').exists())
                        self.assertTrue((macos / 'Iris').exists())
                        stage.assert_called_once()
                        check.assert_called_once()
                        self.assertTrue(any('fetch-preview-corpus.py' in ' '.join(c) for c in calls))
                        self.assertNotEqual(envs[0]['FFMPEG_DIR'], '/untrusted')
                        self.assertEqual(envs[0]['PKG_CONFIG_LIBDIR'], envs[0]['FFMPEG_DIR'] + '/lib/pkgconfig')
                    self.assertEqual(list((root / 'target').iterdir()), [])

    def test_stage_refuses_changed_provenance_before_copying(self):
        for failure in (None, 'policy', 'source', 'notice', 'library', 'external'):
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as tmp:
                prefix, app = Path(tmp) / 'prefix', Path(tmp) / 'app'
                docs = prefix / 'share/iris-ffmpeg'
                docs.mkdir(parents=True)
                library = prefix / 'libavcodec.1.dylib'
                library.write_text('synthetic native library')
                (docs / 'source.tar.xz').write_text('synthetic pinned source')
                (docs / 'signature.status').write_text('synthetic signature fixture')
                (docs / 'config.h').write_text('synthetic generated configuration')
                (docs / 'config_components.h').write_text('synthetic generated codecs')
                (docs / 'COPYING.LGPLv2.1').write_text('synthetic notice')
                for name, relative, _ in m.common.RUST_NOTICES:
                    (docs / name).write_bytes((ROOT / relative).read_bytes())
                record = dict(links=links({'avcodec': library}))
                record['links'][library.name]['sha256'] = m.digest(library)
                (docs / 'liblzma-build.json').write_text(json.dumps(record))
                manifest = dict(policy=m.MACOS_POLICY, signature_verified=True, liblzma=record, enabled_codecs=[],
                                documents={p.name: m.digest(p) for p in docs.iterdir()},
                                libraries={library.name: m.digest(library)})
                pin = dict(m.POLICY, sha256=m.digest(docs / 'source.tar.xz'))
                if failure == 'policy':
                    manifest['policy'] = {}
                elif failure in ('source', 'notice'):
                    (docs / ('source.tar.xz' if failure == 'source' else 'COPYING.LGPLv2.1')).write_text('changed')
                elif failure == 'library':
                    library.write_text('unverified bytes')
                (docs / 'manifest.json').write_text(json.dumps(manifest))
                frameworks = app / 'Contents/Frameworks'
                frameworks.mkdir(parents=True)
                (app / 'Contents/MacOS').mkdir()
                (app / 'Contents/MacOS/Iris').touch()
                with patch.object(m, 'POLICY', pin), patch.object(m, 'libraries', return_value={'avcodec': library}), \
                        patch.object(m.common, 'signature'), patch.object(m, 'lzma_evidence', return_value={}), \
                        patch.object(m, 'generated_config', return_value=[]), patch.object(m, 'run'), \
                        patch.object(m, 'closure', return_value=[],
                                     side_effect=ValueError('external dependency') if failure == 'external' else None):
                    if failure:
                        with self.assertRaises(ValueError):
                            m.stage(prefix, app, Path(tmp) / 'sdk')
                        self.assertEqual(list(frameworks.iterdir()), [])
                    else:
                        m.stage(prefix, app, Path(tmp) / 'sdk')
                        self.assertEqual((frameworks / library.name).read_bytes(), library.read_bytes())
                        self.assertTrue((app / 'Contents/Resources/ffmpeg/source.tar.xz').is_file())

    def test_product_refuses_non_native_and_dyld_or_report_only_overrides(self):
        for platform, env in (('linux', {}), ('darwin', {'DYLD_LIBRARY_PATH': '/external'}),
                              ('darwin', {'IRIS_MACOS_REPORT_ONLY': '1'})):
            with patch.object(m.sys, 'platform', platform), patch.dict(m.os.environ, env, clear=True), \
                    patch.object(m, 'build') as build, self.assertRaises(ValueError):
                m.product(Path('/synthetic/app'), Path('/synthetic/sdk'))
            build.assert_not_called()


class PreviewComparison(unittest.TestCase):
    def setUp(self):
        self.env = patch.dict(m.os.environ, IRIS_PREVIEW_LATENCY_WARMUPS='2', IRIS_PREVIEW_LATENCY_SAMPLES='21')
        self.env.start()
        self.addCleanup(self.env.stop)
        self.identity = dict.fromkeys((
            'source_revision', 'workflow_run_id', 'cargo_lock_sha256', 'rustc', 'target_arch',
            'runner_name', 'runner_os', 'runner_arch', 'runner_image_os', 'runner_image_version',
            'cpu_model', 'available_parallelism', 'release_opt_level', 'crate', 'crate_version'), 'synthetic')
        self.identity.update(identity_schema=m.PREVIEW_IDENTITY_SCHEMA, target_os='macos',
                             build_profile='release', features=dict(video=True, pdf=True, raw_full=True),
                             ffmpeg_runtime=dict(codec_version=1, format_version=1, util_version=1))
        pins = json.loads((ROOT / 'tests/preview-corpus/fixtures.json').read_text())['files']
        self.correct = dict(record='iris.preview_correctness.v1', passed=True, identity=self.identity,
                            fixtures=[dict(filename=p['filename'], sha256=p['sha256'], size_bytes=p['size'],
                                           output=dict(width=256, height=144, format='jpeg', source='synthetic')) for p in pins])
        fixtures = {f['filename']: f for f in self.correct['fixtures']}
        fixtures['one-page.pdf']['output']['decoded_rgb_sha256'] = 'a' * 64
        self.timings = [dict(record='iris.preview_latency.v1', operation=op, uses_ffmpeg=ffmpeg,
                            input={k: fixtures[name][k] for k in ('filename', 'sha256', 'size_bytes')},
                            output=dict(fixtures[name]['output'], bytes=123), identity=self.identity,
                            timing=dict(unit='nanoseconds', warmup_iterations=2, sample_count=21,
                                        min=1, median=2, p90=3, max=4, median_absolute_deviation=1))
                        for op, (name, ffmpeg) in m.PREVIEW_OPERATIONS.items()]
        self.pdf = next(t for t in self.timings if t['input']['filename'] == 'one-page.pdf')
        self.pdf.update(pdf_runtime=m.PDF_RUNTIMES['macos'], repeated_output_validation=m.PDF_VALIDATION,
                        comparison=m.PDF_COMPARISON)

    def text(self):
        return ('discarded correctness diagnostics\nPREVIEW_CORRECTNESS ' + json.dumps(self.correct) + '\n' +
                '\n'.join('PREVIEW_LATENCY ' + json.dumps(t) for t in self.timings))

    def parsed(self):
        return m.parse_preview(self.text(), 'synthetic')

    def test_records_pair_by_operation_not_order_without_threshold(self):
        baseline = self.parsed()
        self.timings.reverse()
        for timing in self.timings:
            timing['timing'].update(median=200, p90=300, max=400)
        candidate = self.parsed()
        pairs = m.paired_preview(baseline, candidate)
        self.assertEqual(len(pairs), 4)
        self.assertNotIn('pdf::extract_pdf_thumbnail', {p['operation'] for p in pairs})
        self.assertEqual(sum(p['uses_ffmpeg'] for p in pairs), 2)
        self.assertTrue(all(p['candidate_minus_baseline_ns'] == 198 for p in pairs))
        self.assertNotIn('discarded', json.dumps(baseline))
        self.assertNotIn('threshold', json.dumps(pairs))
        # A representative retained comparison is well below the existing cap.
        self.assertLess(len(m.report_bytes(dict(baseline=baseline, candidate=candidate, pairs=pairs))), 266240)

    @staticmethod
    def drift_pair(operation, baseline, candidate, uses_ffmpeg=False):
        return dict(operation=operation, uses_ffmpeg=uses_ffmpeg,
                    baseline_median_ns=baseline, candidate_median_ns=candidate)

    def test_control_drift_is_attributable_for_stable_controls(self):
        pairs = [self.drift_pair('image::extract_jpeg_thumbnail', 1000, 1005),
                 self.drift_pair('raw::extract_cr3_thumbnail', 2000, 2020),
                 self.drift_pair('video::extract_hevc_thumbnail', 1000, 1200, uses_ffmpeg=True)]
        with patch.dict(m.os.environ, {}, clear=True):
            diagnostic = m.control_drift(pairs)
        self.assertEqual(diagnostic['operations'], [
            dict(operation='image::extract_jpeg_thumbnail', drift_percent=0.5),
            dict(operation='raw::extract_cr3_thumbnail', drift_percent=1.0),
        ])
        self.assertEqual(diagnostic['max_drift_percent'], 1.0)
        self.assertEqual(diagnostic['limit_percent'], 10)
        self.assertTrue(diagnostic['attributable'])
        self.assertIn('Sequential', diagnostic['interpretation'])
        self.assertIn('no performance parity claim', diagnostic['interpretation'])
        self.assertNotIn('threshold', json.dumps(pairs))

    def test_large_control_drift_blocks_attribution_with_explanation(self):
        pairs = [self.drift_pair('image::extract_jpeg_thumbnail', 1000, 1100),
                 self.drift_pair('raw::extract_cr3_thumbnail', 2000, 2400),
                 self.drift_pair('video::extract_h264_thumbnail', 1000, 1005, uses_ffmpeg=True)]
        with patch.dict(m.os.environ, {}, clear=True):
            diagnostic = m.control_drift(pairs)
        self.assertEqual(diagnostic['operations'], [
            dict(operation='image::extract_jpeg_thumbnail', drift_percent=10.0),
            dict(operation='raw::extract_cr3_thumbnail', drift_percent=20.0),
        ])
        self.assertEqual(diagnostic['max_drift_percent'], 20.0)
        self.assertEqual(diagnostic['limit_percent'], 10)
        self.assertFalse(diagnostic['attributable'])
        self.assertIn('Sequential', diagnostic['interpretation'])
        self.assertIn('no performance parity claim', diagnostic['interpretation'])
        self.assertIn('prevents attributing', diagnostic['interpretation'])
        self.assertIn('FFmpeg deltas', diagnostic['interpretation'])

    def test_control_drift_boundary_uses_unrounded_value_for_attribution(self):
        # The displayed drift rounds to exactly 10.0%, but the true drift is
        # above the configured limit and must not be reported as attributable.
        above = [self.drift_pair('image::extract_jpeg_thumbnail', 1000003, 1100004),
                 self.drift_pair('raw::extract_cr3_thumbnail', 2000, 2000)]
        below = [self.drift_pair('image::extract_jpeg_thumbnail', 1000003, 1100003),
                 self.drift_pair('raw::extract_cr3_thumbnail', 2000, 2000)]
        with patch.dict(m.os.environ, {}, clear=True):
            for pairs, expected in ((above, False), (below, True)):
                with self.subTest(expected=expected):
                    diagnostic = m.control_drift(pairs)
                    self.assertEqual(diagnostic['operations'][0]['drift_percent'], 10.0)
                    self.assertEqual(diagnostic['max_drift_percent'], 10.0)
                    self.assertEqual(diagnostic['attributable'], expected)
                    self.assertEqual('exceeds' in diagnostic['interpretation'], not expected)

    def test_control_drift_limit_is_configurable_and_positive(self):
        pairs = [self.drift_pair('image::extract_jpeg_thumbnail', 1000, 1100),
                 self.drift_pair('raw::extract_cr3_thumbnail', 2000, 2400)]
        with patch.dict(m.os.environ, IRIS_PREVIEW_CONTROL_DRIFT_PERCENT='25'):
            diagnostic = m.control_drift(pairs)
        self.assertEqual(diagnostic['limit_percent'], 25)
        self.assertEqual(diagnostic['max_drift_percent'], 20.0)
        self.assertTrue(diagnostic['attributable'])
        for bad in ('0', '-1', 'not-a-number'):
            with self.subTest(limit=bad), patch.dict(m.os.environ, IRIS_PREVIEW_CONTROL_DRIFT_PERCENT=bad):
                with self.assertRaises(ValueError):
                    m.control_drift(pairs)

    def test_control_drift_requires_two_controls_with_positive_baselines(self):
        video = self.drift_pair('video::extract_h264_thumbnail', 1000, 1200, uses_ffmpeg=True)
        image = self.drift_pair('image::extract_jpeg_thumbnail', 1000, 1100)
        raw = self.drift_pair('raw::extract_cr3_thumbnail', 2000, 2400)
        for pairs in ([], [video], [video, image], [image, dict(raw, baseline_median_ns=0)],
                      [image, dict(raw, baseline_median_ns=-1)]):
            with self.subTest(pairs=pairs), self.assertRaises(ValueError):
                m.control_drift(pairs)

    def test_pdf_renderer_and_repeated_pixel_evidence_are_required_per_platform(self):
        for platform in ('macos', 'linux'):
            self.identity['target_os'] = platform
            self.pdf['pdf_runtime'] = m.PDF_RUNTIMES[platform]
            parsed = m.parse_preview(self.text(), 'synthetic', target_os=platform)
            self.assertEqual(len(parsed['timings']), 5)
            mutations = [
                (self.pdf, 'pdf_runtime', m.PDF_RUNTIMES['linux' if platform == 'macos' else 'macos']),
                (self.pdf, 'repeated_output_validation', 'dimensions only'),
                (self.pdf, 'comparison', 'FFmpeg effect'),
                (self.pdf, 'uses_ffmpeg', True),
                (self.pdf['output'], 'decoded_rgb_sha256', 'b' * 64),
            ]
            fixture = next(f for f in self.correct['fixtures'] if f['filename'] == 'one-page.pdf')
            for obj in (fixture['output'], self.pdf['output']):
                mutations.append((obj, 'decoded_rgb_sha256', 'not a digest'))
            for obj, key, bad in mutations:
                good = obj.pop(key)
                with self.subTest(platform=platform, missing=key), self.assertRaises((ValueError, KeyError)):
                    m.parse_preview(self.text(), 'synthetic', target_os=platform)
                obj[key] = bad
                with self.subTest(platform=platform, bad=key), self.assertRaises(ValueError):
                    m.parse_preview(self.text(), 'synthetic', target_os=platform)
                obj[key] = good
            wrong_platform = 'linux' if platform == 'macos' else 'macos'
            with self.assertRaisesRegex(ValueError, 'source/features/profile'):
                m.parse_preview(self.text(), 'synthetic', target_os=wrong_platform)

    def test_parse_rejects_incomplete_duplicate_malformed_and_oversized_records(self):
        text = self.text()
        for bad in ('', text.rsplit('\n', 1)[0], text + '\n' + text,
                    text.replace('PREVIEW_LATENCY {', 'PREVIEW_LATENCY !{', 1)):
            with self.subTest(bad=bad[:40]), self.assertRaises(ValueError):
                m.parse_preview(bad, 'synthetic')
        with patch.dict(m.os.environ, IRIS_FFMPEG_COMMAND_BYTES=str(len(text.encode()) - 1)):
            with self.assertRaisesRegex(ValueError, 'budget'):
                self.parsed()

    def test_parse_rejects_unpinned_or_invalid_measurements(self):
        hevc = next(t for t in self.timings if t['operation'] == 'video::extract_hevc_thumbnail')
        mutations = [
            (hevc, 'uses_ffmpeg', False),
            (hevc['input'], 'filename', 'bunny.mp4'),
            (hevc['input'], 'sha256', '0' * 64),
            (self.correct, 'passed', False),
            (self.correct['fixtures'][0], 'sha256', '0' * 64),
            (self.correct['fixtures'][0], 'size_bytes', 1),
            (self.correct['fixtures'][0]['output'], 'width', 257),
            (self.timings[0]['input'], 'sha256', '0' * 64),
            (self.timings[0], 'operation', 'unknown'),
            (self.timings[0], 'uses_ffmpeg', True),
            (self.timings[0]['output'], 'height', 1),
            (self.timings[0]['timing'], 'sample_count', 22),
            (self.timings[0]['timing'], 'warmup_iterations', 3),
            (self.timings[0]['timing'], 'median', -1),
            (self.timings[0]['timing'], 'max', float('nan')),
            (self.timings[0]['timing'], 'max', 1 << 64),
            (self.identity, 'identity_schema', 'other-schema'),
            (self.identity, 'source_revision', 'other-source'),
            (self.identity, 'cpu_model', None),
            (self.identity['features'], 'video', False),
        ]
        for obj, key, bad in mutations:
            good = obj[key]
            obj[key] = bad
            with self.subTest(key=key, bad=bad), self.assertRaises(ValueError):
                self.parsed()
            obj[key] = good

    def test_pair_rejects_each_experiment_identity_mismatch(self):
        baseline = self.parsed()
        # These records can each be valid independently, but not paired.
        for key in self.identity:
            if key in ('target_os', 'build_profile', 'features', 'source_revision', 'ffmpeg_runtime'):
                continue  # Independently rejected above; FFmpeg is the candidate variable.
            old = self.identity[key]
            self.identity[key] = 'different'
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, 'mismatch'):
                m.paired_preview(baseline, self.parsed())
            self.identity[key] = old
        import copy
        for section, key, bad in (('input', 'sha256', '0' * 64), ('input', 'size_bytes', 0),
                                  ('output', 'width', 128), ('output', 'height', 128),
                                  ('output', 'source', 'different'), ('identity', 'source_revision', 'other'),
                                  ('identity', 'features', {}), ('timing', 'sample_count', 1)):
            candidate = copy.deepcopy(baseline)
            candidate['timings'][0][section][key] = bad
            with self.subTest(section=section, key=key), self.assertRaises(ValueError):
                m.paired_preview(baseline, candidate)
        candidate = copy.deepcopy(baseline)
        candidate['timings'][0]['operation'] = 'other'
        with self.assertRaises(ValueError):
            m.paired_preview(baseline, candidate)

    def test_pair_records_ffmpeg_runtime_as_the_candidate_variable(self):
        import copy
        baseline = self.parsed()
        candidate = copy.deepcopy(baseline)
        changed = dict(codec_version=2, format_version=2, util_version=2)
        candidate['correctness']['identity']['ffmpeg_runtime'] = changed
        for timing in candidate['timings']:
            timing['identity']['ffmpeg_runtime'] = changed
        pairs = m.paired_preview(baseline, candidate)
        self.assertEqual(len(pairs), 4)
        self.assertTrue(all(p['baseline_ffmpeg_runtime']['codec_version'] == 1 for p in pairs))
        self.assertTrue(all(p['candidate_ffmpeg_runtime'] == changed for p in pairs))
        # Other drift still fails closed even when the FFmpeg runtime differs.
        candidate['correctness']['identity']['cpu_model'] = 'other-cpu'
        with self.assertRaisesRegex(ValueError, 'identity mismatch'):
            m.paired_preview(baseline, candidate)

    def test_existing_report_cap_and_nonfinite_rejection(self):
        data = m.report_bytes({'synthetic': 'evidence'})
        with patch.dict(m.os.environ, IRIS_FFMPEG_MAX_REPORT_BYTES=str(len(data.encode()))):
            self.assertEqual(m.report_bytes({'synthetic': 'evidence'}), data)
        with patch.dict(m.os.environ, IRIS_FFMPEG_MAX_REPORT_BYTES=str(len(data.encode()) - 1)):
            with self.assertRaisesRegex(ValueError, 'budget'):
                m.report_bytes({'synthetic': 'evidence'})
        with self.assertRaises(ValueError):
            m.report_bytes({'bad': float('nan')})

    def test_fresh_default_feature_builds_and_pinned_discovery(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            overrides = dict.fromkeys(('CFLAGS', 'CXXFLAGS', 'CPPFLAGS', 'LDFLAGS', 'LIBS', 'OBJC_INCLUDE_PATH',
                                       'PKG_CONFIG_SYSROOT_DIR', 'PKG_CONFIG', 'CPATH', 'C_INCLUDE_PATH',
                                       'CPLUS_INCLUDE_PATH', 'LIBRARY_PATH', 'CMAKE_PREFIX_PATH',
                                       'CMAKE_TOOLCHAIN_FILE', 'FFMPEG_LIB_DIR', 'IRIS_MACOS_FFMPEG_CANDIDATE'),
                                      '/untrusted')
            with patch.dict(m.os.environ, overrides):
                baseline = m.preview_env(root / 'brew', root / 'cargo-baseline', 'synthetic')
                candidate = m.preview_env(root / 'candidate', root / 'cargo-candidate', 'synthetic')
            for env in (baseline, candidate):
                self.assertFalse(overrides.keys() & env.keys())
            self.assertNotEqual(baseline['CARGO_TARGET_DIR'], candidate['CARGO_TARGET_DIR'])
            for env in (baseline, candidate):
                with patch.object(m, 'run', side_effect=[env['FFMPEG_DIR'], '']) as run:
                    m.build_preview(env)
                    args = run.call_args[0]
                    self.assertIn('--locked', args)
                    self.assertIn('--offline', args)
                    self.assertNotIn('--no-default-features', args)
                    self.assertEqual(run.call_args.kwargs['env'], env)
                with patch.object(m, 'run', return_value=str(root / 'wrong')):
                    with self.assertRaisesRegex(ValueError, 'another runtime'):
                        m.build_preview(env)
            (root / 'cargo-baseline').mkdir()
            with self.assertRaisesRegex(ValueError, 'fresh'):
                m.preview_env(root / 'brew', root / 'cargo-baseline', 'synthetic')


    def test_single_shared_fetch_and_cleanup_on_success_failure_and_interruption(self):
        cases = [(None, failure, 'success', 'complete', '0')
                 for failure in (None, ValueError, KeyboardInterrupt, InterruptedError)]
        cases += [(step, None, 'success', 'complete', '0')
                  for step in ('fetch', 'baseline-discovery', 'baseline-build', 'baseline-smoke')]
        cases += [('baseline-build', ValueError, 'success', 'complete', '0'),
                  ('fetch', 'inventory', 'success', 'complete', '0'),
                  ('fetch', 'generated', 'success', 'complete', '0'),
                  (None, None, 'failure', 'package', '17'),
                  (None, None, 'failure', 'provisioning', '2')]
        for unavailable, failure, package_status, package_stage, package_exit_code in cases:
            with self.subTest(unavailable=unavailable, failure=failure, package_status=package_status,
                               package_stage=package_stage), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp).resolve()
                pins = root / 'tests/preview-corpus/fixtures.json'
                pins.parent.mkdir(parents=True)
                pins.write_bytes((ROOT / 'tests/preview-corpus/fixtures.json').read_bytes())
                app = root / 'dist/macos/Iris.app'
                output = root / 'audit/candidate.json'
                fetches, measurements, builds, candidate_checks = [], [], [], []

                def optional_failure(step):
                    if unavailable == step:
                        raise ValueError(str(fetches[0].parent) + ' synthetic ' + step + ' failure ' + 'x' * 40000)

                def run(*args, **kwargs):
                    command = str(args[0])
                    env = kwargs.get('env', {})
                    if command == 'xcrun':
                        return str(root / 'sdk')
                    if command == 'brew':
                        optional_failure('baseline-discovery')
                        return str(root / 'brew')
                    if command == 'pkg-config':
                        return env['FFMPEG_DIR']
                    if command.endswith('fetch-preview-corpus.py') or (
                            len(args) > 1 and str(args[1]).endswith('fetch-preview-corpus.py')):
                        corpus = Path(args[-1])
                        corpus.mkdir()
                        (corpus / 'synthetic-fixture').write_text('must be removed')
                        fetches.append(corpus)
                        optional_failure('fetch')
                    if command == 'cargo' and 'preview_corpus_smoke' in args:
                        if env['FFMPEG_DIR'].endswith('/brew'):
                            optional_failure('baseline-build')
                        target = Path(env['CARGO_TARGET_DIR'])
                        self.assertFalse(target.exists())
                        (target / 'release/examples').mkdir(parents=True)
                        (target / 'release/examples/preview_corpus_smoke').touch()
                        builds.append(env)
                    if command.endswith('package-macos-app.sh'):
                        for directory in ('MacOS', 'Frameworks'):
                            (app / 'Contents' / directory).mkdir(parents=True)
                        (app / 'Contents/MacOS/Iris').touch()
                        (app / 'Contents/MacOS/video_thumbnail_smoke').touch()
                    if command.endswith('preview_corpus_smoke'):
                        self.assertTrue((Path(args[1]) / 'synthetic-fixture').is_file())
                        measurements.append(Path(args[1]))
                        if env['FFMPEG_DIR'].endswith('/brew'):
                            optional_failure('baseline-smoke')
                        elif failure and not isinstance(failure, str):
                            raise failure('synthetic smoke interruption/failure')
                        return self.text()
                    if command.endswith('video_thumbnail_smoke'):
                        candidate_checks.append(str(args[1]).rsplit('/', 1)[-1])
                        if failure == 'generated':
                            raise ValueError('synthetic generated smoke failure')
                    return ''

                def build(prefix, sdk):
                    candidate_checks.append('native-build')
                    prefix.mkdir()
                    (prefix / 'synthetic-native-build').touch()

                def stage(executable, prefix, app, sdk):
                    dest = app / 'Contents/MacOS/preview_corpus_smoke'
                    dest.touch()
                    return dest

                def check(app, sdk):
                    candidate_checks.append('inventory')
                    if failure == 'inventory':
                        raise ValueError('synthetic candidate inventory failure')
                    return dict(runtime=[], executables={p.name: m.digest(p) for p in (app / 'Contents/MacOS').iterdir()})

                with patch.object(m, 'ROOT', root), patch.object(m.sys, 'platform', 'darwin'), \
                        patch.object(m, 'run', side_effect=run), patch.object(m, 'build', side_effect=build), \
                        patch.object(m, 'stage_preview', side_effect=stage), patch.object(m, 'check', side_effect=check), \
                        patch.dict(m.os.environ, {
                            'GITHUB_SHA': 'synthetic',
                            'IRIS_MACOS_HOME_BREW_PACKAGE_STATUS': package_status,
                            'IRIS_MACOS_HOME_BREW_PACKAGE_STAGE': package_stage,
                            'IRIS_MACOS_HOME_BREW_PACKAGE_EXIT_CODE': package_exit_code,
                        }), patch.dict(m.REDACTIONS):
                    if failure:
                        with self.assertRaises(ValueError if isinstance(failure, str) else failure):
                            m.validate(output)
                    else:
                        m.validate(output)
                self.assertEqual(len(fetches), 1)
                expected_measurements = (0 if unavailable == 'fetch' else
                                         1 if unavailable in ('baseline-discovery', 'baseline-build') else 2)
                self.assertEqual(measurements, fetches * expected_measurements)
                self.assertEqual(len(builds), 2 if unavailable in (None, 'baseline-smoke') else 1)
                self.assertEqual(len({b['CARGO_TARGET_DIR'] for b in builds}), len(builds))
                self.assertTrue(builds[-1]['FFMPEG_DIR'].endswith('/candidate'))
                self.assertEqual(candidate_checks, ['native-build', 'inventory'] +
                                 (['video.avi'] if failure == 'generated' else
                                  [] if failure else ['video.avi', 'still.png']))
                self.assertFalse(app.parent.exists())
                self.assertFalse((root / 'target/macos-runtime-validation').exists())
                report = json.loads(output.read_text())
                self.assertEqual(report['status'], 'failed' if failure else 'passed')
                expected_summary = {
                    ('success', 'complete'): 'Homebrew baseline package and audit succeeded',
                    ('failure', 'package'): 'Homebrew baseline app packaging failed',
                    ('failure', 'provisioning'): 'Homebrew FFmpeg provisioning failed',
                }[(package_status, package_stage)]
                expected_package = dict(status=package_status, stage=package_stage, summary=expected_summary,
                                        exit_code=int(package_exit_code))
                self.assertEqual(report['report_only_homebrew_package'], expected_package)
                if package_status == 'failure':
                    self.assertEqual(report['status'], 'passed')
                    self.assertNotIn(str(root), json.dumps(report['report_only_homebrew_package']))
                preview = report['preview']
                if unavailable:
                    self.assertEqual(preview['status'], 'unavailable')
                    self.assertNotIn('baseline', preview)
                    self.assertNotIn('paired_comparisons', preview)
                    self.assertNotIn(str(root), preview['failure'])
                    self.assertIn('synthetic', preview['failure'])
                    self.assertLessEqual(len(preview['failure'].encode()), 32768)
                elif not failure:
                    self.assertEqual(preview['status'], 'passed')
                    self.assertEqual(len(preview['paired_comparisons']), 4)
                    self.assertEqual(preview['control_drift']['max_drift_percent'], 0.0)
                    self.assertTrue(preview['control_drift']['attributable'])
                    self.assertNotIn('control_drift', json.dumps(preview['paired_comparisons']))
                if not failure:
                    self.assertEqual(report['smoke']['corpus_correctness'], unavailable != 'fetch')
                self.assertEqual({p.relative_to(root).as_posix() for p in root.rglob('*') if p.is_file()},
                                 {'tests/preview-corpus/fixtures.json', 'audit/candidate.json'})

    def test_corpus_executable_rewrite_is_checked_against_staged_closure(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            executable = root / 'cargo/release/examples/preview_corpus_smoke'
            executable.parent.mkdir(parents=True)
            executable.touch()
            app = root / 'Iris.app'
            for name in ('MacOS', 'Frameworks'):
                (app / 'Contents' / name).mkdir(parents=True)
            lib = root / 'candidate/lib/libavcodec.62.dylib'
            staged = app / 'Contents/Frameworks' / lib.name
            staged.touch()
            dest = app / 'Contents/MacOS/preview_corpus_smoke'
            with patch.object(m, 'libraries', return_value={'avcodec': lib}), \
                    patch.object(m, 'closure', side_effect=[[(executable, str(lib), lib)],
                                                          [(dest, '@executable_path/../Frameworks/' + lib.name, staged.resolve())]]) as closure, \
                    patch.object(m, 'run') as run:
                self.assertEqual(m.stage_preview(executable, root / 'candidate', app, root / 'sdk'), dest)
                closure.assert_called_with(dest, [staged], root / 'sdk')
                self.assertEqual(run.call_args_list[0].args,
                                 ('install_name_tool', '-change', str(lib),
                                  '@executable_path/../Frameworks/' + lib.name, dest))
                self.assertEqual(run.call_args_list[-1].args[-1], app)
            for edges in ([], [(executable, '/usr/lib/libSystem.B.dylib', {'system': True})],
                          [(executable, 'libavformat.dylib', root / 'candidate/lib/libavformat.dylib')]):
                with self.subTest(edges=edges), patch.object(m, 'libraries', return_value={'avcodec': lib}), \
                        patch.object(m, 'closure', return_value=edges), patch.object(m, 'run') as run:
                    with self.assertRaisesRegex(ValueError, 'not linked to candidate libavcodec'):
                        m.stage_preview(executable, root / 'candidate', app, root / 'sdk')
                    run.assert_not_called()
            with patch.object(m, 'libraries', return_value={'avcodec': lib}), \
                    patch.object(m, 'closure', side_effect=[[(executable, str(lib), lib)], []]), \
                    patch.object(m, 'run') as run:
                with self.assertRaisesRegex(ValueError, 'staged preview is not linked'):
                    m.stage_preview(executable, root / 'candidate', app, root / 'sdk')
                self.assertNotIn('codesign', [c.args[0] for c in run.call_args_list])
            with patch.object(m, 'libraries', return_value={'avcodec': lib}), \
                    patch.object(m, 'closure', side_effect=ValueError('outside exact candidate')), \
                    patch.object(m, 'run') as run:
                with self.assertRaises(ValueError):
                    m.stage_preview(executable, root / 'candidate', app, root / 'sdk')
                run.assert_not_called()


if __name__ == '__main__':
    unittest.main()
