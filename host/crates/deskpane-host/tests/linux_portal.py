"""Check portal messages on a private bus with a fake desktop and no media devices."""
from pathlib import Path
import json
import os
import runpy
import struct
import subprocess
import tempfile
from types import SimpleNamespace
import threading
import queue
import random
import time
from unittest.mock import patch

from gi.repository import Gio, GLib

helper = Path(__file__).resolve().parents[1] / 'src/linux/portal.py'
always = helper.with_name('always.py')
module = runpy.run_path(str(helper))
Portal, V, ROOT, BUS, CAST, REMOTE, REGISTRY = [
    module[k] for k in ('Portal', 'V', 'ROOT', 'BUS', 'CAST', 'REMOTE', 'REGISTRY')]
# Never the name of an entry that belongs to the user.
APP = 'io.github.spacedragon.DeskPane'


def method(name, args, reply='o'):
    inputs = ''.join(f'<arg type="{i}" direction="in"/>' for i in args)
    output = f'<arg type="{reply}" direction="out"/>' if reply else ''
    return f'<method name="{name}">{inputs}{output}</method>'


def check_lock_observer(portal):
    # All peers are connections to the temporary bus created by this test.
    name = 'org.freedesktop.ScreenSaver'
    path = '/org/freedesktop/ScreenSaver'
    info = Gio.DBusNodeInfo.new_for_xml(
        f'<node><interface name="{name}">{method("GetActive", [], "b")}</interface></node>')
    states, queries = [], []

    def service():
        flags = Gio.DBusConnectionFlags
        peer = Gio.DBusConnection.new_for_address_sync(
            os.environ['DBUS_SESSION_BUS_ADDRESS'],
            flags.AUTHENTICATION_CLIENT | flags.MESSAGE_BUS_CONNECTION, None, None)
        peer.register_object(path, info.interfaces[0], lambda *args: queries.append(args[-1]), None, None)
        return peer

    def claim(peer, acquire):
        action = 'RequestName' if acquire else 'ReleaseName'
        args = V('(su)', (name, 4)) if acquire else V('(s)', (name,))
        assert peer.call_sync('org.freedesktop.DBus', '/org/freedesktop/DBus',
                              'org.freedesktop.DBus', action, args, None,
                              Gio.DBusCallFlags.NONE, 1000, None).unpack() == (1,)

    def wait(predicate):
        deadline = GLib.get_monotonic_time() + 2_000_000
        while not predicate():
            assert GLib.get_monotonic_time() < deadline, states
            GLib.MainContext.default().iteration(False)
            GLib.usleep(1000)

    first, second = service(), service()
    portal.watch_lock(states.append)
    wait(lambda: states)
    assert states == [None]
    claim(first, True)
    wait(lambda: queries)
    queries.pop().return_value(V('(b)', (False,)))
    wait(lambda: states[-1] is False)
    claim(first, False)
    wait(lambda: states[-1] is None)
    claim(second, True)
    wait(lambda: queries)
    stale = queries.pop()
    claim(second, False)
    claim(first, True)
    wait(lambda: queries)
    states.clear()
    stale.return_value(V('(b)', (False,)))
    second.emit_signal(None, path, name, 'ActiveChanged', V('(b)', (False,)))
    queries.pop().return_value(V('(b)', (True,)))
    wait(lambda: states and states[-1] is True)
    assert False not in states
    first.emit_signal(None, path, name, 'ActiveChanged', V('(b)', (False,)))
    wait(lambda: states[-1] is False)
    first.close_sync(None)
    wait(lambda: states[-1] is None)
    second.close_sync(None)


def serve_permissions(bus):
    """The portal permission store, in memory and only on the private bus."""
    name = 'org.freedesktop.impl.portal.PermissionStore'
    tables = {}

    def call(connection, sender, path, interface, method, params, invocation):
        table, *args = params.unpack()
        if method == 'Lookup':
            entry = tables.get((table, args[0]))
            if entry is None:
                invocation.return_dbus_error('org.freedesktop.portal.Error.NotFound', '')
            else:
                invocation.return_value(V('(a{sas}v)', (entry, V('y', 0))))
            return
        if method == 'SetPermission':
            create, entry, app, values = args
            assert create
            tables.setdefault((table, entry), {})[app] = values
        else:
            entry, app = args
            del tables[table, entry][app]
        invocation.return_value(None)

    def signature(*types):
        return ''.join(f'<arg type="{i}" direction="in"/>' for i in types)

    info = Gio.DBusNodeInfo.new_for_xml(
        f'<node><interface name="{name}"><method name="Lookup">{signature("s", "s")}'
        '<arg type="a{sas}" direction="out"/><arg type="v" direction="out"/></method>'
        f'<method name="SetPermission">{signature("s", "b", "s", "s", "as")}</method>'
        f'<method name="DeletePermission">{signature("s", "s", "s")}</method></interface></node>')
    bus.register_object('/' + name.replace('.', '/'), info.interfaces[0], call, None, None)
    assert bus.call_sync('org.freedesktop.DBus', '/org/freedesktop/DBus', 'org.freedesktop.DBus',
                         'RequestName', V('(su)', (name, 4)), None, Gio.DBusCallFlags.NONE,
                         2000, None).unpack() == (1,)
    return tables


