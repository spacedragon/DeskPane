#!/usr/bin/python3 -I
"""Start on-demand KDE sharing for one paired device. Keeps relays off by default."""
import argparse
import json
import os
from pathlib import Path
import re


def launch(state, host, device, listen='127.0.0.1:39450', allow_relay=False,
           allow_input=False, audio=False, clipboard=False):
    records = json.loads((state / 'host_state.json').read_bytes())
    # Never print the records themselves. They contain device credentials.
    clients = {peer['client_id']: peer.get('client_name', '') for peer in records['paired_clients']
               if re.fullmatch(r'iroh:[0-9a-f]{64}', peer['client_id'])}
    if device is None:
        for client, name in clients.items():
            print(client, json.dumps(name, ensure_ascii=False))
        return
    if device not in clients or not records['control_enabled']:
        raise ValueError('check the full ID of the paired device and that Host control is enabled')
    args = [str(host), '--state-dir', str(state), 'serve', '--listen', listen,
            '--on-demand', '--share-with', device]
    if not allow_relay:
        args.append('--no-relay')
    if allow_input:
        args.append('--share-input')
    if audio:
        args.append('--share-audio')
    if clipboard:
        if not allow_input:
            raise ValueError('--share-clipboard requires --share-input')
        args.append('--share-clipboard')
    os.execv(host, args)


if __name__ == '__main__':
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--state-dir', type=Path, default=Path.home() / '.deskpane')
    parser.add_argument('--host', type=Path, default=Path('./deskpane-host'), help='path to deskpane-host')
    parser.add_argument('--listen', default='127.0.0.1:39450', help='TLS listen address, loopback only by default')
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument('--list', action='store_true', help='only list IDs and names of paired devices, without credentials')
    action.add_argument('--share-with', metavar='ID', help='share on demand with this paired device')
    parser.add_argument('--allow-relay', action='store_true', help='use relays as configured, forced off by default')
    parser.add_argument('--share-input', action='store_true', help='also request keyboard and pointer')
    parser.add_argument('--share-audio', action='store_true', help='allow sharing the entire default output mix')
    parser.add_argument('--share-clipboard', action='store_true', help='allow plain-text clipboard sync during control (requires --share-input)')
    options = parser.parse_args()
    try:
        launch(options.state_dir, options.host, options.share_with, options.listen,
               options.allow_relay, options.share_input, options.share_audio, options.share_clipboard)
    except (OSError, ValueError, TypeError, KeyError, AttributeError) as exc:
        parser.error(str(exc) if type(exc) is ValueError else 'cannot read the local pairings or configuration, or cannot start the Host')
