"""Offline launcher checks. No connection or portal is opened."""
import contextlib
import io
import json
from pathlib import Path
import runpy
import tempfile
from unittest.mock import patch

launch = runpy.run_path(str(Path(__file__).with_name('start-deck-host.py')))['launch']
client = 'iroh:' + 'a' * 64


def refused(*args, **options):
    try:
        launch(*args, **options)
    except ValueError:
        return
    raise AssertionError('unsafe launch')


with tempfile.TemporaryDirectory() as temp, patch('os.execv') as execute:
    state = Path(temp)
    host = state / 'host'
    record = {'client_id': client, 'client_name': 'Example\nMac', 'auth_token': 'private'}
    path = state / 'host_state.json'
    for enabled, clients, selected in [(False, [record], client), (True, [], client),
                                       (True, [record], 'iroh:' + 'b' * 64)]:
        path.write_text(json.dumps({'control_enabled': enabled, 'paired_clients': clients}))
        refused(state, host, selected)
    with contextlib.redirect_stdout(io.StringIO()) as output:
        launch(state, host, None)
    assert output.getvalue() == f'{client} "Example\\nMac"\n'
    execute.assert_not_called()
    launch(state, host, client)
    args = [str(host), '--state-dir', temp, 'serve', '--listen', '127.0.0.1:39450',
            '--on-demand', '--share-with', client, '--no-relay']
    execute.assert_called_once_with(host, args)
    launch(state, host, client, allow_input=True, audio=True)
    execute.assert_called_with(host, args + ['--share-input', '--share-audio'])
    refused(state, host, client, clipboard=True)
    launch(state, host, client, allow_input=True, clipboard=True)
    execute.assert_called_with(host, args + ['--share-input', '--share-clipboard'])
    launch(state, host, client, listen='127.0.0.1:40000', allow_relay=True)
    args[5] = '127.0.0.1:40000'
    execute.assert_called_with(host, args[:-1])
print('Launcher checks passed')
