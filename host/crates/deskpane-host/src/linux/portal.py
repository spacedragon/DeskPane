"""One local portal session. Only inherited pipes speak to Host."""
from contextlib import contextmanager
import json
import os
import secrets
import socket
import select
import struct
import subprocess
import sys
import threading
import time

import gi

gi.require_version('Gst', '1.0')
gi.require_version('GstVideo', '1.0')
from gi.repository import Gio, GLib, Gst, GstVideo

ROOT = '/org/freedesktop/portal/desktop'
BUS = 'org.freedesktop.portal.Desktop'
CAST = 'org.freedesktop.portal.ScreenCast'
REMOTE = 'org.freedesktop.portal.RemoteDesktop'
REGISTRY = 'org.freedesktop.host.portal.Registry'
# The name of the desktop entry and of the window.
APP = 'io.github.spacedragon.DeskPane'
V = GLib.Variant


def trace(stage, result):
    # Only constant stage names and allowlisted outcomes. stdout is binary.
    if os.environ.get('DESKPANE_PORTAL_DIAGNOSTICS') == '1':
        try:
            print(f'deskpane-portal {stage} {result}', file=sys.stderr, flush=True)
        except OSError:
            pass


class RequestEnded(PermissionError):
    pass


class InvalidStream(ValueError):
    pass


def monitor_source(properties):
    # Keep the wire type until validation. unpack() also maps a D-Bus
    # handle to int, and Python bool compares equal to 1.
    source = properties.lookup_value('source_type', None)
    if source is None:
        trace('source', 'missing_video_only')
        return False
    if source.get_type_string() == 'v':
        trace('source_encoding', 'nested_variant')
    for _ in range(4):
        if source.get_type_string() != 'v':
            break
        source = source.get_variant()
    if source.get_type_string() not in ('y', 'n', 'q', 'i', 'u', 'x', 't'):
        trace('source', 'invalid_type')
        raise InvalidStream('source_type')
    trace('source_encoding', 'uint32' if source.get_type_string() == 'u' else 'other_integer')
    value = source.unpack()
    if value == 1:
        trace('source', 'monitor')
        return True
    if value == 0:
        # Unspecified, not proof of a monitor. As for pre-v3 replies, only
        # consume the single node granted for our monitor-only request.
        trace('source', 'unspecified_video_only')
        return False
    trace('source', {2: 'window', 4: 'virtual'}.get(value, 'unknown'))
    raise InvalidStream('source_type')


def packet(kind, generation, payload):
    sys.stdout.buffer.write(struct.pack('!cII', kind, generation, len(payload)))
    sys.stdout.buffer.write(payload)
    sys.stdout.buffer.flush()