def check_always(permissions, offer):
    def run(action):
        child = subprocess.run(['/usr/bin/python3', '-I', '-c', always.read_text(), action],
                               capture_output=True, timeout=5)
        return json.loads(child.stdout)

    entry = ('kde-authorized', 'remote-desktop')
    asking = {'identity': 'registered', 'allowed': False}
    assert run('status') == asking and run('deny') == asking and not permissions
    # A permission of all unidentified programs or of another one is not ours.
    others = {'': ['yes'], 'other': ['yes']}
    permissions[entry] = dict(others)
    assert run('status') == asking
    assert run('allow') == run('status') == {'identity': 'registered', 'allowed': True}
    assert permissions == {entry: {**others, APP: ['yes']}}
    # Without the identity it can only be withdrawn.
    for error, reason in [('org.freedesktop.portal.Error.InvalidArgument', 'refused'),
                          ('org.freedesktop.DBus.Error.UnknownMethod', 'unsupported')]:
        permissions[entry][APP] = ['yes']
        offer(error)
        assert run('status') == {'identity': reason, 'allowed': False}
        assert run('deny') == {'identity': reason, 'allowed': False}
        assert run('allow') == {'identity': reason, 'allowed': False}
        assert permissions == {entry: others}
    offer(None)


def check(home):
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    owner = bus.call_sync('org.freedesktop.DBus', '/org/freedesktop/DBus', 'org.freedesktop.DBus',
                          'RequestName', V('(su)', (BUS, 4)), None, Gio.DBusCallFlags.NONE, 2000, None)
    assert owner.unpack() == (1,)
    calls = []
    reply_devices = 3
    response_code = 0
    geometry = {'size': V('(ii)', (1280, 800))}
    properties = dict(geometry, source_type=V('u', 1))
    node = 42
    stream_count = 1
    versions = {CAST: 4, REMOTE: 2}
    replacement = None
    registered = []
    registry = None

    def offer(error):
        nonlocal registry
        registry = error

    def call(connection, sender, path, interface, name, params, invocation):
        args = params.unpack()
        if name == 'Register':
            registered.append((sender, len(calls), args))
            if registry is None:
                invocation.return_value(None)
            else:
                invocation.return_dbus_error(registry, '')
            return
        calls.append((name, args))
        if name.startswith('Notify'):
            invocation.return_value(None)
            return
        if name == 'OpenPipeWireRemote':
            fds = Gio.UnixFDList.new()
            with open(os.devnull, 'rb') as f:
                index = fds.append(f.fileno())
            invocation.return_value_with_unix_fd_list(V('(h)', (index,)), fds)
            return
        token = args[-1]['handle_token']
        handle = ROOT + '/request/' + sender[1:].replace('.', '_') + '/' + token
        invocation.return_value(V('(o)', (handle,)))
        results = {}
        if name == 'CreateSession':
            results['session_handle'] = V('s', ROOT + '/session/fixture')
        if name == 'Start':
            if replacement is not None:
                results['restore_token'] = replacement
            if response_code is None:
                connection.emit_signal(sender, args[0], 'org.freedesktop.portal.Session',
                                       'Closed', V('(a{sv})', ({},)))
                return
            if stream_count is not None:
                results['streams'] = V('a(ua{sv})', [(node, properties)] * stream_count)
            if reply_devices is not None:
                results['devices'] = V('u', reply_devices)
        connection.emit_signal(sender, handle, 'org.freedesktop.portal.Request', 'Response',
                               V('(ua{sv})', (response_code if name == 'Start' else 0, results)))

    common = '<property name="version" type="u" access="read"/>' + method('CreateSession', ['a{sv}']) + method('Start', ['o', 's', 'a{sv}'])
    select = ['o', 'a{sv}']
    screen = common + method('SelectSources', select) + method('OpenPipeWireRemote', select, 'h')
    remote = common + method('SelectDevices', select)
    for op, types in [('KeyboardKeycode', 'iu'), ('PointerButton', 'iu'),
                      ('PointerMotionAbsolute', 'udd'), ('PointerAxis', 'dd')]:
        remote += method('Notify' + op, select + list(types), '')
    xml = f'<node><interface name="{CAST}">{screen}</interface><interface name="{REMOTE}">{remote}</interface>'
    xml += f'<interface name="{REGISTRY}">{method("Register", ["s", "a{sv}"], "")}</interface></node>'
    info = Gio.DBusNodeInfo.new_for_xml(xml)
    # The fake service must dispatch even while the client is in call_sync.
    context = GLib.MainContext.new()
    context.push_thread_default()
    for interface in info.interfaces:
        bus.register_object(ROOT, interface, call,
                            lambda conn, sender, path, iface, name: V('u', versions[iface]), None)
    permissions = serve_permissions(bus)
    context.pop_thread_default()
    loop = GLib.MainLoop.new(context, False)
    thread = threading.Thread(target=loop.run, daemon=True)
    thread.start()
    try:
        grant = Portal(True)
        # Before anything else, or the portal has already chosen an identity.
        assert [entry[1:] for entry in registered] == [(0, (APP, {}))]
        check_lock_observer(grant)
        assert grant.size == (1280, 800) and grant.input
        assert [name for name, _ in calls] == ['CreateSession', 'SelectDevices', 'SelectSources', 'Start']
        assert calls[1][1][-1]['types'] == 3 and calls[2][1][-1]['types'] == 1
        assert calls[2][1][-1]['multiple'] is False
        os.close(grant.pipewire_fd())
        grant.notify('key', [module['KEYS']['key_a'], 1])
        grant.notify('key', [30, 0])
        grant.notify('move', [10, 20])
        grant.notify('button', [272, 1])
        grant.notify('wheel', [0., -10.])
        assert calls[-3][1][2:] == (42, 10., 20.)
        assert calls[-4][1][2:] == (30, 0)
        # The client still addresses the logical viewport announced at Start.
        grant.bounds = (2560, 1440)
        grant.notify('move', [1279, 799])
        assert calls[-1][1][2:] == (42, 2559., 1439.)
        grant.notify('move', [640, 400])
        _, x, y = calls[-1][1][2:]
        assert abs(x - 1280) <= 1 and abs(y - 720) <= 1
        assert all('persist_mode' not in args[-1] for name, args in calls if name.startswith('Select'))
        replacement = V('s', 'fresh')
        for ask, interface in [(False, CAST), (True, REMOTE)]:
            for old in (None, 'previous'):
                calls.clear()
                grant = Portal(ask, True, old)
                assert grant.replacement == 'fresh'
                selections = [args[-1] for name, args in calls if name.startswith('Select')]
                assert len(selections) == 1 + int(ask)
                assert selections[0]['persist_mode'] == 2
                assert selections[0].get('restore_token') == old
                if ask:
                    assert 'persist_mode' not in selections[1] and 'restore_token' not in selections[1]
            versions[interface] -= 1
            calls.clear()
            assert Portal(ask, True, 'previous').replacement is None
            assert all('restore_token' not in args[-1] and 'persist_mode' not in args[-1]
                       for name, args in calls if name.startswith('Select'))
            versions[interface] += 1
        # An application request must fail closed even if the status lookup
        # on another connection previously succeeded.
        entry = ('kde-authorized', 'remote-desktop')
        permissions[entry] = {APP: ['yes']}
        def blocked():
            calls.clear()
            try:
                Portal(True, system=True)
                raise AssertionError('started without a registered and authorized identity')
            except PermissionError:
                assert not any(name == 'Start' for name, _ in calls)

        blocked()  # No KDE backend owns the bus name.
        assert not calls
        assert bus.call_sync('org.freedesktop.DBus', '/org/freedesktop/DBus', 'org.freedesktop.DBus',
                             'RequestName', V('(su)', ('org.freedesktop.impl.portal.desktop.kde', 4)),
                             None, Gio.DBusCallFlags.NONE, 2000, None).unpack() == (1,)
        registry = 'org.freedesktop.portal.Error.InvalidArgument'
        blocked()
        assert not calls
        registry = None
        select = Portal.request
        def revoke(self, interface, method, *args):
            result = select(self, interface, method, *args)
            if method == 'SelectSources':
                permissions[entry].clear()
            return result
        with patch.object(Portal, 'request', revoke):
            blocked()
            assert calls[-1][0] == 'SelectSources'
        permissions.clear()
        # CLI sessions may still use an interactive portal without a registry.
        registry = 'org.freedesktop.DBus.Error.UnknownMethod'
        assert Portal(True).input
        registry = None
        reply_devices = 1
        assert Portal(True, True).replacement is None
        reply_devices = 3
        replacement = V('s', 'previous')
        assert Portal(False, True, 'previous').replacement == 'previous'
        for replacement in (None, V('u', 1), V('s', '')):
            assert Portal(False, True, 'previous').replacement is None
        replacement = None
        for ask, reply_devices in [(True, None), (True, 1), (True, 2), (False, 3)]:
            limited = Portal(ask)
            assert not limited.input
            try:
                limited.notify('key', [30, 1])
            except PermissionError:
                pass
            else:
                raise AssertionError('input without full consent')
        # Run the exact helper over a private bus, including its binary first packet.
        def first_packet(source_trace=None, ask=True, encoding=None):
            env = {'PATH': '/usr/bin:/bin', 'HOME': home,
                   'DBUS_SESSION_BUS_ADDRESS': os.environ['DBUS_SESSION_BUS_ADDRESS'],
                   'DESKPANE_PORTAL_DIAGNOSTICS': '1'}
            child = subprocess.run(['/usr/bin/python3', '-I', '-c', helper.read_text()] + (['input'] if ask else []),
                                   input=b'', capture_output=True, timeout=5, env=env)
            kind, generation, length = struct.unpack('!cII', child.stdout[:9])
            assert generation == 0 and length <= len(child.stdout) - 9
            # The initial name watch can also report the missing lock service
            # before the helper processes EOF.
            tail = child.stdout[9 + length:]
            assert tail in (b'', struct.pack('!cII', b'L', 0, 1) + b'?')
            assert (child.returncode == 0) == (kind == b'H')
            if response_code is None:
                assert b'deskpane-portal session closed' in child.stderr
                assert b'deskpane-portal Start ' not in child.stderr
            else:
                assert f'deskpane-portal Start {response_code}'.encode() in child.stderr
            assert b'fixture' not in child.stderr and b'Traceback' not in child.stderr
            if source_trace:
                assert f'deskpane-portal source {source_trace}\n'.encode() in child.stderr
            if encoding:
                assert f'deskpane-portal source_encoding {encoding}\n'.encode() in child.stderr
            return kind, child.stdout[9:9 + length]

        # A stale credential is consumed exactly once. Never retry a denial
        # or print the credential. A fresh click starts without it.
        calls.clear()
        response_code = 1
        child = subprocess.run(['/usr/bin/python3', '-I', '-c', helper.read_text(), 'resume'],
                               input=b'"sensitive-fixture"\n', capture_output=True, timeout=5,
                               env=dict(os.environ, DESKPANE_PORTAL_DIAGNOSTICS='1'))
        assert child.stdout[9:] == b'cancelled' and b'sensitive' not in child.stderr + child.stdout
        assert [name for name, _ in calls] == ['CreateSession', 'SelectSources', 'Start']
        assert calls[1][1][-1]['restore_token'] == 'sensitive-fixture'
        reply_devices = 3
        for response_code, category in [(1, b'cancelled'), (2, b'ended'), (None, b'closed')]:
            assert first_packet() == (b'E', category)
        response_code = 0
        for stream_count, reason in [(None, b'missing_streams'), (0, b'stream_count'), (2, b'stream_count')]:
            assert first_packet() == (b'E', reason)
        stream_count = 1
        for node in (0, 0xffffffff):
            assert first_packet() == (b'E', b'stream')
        node = 42
        for source, encoding in [(V('u', 1), 'uint32'), (V('i', 1), 'other_integer'),
                                 (V('v', V('u', 1)), 'nested_variant'), (V('t', 1), 'other_integer')]:
            properties = dict(geometry, source_type=source)
            kind, payload = first_packet('monitor', encoding=encoding)
            assert kind == b'H' and json.loads(payload)[-1] is True
        for source, category in [(V('u', 2), 'window'), (V('u', 4), 'virtual'),
                                 (V('u', 3), 'unknown'), (V('u', 8), 'unknown'),
                                 (V('i', -1), 'unknown'), (V('h', 1), 'invalid_type'),
                                 (V('b', True), 'invalid_type'), (V('d', 1.), 'invalid_type'),
                                 (V('s', 'fixture'), 'invalid_type')]:
            properties = dict(geometry, source_type=source)
            assert first_packet(category) == (b'E', b'source_type')
        for properties, category in [(geometry, 'missing_video_only'),
                                     (dict(geometry, source_type=V('u', 0)), 'unspecified_video_only')]:
            for ask in (True, False):
                kind, payload = first_packet(category, ask)
                assert kind == b'H' and json.loads(payload) == [1280, 800, 1280, 800, False]
            assert not Portal(True).input
        properties = {'source_type': V('u', 1), 'size': V('ai', [1280, 800])}
        assert first_packet() == (b'E', b'geometry')
        for size in [(0, 800), (1, 800), (1280, 1), (2, 16384), (16384, 2), (16385, 800)]:
            properties = {'size': V('(ii)', size), 'source_type': V('u', 1)}
            assert first_packet() == (b'E', b'geometry')
        for size, encoded in [((1279, 799), [1278, 798]), ((1921, 1081), [1280, 720])]:
            properties = {'size': V('(ii)', size), 'source_type': V('u', 1)}
            kind, payload = first_packet()
            assert kind == b'H' and json.loads(payload) == [*encoded, *size, True]
        for properties in ({'source_type': V('u', 1)}, {}):
            kind, payload = first_packet()
            assert kind == b'H' and json.loads(payload) == [1280, 800, 1280, 800, False]
            assert not Portal(True).input

        # A successful grant does not imply a working PipeWire connection.
        # Never connect pipewiresrc to a dummy FD. Simulate a pipeline failure
        # after the real D-Bus FD transfer and check cleanup before any frame.
        module['Gst'].init(None)
        media = module['Media'](Portal(False), False)
        media.emit = lambda *_: None
        with patch.object(media, 'play', side_effect=RuntimeError('fixture')):
            try:
                media.pending.acquire()
                media.command(b'["video",1,30,"bt709"]')
                assert media.failed and media.remote_fd is not None
                os.fstat(media.remote_fd)
            finally:
                media.stop(b'V')
        assert media.remote_fd is None and media.first_video

        check_always(permissions, offer)

        check_video()
        check_timing()
        check_congestion()
        check_resize()
        check_layout_interleaving()
        check_fallback()
        check_i420()
        check_slow_native()
        check_coding_switch()
        check_encoder_timeout()
    finally:
        loop.quit()
        thread.join(timeout=2)


