"""Whether KDE lets DeskPane share without asking again. Speaks only to Host.

Plasma keeps this permission in its own table of the portal permission store,
separately for every application. It is only ever read or written for the fixed
identity below, never for the empty one that all unidentified programs share.
"""
import json
import sys

from gi.repository import Gio, GLib

APP = 'io.github.spacedragon.DeskPane'
STORE = 'org.freedesktop.impl.portal.PermissionStore'
TABLE, ENTRY = 'kde-authorized', 'remote-desktop'
V = GLib.Variant


def store(bus, method, signature, args, reply=None):
    result = bus.call_sync(STORE, '/' + STORE.replace('.', '/'), STORE, method,
                           V(signature, args), reply and GLib.VariantType.new(reply),
                           Gio.DBusCallFlags.NONE, 3000, None)
    return result.unpack() if reply else None


def allowed(bus):
    try:
        permissions, _ = store(bus, 'Lookup', '(ss)', (TABLE, ENTRY), '(a{sas}v)')
    except GLib.Error as error:
        # Without the store there is nothing that could allow it either.
        if Gio.DBusError.get_remote_error(error) in (
                'org.freedesktop.portal.Error.NotFound',
                'org.freedesktop.DBus.Error.ServiceUnknown'):
            return False
        raise
    return 'yes' in permissions.get(APP, [])


def identity(bus):
    # Without this identity the permission would never apply to a session.
    try:
        bus.call_sync('org.freedesktop.portal.Desktop', '/org/freedesktop/portal/desktop',
                      'org.freedesktop.host.portal.Registry', 'Register',
                      V('(sa{sv})', (APP, {})), None, Gio.DBusCallFlags.NONE, 3000, None)
        return 'registered'
    except GLib.Error as error:
        name = Gio.DBusError.get_remote_error(error) or ''
        if name.startswith('org.freedesktop.DBus.Error.Unknown'):
            return 'unsupported'
        # The portal does not accept the desktop entry.
        return 'refused' if name.startswith('org.freedesktop.portal.Error.') else 'unknown'


def main(action):
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    # Withdrawing comes first and works even where it could not be given.
    if action == 'deny' and allowed(bus):
        store(bus, 'DeletePermission', '(sss)', (TABLE, ENTRY, APP))
    known = identity(bus)
    if action == 'allow' and known == 'registered':
        store(bus, 'SetPermission', '(sbssas)', (TABLE, True, ENTRY, APP, ['yes']))
    print(json.dumps({'identity': known, 'allowed': allowed(bus)}))


if __name__ == '__main__':
    main(sys.argv[1])