class Portal:
    def persistence(self, token):
        try:
            reply = self.bus.call_sync(
                BUS, ROOT, 'org.freedesktop.DBus.Properties', 'Get',
                V('(ss)', (self.interface, 'version')), GLib.VariantType.new('(v)'),
                Gio.DBusCallFlags.NONE, 2000, None)
            version = reply.get_child_value(0).get_variant()
            minimum = 2 if self.interface == REMOTE else 4
            if version.get_type_string() != 'u' or version.get_uint32() < minimum:
                return {}
        except GLib.Error:
            return {}
        options = {'persist_mode': V('u', 2)}
        if token:
            options['restore_token'] = V('s', token)
        return options

    def identify(self):
        # Without this the portal derives the identity from the way the Host was
        # started, and consent given to one identity is unknown to the others.
        # Must come first on a connection. Older portals do not offer it.
        try:
            self.bus.call_sync(BUS, ROOT, REGISTRY, 'Register', V('(sa{sv})', (APP, {})),
                               None, Gio.DBusCallFlags.NONE, 3000, None)
            trace('identity', 'registered')
            return True
        except GLib.Error:
            trace('identity', 'unavailable')
            return False

    def require_permission(self):
        kde = self.bus.call_sync(
            'org.freedesktop.DBus', '/org/freedesktop/DBus', 'org.freedesktop.DBus',
            'NameHasOwner', V('(s)', ('org.freedesktop.impl.portal.desktop.kde',)),
            None, Gio.DBusCallFlags.NONE, 2000, None)
        if not kde.unpack()[0]:
            raise PermissionError('KDE portal unavailable')
        store = 'org.freedesktop.impl.portal.PermissionStore'
        reply = self.bus.call_sync(
            store, '/' + store.replace('.', '/'), store, 'Lookup',
            V('(ss)', ('kde-authorized', 'remote-desktop')),
            GLib.VariantType.new('(a{sas}v)'), Gio.DBusCallFlags.NONE, 2000, None)
        if reply.unpack()[0].get(APP) != ['yes']:
            raise PermissionError('sharing permission missing')

    def permission_changed(self, bus, sender, path, interface, signal, params):
        table, entry, deleted, _, permissions = params.unpack()
        if table == 'kde-authorized' and entry == 'remote-desktop':
            if deleted or permissions.get(APP) != ['yes']:
                self.closed()

    def watch_layout(self):
        # KWin can keep streaming a rectangle at the old coordinates. Stop
        # before accepting input against a different monitor arrangement.
        try:
            gi.require_version('Gdk', '3.0')
            from gi.repository import Gdk
            self.display = Gdk.Display.get_default()
            if not self.display:
                return
            self.display.connect('monitor-added', self.closed)
            self.display.connect('monitor-removed', self.closed)
            self.monitors = [self.display.get_monitor(i)
                             for i in range(self.display.get_n_monitors())]
            for monitor in self.monitors:
                monitor.connect('notify::geometry', self.mode_changed)
                monitor.connect('notify::scale-factor', self.mode_changed)
                monitor.connect('notify::refresh-rate', self.mode_changed)
        except (ImportError, ValueError, AttributeError):
            trace('layout', 'unavailable')

    def mode_changed(self, monitor, *_):
        # Only a single, surviving output has unambiguous portal coordinates.
        if len(self.monitors) != 1 or not self.ready or not self.resize:
            self.closed()
        rect = monitor.get_geometry()
        self.resize((rect.width, rect.height))

    def __init__(self, allow_input, resume=False, token=None, system=False):
        self.ready = False
        self.resize = None
        self.bounds = None
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        registered = self.identify()
        if system:
            if not registered:
                raise PermissionError('unregistered application')
            store = 'org.freedesktop.impl.portal.PermissionStore'
            self.bus.signal_subscribe(store, store, 'Changed', '/' + store.replace('.', '/'),
                                      'kde-authorized', Gio.DBusSignalFlags.NONE,
                                      self.permission_changed)
            self.require_permission()
        if system or 'vaapi' in sys.argv:
            self.watch_layout()
        self.interface = REMOTE if allow_input else CAST
        self.path = self.request(self.interface, 'CreateSession', '', (), {
            'session_handle_token': V('s', 'dp' + secrets.token_hex(12)),
        }).unpack()['session_handle']
        # The screen and audio grant both end if the portal itself disappears.
        self.ready = False
        self.bus.connect('closed', self.closed)
        Gio.bus_watch_name_on_connection(self.bus, BUS, Gio.BusNameWatcherFlags.NONE,
                                         None, self.closed)
        self.bus.signal_subscribe(BUS, 'org.freedesktop.portal.Session', 'Closed',
                                  self.path, None, Gio.DBusSignalFlags.NONE,
                                  self.closed)
        # Combined sessions must use RemoteDesktop exclusively for persistence.
        options = self.persistence(token) if resume else {}
        if resume:
            trace('persistence', 'unsupported' if not options else 'restore' if token else 'request')
        if allow_input:
            self.request(REMOTE, 'SelectDevices', 'o', (self.path,), {'types': V('u', 3), **options})
        self.request(CAST, 'SelectSources', 'o', (self.path,), {
            'types': V('u', 1), 'multiple': V('b', False), 'cursor_mode': V('u', 2),
            **({} if allow_input else options),
        })
        if system:
            self.require_permission()
        result = self.request(self.interface, 'Start', 'os', (self.path, ''), {})
        streams = result.lookup_value('streams', None)
        if streams is None:
            raise InvalidStream('missing_streams')
        if streams.get_type_string() != 'a(ua{sv})':
            raise InvalidStream('stream')
        if streams.n_children() != 1:
            raise InvalidStream('stream_count')
        stream = streams.get_child_value(0)
        self.node = stream.get_child_value(0).get_uint32()
        if self.node in (0, 0xffffffff):
            raise InvalidStream('stream')
        properties = stream.get_child_value(1)
        monitor = monitor_source(properties)
        devices = result.lookup_value('devices', GLib.VariantType.new('u'))
        self.input = allow_input and monitor and devices is not None and devices.get_uint32() & 3 == 3
        # ScreenCast.Start may omit the compositor-space size. Use a padded
        # video canvas only, never map pointer coordinates to guessed bounds.
        size = properties.lookup_value('size', None)
        self.canvas_only = size is None
        if size is not None and size.get_type_string() != '(ii)':
            raise InvalidStream('geometry')
        self.size = (1280, 800) if self.canvas_only else size.unpack()
        if not all(2 <= n <= 16384 for n in self.size):
            raise InvalidStream('geometry')
        if self.canvas_only:
            self.input = False
            trace('stream', 'video_only_canvas')
        self.replacement = None
        if options and monitor and self.input == allow_input:
            value = result.lookup_value('restore_token', GLib.VariantType.new('s'))
            if value is not None:
                candidate = value.unpack()
                # Some portal versions reissue the same opaque string. Only
                # trust an explicit Start result, never reuse a missing token.
                if candidate and len(candidate.encode()) <= 4096:
                    self.replacement = candidate

    def closed(self, *_):
        # Session.Closed can precede Request.Response on cancellation. Never
        # wait for another signal or infer a response code from closure.
        trace('session', 'closed')
        try:
            if not self.ready:
                packet(b'E', 0, b'closed')
        finally:
            os._exit(1)

    def request(self, interface, method, signature, args, options):
        token = 'dp' + secrets.token_hex(12)
        options['handle_token'] = V('s', token)
        sender = self.bus.get_unique_name()[1:].replace('.', '_')
        path = f'{ROOT}/request/{sender}/{token}'
        wait = GLib.MainLoop()
        response = []

        def received(bus, sender, path, interface, signal, params):
            if params.get_type_string() == '(ua{sv})':
                response.extend((params.get_child_value(0).get_uint32(), params.get_child_value(1)))
            else:
                response.append(None)
            wait.quit()

        sub = self.bus.signal_subscribe(BUS, 'org.freedesktop.portal.Request', 'Response',
                                        path, None, Gio.DBusSignalFlags.NONE, received)
        try:
            params = V('(' + signature + 'a{sv})', (*args, options))
            reply = self.bus.call_sync(BUS, ROOT, interface, method, params, None,
                                       Gio.DBusCallFlags.NONE, 5000, None)
            if reply.unpack() != (path,):
                raise RuntimeError('unexpected portal request handle')
            if not response:
                wait.run()
            code = response[0]
            trace(method, code if code in (0, 1, 2) else 'unknown')
            if code != 0:
                raise RequestEnded('cancelled' if code == 1 else 'ended')
            return response[1]
        finally:
            self.bus.signal_unsubscribe(sub)

    def pipewire_fd(self):
        reply, fds = self.bus.call_with_unix_fd_list_sync(
            BUS, ROOT, CAST, 'OpenPipeWireRemote', V('(oa{sv})', (self.path, {})),
            None, Gio.DBusCallFlags.NONE, 5000, None, None)
        fd = fds.get(reply.unpack()[0])
        if fd < 0:
            raise RuntimeError('invalid PipeWire fd')
        return fd

    def watch_lock(self, report):
        # A lock service can restart independently of the portal. An answer
        # belongs only to the unique owner that was asked, and only until
        # that owner sends a more recent signal or loses the name.
        name = 'org.freedesktop.ScreenSaver'
        subscription = None
        generation = 0

        def invalidate(*_):
            nonlocal subscription, generation
            generation += 1
            report(None)
            if subscription is not None:
                self.bus.signal_unsubscribe(subscription)
                subscription = None

        def appeared(bus, _name, owner):
            nonlocal subscription, generation
            invalidate()
            grant = generation
            signalled = False

            def changed(_bus, sender, _path, _interface, _signal, params):
                nonlocal signalled
                if generation == grant and sender == owner:
                    signalled = True
                    report(params.unpack()[0] if params.get_type_string() == '(b)' else None)

            def queried(connection, result):
                try:
                    locked = connection.call_finish(result).unpack()[0]
                except GLib.Error:
                    trace('lock', 'unknown')
                    return
                if generation == grant and not signalled:
                    report(locked)

            subscription = bus.signal_subscribe(
                owner, name, 'ActiveChanged', None, None, Gio.DBusSignalFlags.NONE, changed)
            bus.call(owner, '/org/freedesktop/ScreenSaver', name, 'GetActive', None,
                     GLib.VariantType.new('(b)'), Gio.DBusCallFlags.NO_AUTO_START,
                     1000, None, queried)

        Gio.bus_watch_name_on_connection(self.bus, name, Gio.BusNameWatcherFlags.NONE,
                                         appeared, invalidate)

    def notify(self, operation, args):
        if not self.input:
            raise PermissionError('input was not authorized')
        method, signature = {
            'key': ('KeyboardKeycode', 'iu'), 'button': ('PointerButton', 'iu'),
            'move': ('PointerMotionAbsolute', 'udd'), 'wheel': ('PointerAxis', 'dd'),
        }[operation]
        if operation == 'move':
            if self.bounds:
                args = [min(new - 1, (x + 0.5) * new / old)
                        for x, old, new in zip(args, self.size, self.bounds)]
            args = [self.node, *args]
        self.bus.call_sync(BUS, ROOT, REMOTE, 'Notify' + method,
                           V('(oa{sv}' + signature + ')', (self.path, {}, *args)), None,
                           Gio.DBusCallFlags.NONE, 1000, None)