def check_video():
    # Each picture has eight black/white stripes carrying its frame number.
    # Read those numbers back from the real decoded stream, including its tail.
    gst = module['Gst']
    media = module['Media'](None, False)
    frames = queue.Queue()
    reports = []
    packets = []

    def collect(kind, generation, data):
        if kind == b'S':
            reports.append((generation, *struct.unpack('!II', data)))
        else:
            frames.put((generation, data))

    def picture(number, generation=7, repeat=False, unknown=False, padding=0, padded=False):
        row = b''.join(bytes([255 if number & (1 << i) else 0]) * 160 for i in range(8))
        if unknown and not padded:
            row = bytearray(row)
            row[3::4] = bytes([padding]) * 320
            row = bytes(row)
        if padded:
            video = module['GstVideo']
            buf = gst.Buffer.new_wrapped(b'prefix00' + (row + bytes([padding]) * 32) * 200)
            video.buffer_add_video_meta_full(
                buf, video.VideoFrameFlags.NONE, video.VideoFormat.BGRX, 320, 200,
                1, [8, 0, 0, 0], [1312, 0, 0, 0])
        else:
            buf = gst.Buffer.new_wrapped(row * 200)
        buf.pts = gst.CLOCK_TIME_NONE if repeat else number
        buf.offset = number
        if unknown:
            buf.offset = gst.BUFFER_OFFSET_NONE
            buf.pts = gst.CLOCK_TIME_NONE
        media.offer(gst.Sample.new(buf, None, None, None), generation)

    def receive(generation=7):
        current, data = frames.get(timeout=3)
        assert current == generation
        packets.append(data)

    media.emit = collect
    # Replace only the live source. The encoder thread, scheduling and
    # transport credits all follow the production path.
    with patch.object(media, 'play'):
        try:
            media.video(7, 120, 'bt709')
            picture(1)
            receive()
            sps = packets[0].index(b'\x00\x00\x01\x67')
            assert packets[0][sps + 6] == 40
            media.rate(7, 30)
            picture(2)
            receive()
            for n in range(3, 11):
                picture(n)
            media.sent(6)
            time.sleep(.08)
            assert frames.empty()
            media.sent(7)
            receive()
            media.sent(7)
            media.sent(7)
            media.rate(7, 120)
            # Delay one encode while a burst replaces the single pending
            # picture. No subsequent repaint is needed to release the last.
            entered, release = threading.Event(), threading.Event()
            encode = media.encode

            def slow(*args):
                entered.set()
                assert release.wait(2)
                return encode(*args)

            with patch.object(media, 'encode', slow):
                picture(11)
                assert entered.wait(2)
                for n in range(12, 20):
                    picture(n)
                release.set()
                receive()
                receive()
            media.sent(7)
            media.sent(7)
            for _ in range(3):
                time.sleep(.22)
                picture(19, repeat=True)
            assert frames.empty()
            assert sum(count for _, count, _ in reports) == 19
            assert reports[-1] == (7, 0, 120)
            media.video(8, 60, 'bt709')
            media.rate(7, 15)
            picture(20, generation=7)
            picture(21, generation=8)
            receive(8)
            assert reports[-1] == (8, 1, 60)
            media.sent(8)
            picture(22, 8, unknown=True)
            receive(8)
            media.sent(8)
            picture(22, 8, unknown=True, padding=255)
            assert reports[-1] == (8, 0, 60)
            picture(23, 8, unknown=True, padded=True)
            assert reports[-1] == (8, 1, 60)
            receive(8)
            media.sent(8)
            picture(23, 8, unknown=True, padded=True, padding=255)
            assert reports[-1] == (8, 0, 60)
            time.sleep(.05)
            assert frames.empty()

            # A static restart uses the latest cap and the new source's
            # initial picture. Revocation fences both the old and new input.
            media.rate(8, 90)
            media.last_start = 0
            media.first_video = False
            media.pending.acquire()
            media.command(b'["idr"]')
            assert media.fps == 90 and media.latest is None
            picture(24, 8)
            receive(8)
            media.stop(b'V')
            media.rate(8, 120)
            picture(25, 8)
            media.pending.acquire()
            media.command(b'["idr"]')
            assert not media.running and media.latest is None and frames.empty()
        finally:
            media.stop(b'V')

    raw = subprocess.check_output([
        '/usr/bin/ffmpeg', '-loglevel', 'error', '-threads', '1', '-f', 'h264',
        '-r', '30', '-i', 'pipe:0', '-vsync', '0', '-pix_fmt', 'gray', '-f', 'rawvideo', 'pipe:1'],
        input=b''.join(packets), timeout=5)
    for y in (0, 100, 199):
        ids = [sum(1 << i for i in range(8) if raw[start + y * 320 + 40 * i + 20] > 128)
               for start in range(0, len(raw), 320 * 200)]
        assert ids == [1, 2, 10, 11, 19, 21, 22, 23, 24], ids


    # FFmpeg never exceeds 1280x800. Cross a level boundary inside
    # the cap debounce interval and inspect the actual replacement IDR.
    media.set_size((1280, 800))
    with patch.object(media, 'play'):
        try:
            media.video(9, 60, 'bt709')
            for cap, level in [(60, 40), (120, 42)]:
                media.rate(9, cap)
                buf = gst.Buffer.new_wrapped(bytes(1280 * 800 * 4))
                buf.offset = cap
                media.offer(gst.Sample.new(buf, None, None, None), 9)
                receive(9)
                sps = packets[-1].index(b'\x00\x00\x01\x67')
                assert packets[-1][sps + 6] == level
                assert b'\x00\x00\x01\x65' in packets[-1]
        finally:
            media.stop(b'V')


def check_resize():
    events = []
    portal = SimpleNamespace(node=42, size=(1280, 800), canvas_only=False,
                             notify=lambda op, args: events.append((op, args)),
                             pipewire_fd=lambda: os.open('/dev/null', os.O_RDONLY))
    media = module['Media'](portal, False)
    media.try_native = 'openh264'
    packets = []
    media.emit = lambda *args: packets.append(args)

    def send(*args):
        media.pending.acquire()
        media.command(json.dumps(args))

    with patch.object(media, 'play'), patch.object(GLib, 'timeout_add'):
        try:
            media.video(7, 60, 'bt709')
            send('presented', 7, 0, 1)
            send('key', 'key_a', 1)
            send('button', 273, 1)
            media.resize((1920, 1080))
            send('move', 512, 200)
            send('button', 272, 1)
            send('button', 272, 0)
            send('wheel', 1, 2)
            send('key', 'key_b', 1)
            assert sorted(events) == sorted([('button', [273, n]) for n in (0, 1)]
                                             + [('key', [30, n]) for n in (0, 1)])
            events.clear()
            media.resize((1080, 1920))
            media.video_error(media.worker)
            assert packets[-1] == (b'B', 7, struct.pack('!IIIII??', 60, 450, 800, 2, 2, True, True))
            assert media.size == (450, 800)
            for gen, serial in ((7, 1), (6, 2)):
                send('presented', gen, serial, 2)
                send('button', 272, 1)
            assert not events
            send('presented', 7, 2, 2)
            send('move', 512, 200)
            send('button', 272, 1)
            assert events == [('move', [512, 200]), ('button', [272, 1])]
            assert not media.failed
        finally:
            media.stop(b'V')