# Linux evdev physical codes, independent of the local keyboard layout.
KEYS = {f'key_{c}': i for start, row in [(16, 'qwertyuiop'), (30, 'asdfghjkl'), (44, 'zxcvbnm')]
        for i, c in enumerate(row, start)}
KEYS.update({f'digit{i % 10}': i + 1 for i in range(1, 11)})
KEYS.update({f'f{i}': i + 58 for i in range(1, 11)})
KEYS.update(escape=1, minus=12, equal=13, backspace=14, tab=15, bracket_left=26,
            bracket_right=27, enter=28, control_left=29, semicolon=39, quote=40,
            backquote=41, shift_left=42, backslash=43, comma=51, period=52, slash=53,
            shift_right=54, alt_left=56, space=57, caps_lock=58, f11=87, f12=88,
            control_right=97, alt_right=100, home=102, arrow_up=103, page_up=104,
            arrow_left=105, arrow_right=106, end=107, arrow_down=108, page_down=109,
            insert=110, delete=111, meta_left=125, meta_right=126)


# One picture being encoded and one in transport can fill both slots.
# Only an unencoded picture may be replaced without breaking the chain.
WINDOW = 2
PACKET_TIMEOUT = 2.0
START_TIMEOUT = 5.0


def write_picture(encoder, data, deadline):
    # A stopped reader must not pin the capture worker. Killing the child
    # during stop also wakes select on the pipe's closed read end.
    fd = encoder.stdin.fileno()
    os.set_blocking(fd, False)
    remaining = memoryview(data)
    while remaining:
        left = deadline - time.monotonic()
        if left <= 0 or not select.select([], [fd], [], left)[1]:
            raise TimeoutError('encoder input')
        remaining = remaining[os.write(fd, remaining):]


def read_packet(encoder, deadline):
    def read(pipe, count):
        left = deadline - time.monotonic()
        if left <= 0 or not select.select([pipe], [], [], left)[0]:
            raise TimeoutError('encoder packet')
        part = os.read(pipe.fileno(), count)
        if not part:
            raise EOFError('encoder packet')
        return part

    # Only one picture is submitted at a time. There can be no following
    # packet header in this pipe until the worker writes another picture.
    header = bytearray()
    while True:
        header.extend(read(encoder.stderr, 1024))
        if len(header) > 4096:
            raise RuntimeError('invalid packet header')
        if header.endswith(b'\n') and not header.splitlines()[-1].startswith(b'#'):
            break
    size = int(header.splitlines()[-1].split(b',')[4])
    if not 0 < size <= 2_000_000:
        raise RuntimeError('invalid packet size')
    data = bytearray()
    while len(data) < size:
        data.extend(read(encoder.stdout, size - len(data)))
    return bytes(data)