def check_layout_interleaving():
    rng = random.Random(71)
    for backend in (None, 'vaapi', 'openh264'):
        events, packets = [], []
        portal = SimpleNamespace(node=42, size=(1280, 800), canvas_only=False,
                                 notify=lambda op, args: events.append((op, args)),
                                 pipewire_fd=lambda: os.open('/dev/null', os.O_RDONLY))
        media = module['Media'](portal, False)
        media.try_native = backend
        media.emit = lambda *args: packets.append(args)

        def send(*args):
            media.pending.acquire()
            media.command(json.dumps(args))
            assert not media.failed

        def snapshot():
            kind, gen, data = packets[-1]
            assert kind == b'B' and gen == media.generation
            fps, w, h, layout, opened, mapped, waiting = struct.unpack('!IIIII??', data)
            assert fps == 60 and waiting and mapped == bool(portal.bounds)
            if mapped:
                assert (w, h) == ((450, 800) if portal.bounds[0] == 1080 else (1280, 800))
            return gen, layout, opened

        def click(allowed):
            send('button', 272, 1)
            send('button', 272, 0)
            assert events == ([('button', [272, 1]), ('button', [272, 0])] if allowed else [])
            events.clear()

        with patch.object(media, 'play'), patch.object(GLib, 'timeout_add'):
            try:
                send('video', 7, 60, 'bt709')
                media.resize((1080, 1920))
                stale = media.worker, media.revision
                packets.clear()  # The new Rust route never saw X from stream 7.
                send('stop_video')
                send('video', 8, 60, 'bt709')
                media.reopen(*stale)
                assert snapshot() == (8, 1, 2)
                send('presented', 7, 1, 1)
                click(False)
                if backend:
                    media.video_error(media.worker)
                    send('presented', 8, 1, 2)
                    click(False)
                send('presented', *snapshot())
                click(True)
                for _ in range(12):
                    late = snapshot()
                    for _ in range(5):
                        action = rng.choice(['resize', 'open', 'stop', 'late', 'idr', 'fail'])
                        if action == 'resize':
                            media.resize(rng.choice([(1080, 1920), (1280, 800), None]))
                        elif action == 'open':
                            send('video', media.generation + 1, 60, 'bt709')
                        elif action == 'stop':
                            send('stop_video')
                        elif action == 'late':
                            send('presented', *late)
                        elif action == 'fail' and media.running and media.native:
                            media.video_error(media.worker)
                        elif action == 'idr' and media.running:
                            media.last_start = 0
                            send('idr')
                        if media.running and (media.resizing or media.awaiting_display):
                            click(False)
                    if not portal.bounds:
                        media.resize((1080, 1920))
                    send('video', media.generation + 1, 60, 'bt709')
                    send('presented', *late)
                    click(False)
                    send('presented', *snapshot())
                    click(True)
            finally:
                media.stop(b'V')


def check_congestion():
    media = module['Media'](None, False)
    media.generation = 7
    media.running = True
    media.fps = media.start_fps = 60
    media.unsent = module['WINDOW']
    media.reconfigure_at = 0
    now = [0.]
    frames = []
    opened = []

    def offer(n):
        buf = SimpleNamespace(pts=n, offset=n)
        media.offer(SimpleNamespace(get_buffer=lambda: buf), 7)

    def wait(delay=None):
        assert delay is None
        for n in range(60):
            now[0] += 1 / 60
            offer(len(frames) * 60 + n)
        media.sent(7)

    def emit(kind, generation, n):
        if kind != b'S':
            assert not media.key and media.unsent == module['WINDOW']
            assert abs(now[0] - len(frames) - 1) < 1e-6
            frames.append(n)
            if len(frames) == 20:
                media.running = False

    media.emit = emit
    media.open_encoder = lambda fps, matrix: opened.append(fps)
    media.encode = lambda encoder, sample: (b'V', sample.get_buffer().offset)
    offer(-1)
    with patch.object(module['time'], 'monotonic', side_effect=lambda: now[0]), patch.object(
            media.credit, 'wait', wait):
        media.encode_loop(7, 'bt709')
    assert not media.failed and opened == [60]
    assert frames == list(range(59, 1200, 60))