@contextmanager
def picture_data(buf, size):
    width, height = size
    row = width * 4
    meta = GstVideo.buffer_get_video_meta(buf)
    offset, stride = (meta.offset[0], meta.stride[0]) if meta else (0, row)
    end = offset + (height - 1) * stride
    if abs(stride) < row or min(offset, end) < 0 or max(offset, end) + row > buf.get_size():
        raise RuntimeError('invalid raw stride')
    ok, mapped = buf.map(Gst.MapFlags.READ)
    if not ok:
        raise RuntimeError('unreadable picture')
    try:
        data = memoryview(mapped.data)
        if stride == row:
            yield data[offset:offset + row * height]
        else:
            yield b''.join(data[start:start + row]
                           for start in range(offset, end + stride, stride))
    finally:
        buf.unmap(mapped)


def same_picture(previous, current, size):
    # The fourth byte of packed BGRx is padding, not a color channel.
    with picture_data(previous, size) as first, picture_data(current, size) as second:
        a, b = bytes(first), bytes(second)
        return a == b or all(a[i::4] == b[i::4] for i in range(3))


def sample_format(sample):
    caps = sample.get_caps().get_structure(0)
    return (caps.get_value('width'), caps.get_value('height'), caps.get_fraction('max-framerate'))


@contextmanager
def i420(sample):
    buf = sample.get_buffer()
    info = GstVideo.buffer_get_video_meta(buf) or GstVideo.VideoInfo.new_from_caps(sample.get_caps())
    w, h, _ = sample_format(sample)
    if w % 2 or h % 2 or not (16 <= w <= 4096 and 16 <= h <= 4096):
        raise RuntimeError('unsupported I420 dimensions')
    ok, mapped = buf.map(Gst.MapFlags.READ)
    if not ok:
        raise RuntimeError('unreadable I420')
    try:
        data = memoryview(mapped.data)
        n = w * h
        if (list(info.stride[:3]) == [w, w // 2, w // 2]
                and list(info.offset[:3]) == [0, n, n + n // 4] and len(data) >= n * 3 // 2):
            yield data[:n * 3 // 2]
            return
        rows = []
        for i, scale in enumerate([1, 2, 2]):
            width, height = w // scale, h // scale
            start, step = info.offset[i], info.stride[i]
            last = start + (height - 1) * step
            if abs(step) < width or min(start, last) < 0 or max(start, last) + width > len(data):
                raise RuntimeError('invalid I420 plane')
            rows.extend(data[j:j + width] for j in range(start, last + step, step))
        yield b''.join(rows)
    finally:
        buf.unmap(mapped)


class Native:
    def __init__(self, backend, coded=None):
        self.coded = coded
        self.scaler = None
        self.raw = None
        self.backend = backend
        self.socket, child = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        with child:
            # Execute the same inode even when an update replaced the installed file.
            self.process = subprocess.Popen(
                [f'/proc/{os.getppid()}/exe', f'--portal-{backend}', str(os.getpid())],
                stdin=child, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        self.fresh = True

    def kill(self):
        self.process.kill()

    def close(self):
        self.kill()
        self.process.wait()
        self.process.stdout.close()
        self.socket.close()
        if self.scaler:
            self.scaler.set_state(Gst.State.NULL)
        if self.raw is not None:
            os.close(self.raw)

    def scaled(self, sample):
        # Process only the selected sample. There is one synchronous request
        # at a time, so the scaler cannot accumulate a queue of old pictures.
        if self.scaler is None:
            w, h = self.coded
            self.scaler = Gst.parse_launch(
                'appsrc name=source format=time ! videoscale add-borders=false ! '
                f'video/x-raw,format=I420,width={w},height={h} ! '
                'appsink name=result sync=false enable-last-sample=false')
            self.source = self.scaler.get_by_name('source')
            self.source.set_property('caps', sample.get_caps())
            self.result = self.scaler.get_by_name('result')
            self.scaler.set_state(Gst.State.PLAYING)
        if self.source.emit('push-buffer', sample.get_buffer()) != Gst.FlowReturn.OK:
            raise RuntimeError('scale input')
        scaled = self.result.emit('try-pull-sample', Gst.SECOND)
        if scaled is None or sample_format(scaled)[:2] != self.coded:
            raise RuntimeError('scale output')
        return scaled

    def surface(self, sample):
        if self.backend == 'openh264':
            # The encoder replies before this anonymous file can be reused.
            if self.raw is None:
                self.raw = os.memfd_create('deskpane-i420')
            with i420(sample) as data:
                if os.pwrite(self.raw, data, 0) != len(data):
                    raise RuntimeError('short I420 write')
            return self.raw, 0, 0
        from gi.repository import GstAllocators
        buf = sample.get_buffer()
        meta = GstVideo.buffer_get_video_meta(buf)
        mem = buf.peek_memory(0)
        if buf.n_memory() != 1 or not GstAllocators.is_dmabuf_memory(mem) or not meta:
            raise RuntimeError('unsupported surface')
        fd = GstAllocators.dmabuf_memory_get_fd(mem)
        return fd, mem.offset + meta.offset[0], meta.stride[0]

    def encode(self, sample, fps, bps, matrix, key):
        if self.coded and self.backend == 'openh264':
            sample = self.scaled(sample)
        source = sample_format(sample)[:2]
        w, h = self.coded or source
        fd, offset, pitch = self.surface(sample)
        args = struct.pack('<10I', w, h, offset, pitch,
                           fps, bps, matrix == 'bt709', key, *source)
        deadline = time.monotonic() + (START_TIMEOUT if self.fresh else PACKET_TIMEOUT)
        socket.send_fds(self.socket, [args], [fd])

        def read(n):
            data = bytearray()
            while len(data) < n:
                wait = deadline - time.monotonic()
                if wait <= 0 or not select.select([self.process.stdout], [], [], wait)[0]:
                    raise TimeoutError()
                chunk = os.read(self.process.stdout.fileno(), n - len(data))
                if not chunk:
                    raise EOFError()
                data.extend(chunk)
            return data

        length, = struct.unpack('!I', read(4))
        if not 0 < length <= 8 * 1024 * 1024:
            raise RuntimeError('invalid packet')
        data = read(length)
        if self.fresh:
            self.fresh = False
            kind = b'O' if self.backend == 'openh264' else b'K'
            return kind, struct.pack('!IIII', w, h, fps, bps) + data
        return (b'I' if b'\x00\x00\x01\x65' in data else b'V'), data


def software_level(size, fps):
    w, h = size
    blocks = ((w + 15) // 16) * ((h + 15) // 16)
    for level, picture, rate in [(40, 8192, 245760), (42, 8704, 522240),
                                 (50, 22080, 589824), (51, 36864, 983040),
                                 (52, 36864, 2073600)]:
        if blocks <= picture and blocks * fps <= rate:
            return level
    raise InvalidStream('level')


class Media:
    def __init__(self, portal, audio):
        self.portal = portal
        self.audio = audio
        self.output = threading.Lock()
        self.pipelines = {}
        self.encoder = None
        self.trial = None
        self.scale_to = None
        self.native = None
        self.try_native = 'vaapi' if portal and 'vaapi' in sys.argv and not portal.canvas_only else None
        self.bps = 0
        self.key = False
        self.mode = None
        self.resizing = False
        self.layout = 0
        self.open_id = 0
        self.convert_start = None
        self.awaiting_display = False
        self.held = set()
        self.revision = 0
        self.fresh_encoder = True
        self.remote_fd = None
        self.first_video = True
        self.loop = GLib.MainLoop()
        self.failed = False
        self.pending = threading.BoundedSemaphore(64)
        self.video_args = None
        self.last_start = 0
        self.credit = threading.Condition()
        self.generation = None
        self.unsent = 0
        self.worker = None
        self.latest = None
        self.pending_picture = False
        self.running = False
        self.set_size(portal.size if portal else (320, 200))

    def set_size(self, bounds):
        w, h = bounds
        # Keep the original logical bounds for input. Only the encoder needs
        # even dimensions. Reject ultrathin streams instead of distorting them.
        self.size = (min(w, 1280, 800 * w // h) & ~1,
                     min(h, 800, 1280 * h // w) & ~1)
        # Require at least one macroblock in each direction. Tiny raw
        # inputs can leave FFmpeg probing until a second frame arrives.
        if min(self.size) < 16:
            raise InvalidStream('geometry')

    def emit(self, kind, generation, payload):
        with self.output:
            packet(kind, generation, payload)
            if kind in (b'I', b'V', b'K', b'O') and self.first_video:
                self.first_video = False
                trace('video', 'first_packet')

    def offer(self, sample, generation):
        buf = sample.get_buffer()
        with self.credit:
            if not self.running or generation != self.generation:
                return
            if self.resizing:
                return
            if self.native:
                mode = sample_format(sample)
                if self.mode and mode[:2] != self.mode[:2]:
                    # A DMA format alone says nothing about logical coordinates.
                    self.resizing = True
                    GLib.idle_add(self.unmapped, self.worker, self.layout)
                    return
                if mode != self.mode:
                    self.mode = mode
                    self.latest = None
                    self.revision += 1
            # A new sequence counts even when the pixels happen to match.
            # Only compare pixels when neither sequence nor PTS is known.
            repeat = False
            if self.latest is not None and buf.pts == Gst.CLOCK_TIME_NONE:
                if buf.offset == Gst.BUFFER_OFFSET_NONE:
                    if self.native == 'openh264':
                        with i420(self.latest) as old, i420(sample) as new:
                            repeat = old == new
                    else:
                        size = self.mode[:2] if self.native else self.size
                        repeat = same_picture(self.latest.get_buffer(), buf, size)
                else:
                    repeat = self.offset == buf.offset
            if not repeat:
                self.offset = buf.offset
                self.latest = sample
                self.pending_picture = True
                self.credit.notify()
            report = struct.pack('!II', int(not repeat), self.fps)
        self.emit(b'S', generation, report)

    def rate(self, generation, fps):
        with self.credit:
            if generation == self.generation and self.running:
                requested = self.start_fps if fps is None else min(480, max(15, fps))
                if requested == self.fps:
                    return
                self.fps = requested
                # Sampling follows immediately. Let a rapid series of caps
                # settle before replacing the running FFmpeg process.
                self.reconfigure_at = time.monotonic() + 0.12
                self.credit.notify()

    def sent(self, generation):
        with self.credit:
            if generation == self.generation:
                self.unsent = max(0, self.unsent - 1)
                self.credit.notify()

    def converting(self, pad, info):
        # videoconvert pushes synchronously on the same streaming thread.
        self.convert_start = time.monotonic_ns()
        return Gst.PadProbeReturn.OK

    def sample(self, sink, kind, generation):
        sample = sink.emit('pull-sample')
        if not sample:
            return Gst.FlowReturn.EOS
        try:
            if kind == b'R':
                if self.convert_start is not None:
                    sample.convert_us = (time.monotonic_ns() - self.convert_start) // 1000
                    self.convert_start = None
                self.offer(sample, generation)
            else:
                buf = sample.get_buffer()
                self.emit(kind, generation, buf.extract_dup(0, buf.get_size()))
        except BrokenPipeError:
            self.loop.quit()
            return Gst.FlowReturn.ERROR
        except Exception:
            GLib.idle_add(self.video_error, self.worker)
            return Gst.FlowReturn.ERROR
        return Gst.FlowReturn.OK

    def open_encoder(self, fps, matrix):
        w, h = self.size
        # Give x264 the actual sampling period for its 3.5 Mbps frame budget.
        # The first tee output describes each packet before its Annex B bytes.
        # A stream parser would wait for the next AU, losing a static tail.
        return subprocess.Popen([
            '/usr/bin/ffmpeg', '-nostdin', '-loglevel', 'quiet', '-probesize', '32',
            '-filter_threads', '4', '-analyzeduration', '1', '-f', 'rawvideo', '-pix_fmt', 'bgr0',
            '-s', f'{w}x{h}', '-r', str(fps), '-i', 'pipe:0', '-map', '0:v',
            '-vf', f'scale=out_range=full:out_color_matrix={matrix},format=yuv420p',
            '-colorspace', matrix, '-color_range', 'pc', '-c:v', 'libx264', '-threads', '3',
            '-level:v', str(software_level(self.size, fps)), '-preset', 'ultrafast', '-tune', 'zerolatency', '-b:v', '3500k', '-maxrate', '4M',
            '-bufsize', '1M', '-g', str(fps), '-x264-params', 'repeat-headers=1:aud=1',
            '-f', 'tee', '[f=framecrc:flush_packets=1]pipe:2|[f=h264:flush_packets=1]pipe:1'],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)

    def encode(self, encoder, sample):
        # One budget covers writing the raw frame and reading both pipes.
        deadline = time.monotonic() + (START_TIMEOUT if self.fresh_encoder else PACKET_TIMEOUT)
        with picture_data(sample.get_buffer(), self.size) as data:
            write_picture(encoder, data, deadline)
        data = read_packet(encoder, deadline)
        self.fresh_encoder = False
        # libx264 emits IDR slices with nal_ref_idc=3. Three-byte start
        # codes also match the suffix of four-byte Annex B start codes.
        key = b'\x00\x00\x01\x65' in data
        return (b'I' if key else b'V'), data

    def encode_loop(self, generation, matrix):
        active = None
        slot = None
        revision = None
        try:
            while True:
                with self.credit:
                    if not self.running:
                        return
                    if not self.pending_picture or self.unsent >= WINDOW:
                        self.credit.wait()
                        continue
                    fps = self.fps
                    now = time.monotonic()
                    due = now if slot is None else slot + 1 / fps
                    if now < due:
                        self.credit.wait(due - now)
                        continue
                    if self.native:
                        if revision != self.revision:
                            self.close_encoder()
                            self.encoder = Native(self.native)
                            revision = self.revision
                        key, self.key = self.key, False
                        bps = self.bps
                        target, self.scale_to = self.scale_to, None
                    elif active is None or (active != fps and (
                            now >= self.reconfigure_at or
                            software_level(self.size, fps) > software_level(self.size, active))):
                        self.close_encoder()
                        self.encoder = self.open_encoder(fps, matrix)
                        self.fresh_encoder = True
                        active = fps
                    # Keep the phase through jitter without banking idle time.
                    slot = due if now < due + 1 / fps else now
                    picture = self.latest
                    self.pending_picture = False
                began = time.monotonic_ns()
                if self.native:
                    if target:
                        result = self.replace_encoder(target, picture, fps, bps, matrix)
                        if result is None:
                            del picture
                            continue
                        kind, data = result
                    else:
                        # Retain the sample until the driver is finished.
                        try:
                            kind, data = self.encoder.encode(picture, fps, bps, matrix, key)
                        except Exception:
                            self.encoder.kill()
                            self.encoder.process.wait()
                            raise
                else:
                    kind, data = self.encode(self.encoder, picture)
                elapsed = (time.monotonic_ns() - began) // 1000
                convert = getattr(picture, 'convert_us', 0)
                del picture
                with self.credit:
                    if not self.running:
                        return
                    if self.native and revision != self.revision:
                        continue
                    self.unsent += 1
                if self.native:
                    self.emit(b'T', generation, struct.pack('!III', fps, elapsed, convert))
                self.emit(kind, generation, data)
        except Exception:
            if self.running:
                if self.native:
                    GLib.idle_add(self.video_error, self.worker)
                else:
                    self.failed_stream()

    def replace_encoder(self, target, picture, fps, bps, matrix):
        # Keep the old chain usable while testing a new IDR. A driver error
        # during a trial must not revoke the grant or release a live DMA-BUF.
        try:
            with self.credit:
                if not self.running:
                    return None
                coded = None if target == self.mode[:2] else target
                self.trial = Native(self.native, coded)
            _, data = self.trial.encode(picture, fps, bps, matrix, True)
        except Exception:
            if self.trial:
                self.trial.close()
                self.trial = None
            if self.running:
                self.emit(b'F', self.generation, struct.pack('!I', self.open_id))
                with self.credit:
                    self.key = True
                    self.pending_picture = self.latest is not None
            return None
        with self.credit:
            previous, self.encoder = self.encoder, self.trial
            self.trial = None
        previous.close()
        return b'Z', data

    def unmapped(self, worker, layout):
        if self.worker is worker and self.layout == layout and self.running:
            self.resize(None)
        return False

    def release_inputs(self):
        for op, code in self.held:
            self.portal.notify(op, [code, 0])
        self.held.clear()

    def resize(self, bounds):
        if bounds and min(bounds) < 2:
            return self.portal.closed()
        with self.credit:
            self.layout += 1
            self.awaiting_display = True
            self.portal.bounds = bounds
            self.resizing = True
            self.revision += 1
            self.latest = None
            self.pending_picture = False

        if self.running:
            self.emit(b'X', self.generation, struct.pack('!I?', self.layout, bool(bounds)))
        try:
            self.release_inputs()
        except Exception:
            self.failed_stream()
            return

        # A refresh-rate change can leave the old PipeWire stream capped
        # at its previous rate. Coalesce the output notifications.
        if self.running:
            GLib.timeout_add(100, self.reopen, self.worker, self.revision)

    def reopen(self, worker, revision):
        if worker is not self.worker or revision != self.revision or not self.running:
            return False
        generation, matrix = self.video_args
        try:
            self.video(generation, self.fps, matrix, self.start_fps)
        except Exception:
            self.failed_stream()
        return False

    def video_error(self, worker, *_):
        if worker is not self.worker or not self.running:
            return False
        if self.native:
            trace(self.native, 'fallback')
            self.try_native = 'openh264' if self.native == 'vaapi' else None
            return self.reopen(worker, self.revision)
        self.failed_stream()
        return False

    def close_encoder(self):
        if isinstance(self.encoder, Native):
            self.encoder.close()
            self.encoder = None
        if self.encoder:
            self.encoder.kill()
            self.encoder.wait()
            try:
                self.encoder.stdin.close()
            except BrokenPipeError:
                # A stop may interrupt a partially buffered raw picture.
                pass
            self.encoder.stdout.close()
            self.encoder.stderr.close()
            self.encoder = None

    def failed_stream(self, *_):
        trace('media', 'failed')
        self.failed = True
        self.loop.quit()

    def play(self, name, pipeline, generation):
        self.pipelines[name] = pipeline
        sink = pipeline.get_by_name('out')
        if sink:
            sink.connect('new-sample', self.sample, name, generation)
        bus = pipeline.get_bus()
        bus.add_signal_watch()
        for signal in ('message::error', 'message::eos'):
            if name == b'R':
                bus.connect(signal, lambda bus, msg, worker=self.worker: self.video_error(worker))
            else:
                bus.connect(signal, self.failed_stream)
        if pipeline.set_state(Gst.State.PLAYING) == Gst.StateChangeReturn.FAILURE:
            raise RuntimeError('media pipeline could not start')

    def video(self, generation, fps, matrix, start_fps=None, bps=0):
        self.stop(b'V')
        if self.portal:
            # A new route may have missed the old route's layout notification.
            # Snapshot after joining the old worker, before any new picture.
            # open_id also fences late confirmations across same-generation
            # IDR restarts and backend fallback with unchanged geometry.
            self.open_id += 1
            mapped = not self.layout or bool(self.portal.bounds)
            if self.layout and mapped:
                self.set_size(self.portal.bounds)
            if not self.portal.canvas_only:
                self.portal.resize = self.resize
            self.awaiting_display = not self.portal.canvas_only
            self.emit(b'B', generation, struct.pack(
                '!IIIII??', fps, *self.size, self.layout, self.open_id,
                mapped, self.awaiting_display))
        with self.credit:
            if generation != self.generation:
                self.generation = generation
                self.unsent = 0
                self.bps = bps or 8_000_000
            self.resizing = False
            self.native = self.try_native
            self.scale_to = None
            self.mode = None
            self.key = False
            self.running = True
            self.offset = None
            self.reconfigure_at = 0
            self.fps = fps
            self.start_fps = start_fps or fps
        self.first_video = True
        source = 'videotestsrc is-live=true'
        pad = 'false'
        if self.portal:
            trace('pipewire', 'opening')
            try:
                self.remote_fd = self.portal.pipewire_fd()
            except Exception:
                trace('pipewire', 'failed')
                raise
            trace('pipewire', 'received')
            source = (f'pipewiresrc fd={self.remote_fd} path={self.portal.node} '
                      'keepalive-time=200')
            if self.portal.canvas_only:
                pad = 'true'
        trace('pipeline', 'starting')
        self.last_start = time.monotonic()
        self.video_args = (generation, matrix)
        w, h = self.size
        if self.native:
            try:
                if self.native == 'vaapi':
                    gi.require_version('GstAllocators', '1.0')
                    from gi.repository import GstAllocators
                    raw = 'video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=XR24'
                else:
                    color = '1:3:5:1' if matrix == 'bt709' else '1:4:16:4'
                    raw = f'videoconvert name=convert n-threads=1 ! video/x-raw,format=I420,colorimetry={color}'
                pipeline = Gst.parse_launch(
                    f'{source} ! {raw} ! '
                    'appsink name=out emit-signals=true sync=false enable-last-sample=false')
                self.convert_start = None
                if self.native == 'openh264':
                    pad = pipeline.get_by_name('convert').get_static_pad('sink')
                    pad.add_probe(Gst.PadProbeType.BUFFER, self.converting)
                pipeline.use_clock(None)
                self.worker = threading.Thread(target=self.encode_loop, args=(generation, matrix), daemon=True)
                self.worker.start()
                self.play(b'R', pipeline, generation)
                GLib.timeout_add(5000, self.check_first, self.worker)
                return
            except Exception:
                self.video_error(self.worker)
                return
        pipeline = Gst.parse_launch(
            f'{source} ! videoscale add-borders={pad} ! videoconvert ! '
            f'video/x-raw,format=BGRx,width={w},height={h} ! '
            'appsink name=out emit-signals=true sync=false enable-last-sample=false')
        if self.portal:
            # The first picture carries its last repaint time. A clock would
            # delay every later one by however long the screen was static.
            pipeline.use_clock(None)
        self.worker = threading.Thread(target=self.encode_loop, args=(generation, matrix), daemon=True)
        self.worker.start()
        self.play(b'R', pipeline, generation)
        trace('pipeline', 'play_requested')

    def check_first(self, worker):
        if self.first_video and self.worker is worker:
            self.video_error(worker)
        return False

    def sound(self, generation, bitrate):
        if not self.audio:
            raise PermissionError('system audio was not authorized locally')
        self.stop(b'A')
        source = 'pulsesrc name=monitor' if self.portal else 'audiotestsrc is-live=true'
        pipeline = Gst.parse_launch(
            f'{source} ! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 ! '
            f'opusenc frame-size=5 bitrate={bitrate} ! appsink name=out emit-signals=true sync=false')
        if self.portal:
            sink = subprocess.check_output(['/usr/bin/pactl', 'get-default-sink'], timeout=2).decode().strip()
            if not sink:
                raise RuntimeError('no output monitor')
            pipeline.get_by_name('monitor').set_property('device', sink + '.monitor')
        self.play(b'A', pipeline, generation)

    def stop(self, kind):
        # Release mapped samples before shutting down the PipeWire pool.
        if kind == b'V':
            with self.credit:
                self.running = False
                self.latest = None
                self.pending_picture = False
                self.credit.notify()
                if self.trial:
                    self.trial.kill()
                if self.encoder:
                    self.encoder.kill()
            if self.worker:
                self.worker.join()
                self.worker = None
            self.close_encoder()
            self.video_args = None
            self.release_inputs()
        for name in ([b'R', b'V'] if kind == b'V' else [b'A']):
            pipeline = self.pipelines.pop(name, None)
            if pipeline:
                pipeline.get_bus().remove_signal_watch()
                pipeline.set_state(Gst.State.NULL)
        if kind == b'V' and self.remote_fd is not None:
            os.close(self.remote_fd)
            self.remote_fd = None

    def command(self, line):
        self.pending.release()
        try:
            op, *args = json.loads(line)
            if op == 'video':
                self.video(*args)
            elif op == 'scale':
                generation, opened, width, height = args
                with self.credit:
                    if (self.running and self.native and not self.resizing
                            and (self.generation, self.open_id) == (generation, opened)
                            and self.latest is not None):
                        self.scale_to = (width, height)
                        self.pending_picture = True
                        self.credit.notify()
            elif op == 'bps':
                with self.credit:
                    if self.generation == args[0]:
                        self.bps = args[1]
            elif op == 'fps':
                self.rate(*args)
            elif op == 'audio':
                self.sound(*args)
            elif op == 'stop_video':
                self.stop(b'V')
            elif op == 'stop_audio':
                self.stop(b'A')
            elif op == 'idr' and self.resizing:
                return False
            elif op == 'idr' and self.native:
                with self.credit:
                    self.key = True
                    self.pending_picture = self.latest is not None
                    self.credit.notify()
            elif op == 'idr':
                # Bound restart work, and let a starting pipeline finish. Its
                # first packet is the requested IDR.
                wait = 3 if self.first_video else 0.5
                if self.video_args and time.monotonic() - self.last_start >= wait:
                    generation, matrix = self.video_args
                    self.video(generation, self.fps, matrix, self.start_fps)
            elif op == 'presented':
                if (self.running and not self.resizing
                        and args == [self.generation, self.layout, self.open_id]
                        and (not self.layout or self.portal.bounds)):
                    self.awaiting_display = False
            elif self.portal and self.video_args:
                if self.resizing or self.awaiting_display:
                    return False
                if op == 'key':
                    args[0] = KEYS[args[0]]
                if op in ('key', 'button'):
                    item = (op, args[0])
                    if args[1]:
                        self.held.add(item)
                    elif item in self.held:
                        self.held.remove(item)
                    else:
                        return False
                self.portal.notify(op, args)
            else:
                raise PermissionError('no shared screen')
        except Exception:
            self.failed_stream()
        return False

    def run(self):
        def read():
            for line in sys.stdin.buffer:
                # Do not queue flow control behind input or pipeline restarts.
                if line.startswith(b'["sent",'):
                    self.sent(json.loads(line)[1])
                    continue
                self.pending.acquire()
                GLib.idle_add(self.command, line)
            GLib.idle_add(self.loop.quit)

        if self.portal:
            self.portal.ready = True
        self.emit(b'H', 0, json.dumps([*self.size, *(self.portal.size if self.portal else self.size),
                                       bool(self.portal and self.portal.input)]).encode())
        if 'resume' in sys.argv:
            token = self.portal.replacement if self.portal else None
            self.emit(b'R', 0, json.dumps(token).encode())
            trace('persistence', 'issued' if token else 'none')
        if self.portal:
            self.portal.watch_lock(
                lambda locked: self.emit(b'L', 0, b'?' if locked is None else b'1' if locked else b'0'))
        trace('helper', 'ready')
        threading.Thread(target=read, daemon=True).start()
        try:
            self.loop.run()
        finally:
            self.stop(b'A')
            self.stop(b'V')
        if self.failed:
            sys.exit(1)


def prepare():
    Gst.init(None)
    synthetic = 'synthetic' in sys.argv
    audio = 'audio' in sys.argv
    for name in ['videoscale', 'videoconvert', 'appsink'] + (
            [] if synthetic else ['pipewiresrc']) + (['opusenc', 'pulsesrc'] if audio else []):
        if not Gst.ElementFactory.find(name):
            raise RuntimeError('missing media element')
    if audio and not synthetic and not os.access('/usr/bin/pactl', os.X_OK):
        raise RuntimeError('missing audio tool')
    if b'libx264 ' not in subprocess.check_output(['/usr/bin/ffmpeg', '-hide_banner', '-encoders'],
                                                  stderr=subprocess.DEVNULL):
        raise RuntimeError('missing video encoder')
    return synthetic, audio


def startup():
    failure = 'preflight'
    try:
        synthetic, audio = prepare()
        failure = 'request'
        resume = 'resume' in sys.argv
        token = json.loads(sys.stdin.buffer.readline(32768)) if resume else None
        portal = None if synthetic else Portal('input' in sys.argv, resume, token, system='system' in sys.argv)
        failure = 'stream'
        return Media(portal, audio)
    except (RequestEnded, InvalidStream) as exc:
        failure = exc.args[0]
    except (KeyError, ValueError, TypeError):
        failure = 'stream'
    except Exception:
        pass
    trace('exit', failure)
    packet(b'E', 0, failure.encode('ascii'))
    sys.exit(1)


if __name__ == '__main__':
    startup().run()