def check_coding_switch():
    # No portal calls leave this mock. A coded resize never calls video()
    # or changes the input coordinate space, even during the trial.
    events = []
    portal = SimpleNamespace(node=42, size=(2560, 1440), canvas_only=False,
                             notify=lambda op, args: events.append((op, args)),
                             pipewire_fd=lambda: os.open('/dev/null', os.O_RDONLY))
    media = module['Media'](portal, False)
    media.emit = lambda *args: None
    media.try_native = 'vaapi'

    def send(*args):
        media.pending.acquire()
        media.command(json.dumps(args))
        assert not media.failed

    def click():
        send('move', 1280, 720)
        send('button', 272, 1)
        send('button', 272, 0)

    class Trial:
        def __init__(self, backend, coded=None):
            self.coded = coded

        def encode(self, picture, fps, bps, matrix, key):
            assert key and fps == 120
            click()
            return b'K', b'key'

        def close(self):
            pass

        def kill(self):
            pass

    with patch.object(media, 'play'), patch.dict(media.encode_loop.__globals__, Native=Trial):
        try:
            send('video', 7, 120, 'bt709')
            send('presented', 7, 0, 1)
            media.encoder = Trial('vaapi')
            media.mode = (2560, 1440, None)
            click()
            for target in [(1920, 1080), (1280, 720), (2560, 1440)]:
                assert media.replace_encoder(target, None, 120, 16_000_000, 'bt709') == (b'Z', b'key')
                click()
            previous = media.encoder
            with patch.object(Trial, 'encode', side_effect=TimeoutError):
                assert media.replace_encoder((1920, 1080), None, 120, 16_000_000, 'bt709') is None
            assert media.trial is None and media.encoder is previous and media.key
            assert media.open_id == 1 and not media.awaiting_display
            assert events == [('move', [1280, 720]), ('button', [272, 1]), ('button', [272, 0])] * 7
        finally:
            media.stop(b'V')


def check_slow_native():
    media = module['Media'](None, False)
    media.native = 'openh264'
    media.generation = 7
    media.running = True
    media.fps = media.start_fps = 120
    clock, frames = [0.], []

    def offer(n):
        buf = SimpleNamespace(pts=n, offset=n)
        media.offer(SimpleNamespace(get_buffer=lambda: buf), 7)

    class Slow:
        def __init__(self, backend):
            assert backend == 'openh264'

        def encode(self, sample, fps, bps, matrix, key):
            n = sample.get_buffer().offset
            for i in range(1, 5):
                clock[0] += 1 / fps
                offer(n + i)
            return b'V', n

    def emit(kind, generation, data):
        if kind == b'V':
            frames.append(data)
            media.sent(generation)
            if len(frames) == 50:
                media.running = False

    media.emit = emit
    with patch.dict(media.encode_loop.__globals__, Native=Slow,
                    sample_format=lambda _: (320, 200, None)), patch.object(
            module['time'], 'monotonic', side_effect=lambda: clock[0]):
        offer(0)
        media.encode_loop(7, 'bt709')
    assert frames == list(range(0, 200, 4))


def check_i420():
    gst, video = module['Gst'], module['GstVideo']
    caps = gst.Caps.from_string('video/x-raw,format=I420,width=320,height=200,framerate=60/1')
    media = module['Media'](None, False)
    media.running = True
    media.native = 'openh264'
    media.fps = 60
    media.generation = 1
    reports = []
    media.emit = lambda _, gen, data: reports.append(struct.unpack('!II', data))
    for pad, chroma in [(0, 128), (99, 128), (99, 127)]:
        rows = [(bytes([val]) * width + bytes([pad]) * 8) * height
                for val, width, height in [(16, 320, 200), (128, 160, 100), (chroma, 160, 100)]]
        buf = gst.Buffer.new_wrapped(b'prefix00' + b''.join(rows))
        video.buffer_add_video_meta_full(
            buf, video.VideoFrameFlags.NONE, video.VideoFormat.I420, 320, 200, 3,
            [8, 65608, 82408, 0], [328, 168, 168, 0])
        sample = gst.Sample.new(buf, caps, None, None)
        with module['i420'](sample) as raw:
            assert raw == bytes([16]) * 64000 + bytes([128]) * 16000 + bytes([chroma]) * 16000
        media.offer(sample, 1)
    assert reports == [(1, 60), (0, 60), (1, 60)]


def check_fallback():
    # No display or GPU. Drive the real state transitions for failed open,
    # failed trial and loss after startup. Keep the original grant and credit.
    for started in (False, True):
        portal = SimpleNamespace(node=42, size=(1920, 1080), canvas_only=False,
                                 pipewire_fd=lambda: os.open('/dev/null', os.O_RDONLY))
        media = module['Media'](portal, False)
        media.try_native = 'vaapi'
        packets = []
        media.emit = lambda *args: packets.append(args)
        with patch.object(media, 'play'):
            try:
                media.video(7, 120, 'bt709', 60, 16_000_000)
                assert media.native == 'vaapi'
                old = media.worker
                media.video_error(old)
                assert media.native == 'openh264' and media.running
                media.video_error(old)
                assert media.native == 'openh264'
                worker = media.worker
                if started:
                    media.first_video = False
                    media.unsent = 1
                    media.pending.acquire()
                    media.command(b'["bps",7,4000000]')
                    assert media.bps == 4_000_000
                    media.pending.acquire()
                    media.command(b'["bps",6,16000000]')
                    assert media.bps == 4_000_000
                media.video_error(worker)
                assert media.portal is portal and media.running and not media.native
                assert media.unsent == int(started)
                assert not worker.is_alive() and media.fps == 120 and media.generation == 7
                assert packets == [
                    (b'B', 7, struct.pack('!IIIII??', 120, 1280, 720, 0, n, True, True))
                    for n in (1, 2, 3)]
                replacement = media.worker
                media.video_error(worker)
                media.check_first(worker)
                assert not media.failed and media.worker is replacement
                media.video(8, 60, 'bt709')
                assert not media.native and not media.unsent
                media.video_error(replacement)
                assert not media.failed
            finally:
                media.stop(b'V')

    media = module['Media'](portal, False)
    media.try_native = 'openh264'
    media.emit = lambda *_: None
    with patch.object(media, 'play', side_effect=[OSError('open'), None]):
        try:
            media.video(7, 60, 'bt709')
            assert media.running and not media.native and not media.failed
        finally:
            media.stop(b'V')


def check_timing():
    # Run the actual worker synchronously. No repaint after the burst can
    # wake it, so the final picture must be released by its own deadline.
    media = module['Media'](None, False)
    media.running = True
    media.generation = 7
    media.fps = media.start_fps = 30
    media.reconfigure_at = 0
    clock = [10.]
    sent = []
    opened = []

    def offer(n):
        buf = SimpleNamespace(pts=n, offset=n)
        media.offer(SimpleNamespace(get_buffer=lambda: buf), 7)

    def wait(delay=None):
        assert delay is not None and 0 < delay < .04
        clock[0] += delay

    def emit(kind, generation, n):
        if kind == b'S':
            return
        sent.append((n, clock[0]))
        media.sent(generation)
        if n == 1:
            clock[0] += .001
            offer(2)
            offer(3)
        elif n == 3:
            for fps in range(40, 121):
                media.rate(7, fps)
            offer(4)
        elif n < 20:
            offer(n + 1)
        else:
            media.running = False

    media.emit = emit
    media.open_encoder = lambda fps, matrix: opened.append(fps)
    media.encode = lambda encoder, sample: (b'V', sample.get_buffer().offset)
    offer(1)
    with patch.object(module['time'], 'monotonic', side_effect=lambda: clock[0]), \
            patch.object(media.credit, 'wait', wait):
        media.encode_loop(7, 'bt709')
    assert not media.failed and opened == [30, 120], opened
    assert [n for n, _ in sent] == [1, *range(3, 21)]
    for index, (_, at) in enumerate(sent[1:]):
        assert abs(at - (10 + 1 / 30 + index / 120)) < 1e-7, sent


def check_encoder_timeout():
    def stall():
        return subprocess.Popen(['/usr/bin/python3', '-c', 'import time; time.sleep(10)'],
                                stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE)

    with stall() as encoder:
        try:
            for header in (b'', b'0,0,0,1,7,0\n'):
                # Missing first header and a later truncated payload.
                with tempfile.TemporaryFile() as meta:
                    if header:
                        meta.write(header)
                        meta.seek(0)
                    pipes = SimpleNamespace(stderr=meta if header else encoder.stderr,
                                            stdout=encoder.stdout)
                    try:
                        module['read_packet'](pipes, time.monotonic() + .05)
                    except TimeoutError:
                        continue
                    raise AssertionError('missing deadline')
        finally:
            encoder.kill()

    gst = module['Gst']
    for interrupt in (False, True):
        media = module['Media'](None, False)
        media.emit = lambda *_: None
        media.size = (1280, 800)
        with patch.object(media, 'play'), patch.object(media, 'open_encoder',
                                                       side_effect=lambda *_: stall()), \
                patch.dict(media.encode.__globals__, START_TIMEOUT=5 if interrupt else .1):
            try:
                media.video(7, 120, 'bt709')
                buf = gst.Buffer.new_wrapped(bytes(1280 * 800 * 4))
                media.offer(gst.Sample.new(buf, None, None, None), 7)
                if interrupt:
                    time.sleep(.1)
                    start = time.monotonic()
                    media.stop(b'V')
                    assert time.monotonic() - start < 1 and not media.failed
                else:
                    media.worker.join(2)
                    assert media.failed and not media.worker.is_alive()
            finally:
                media.stop(b'V')


if __name__ == '__main__':
    with subprocess.Popen(['/usr/bin/dbus-daemon', '--session', '--nofork', '--print-address'],
                          stdout=subprocess.PIPE, text=True) as daemon:
        try:
            address = daemon.stdout.readline().strip()
            assert address.startswith('unix:')
            os.environ['DBUS_SESSION_BUS_ADDRESS'] = address
            with tempfile.TemporaryDirectory() as home:
                os.environ['HOME'] = home
                check(home)
            print('Private portal test passed')
        finally:
            daemon.terminate()
