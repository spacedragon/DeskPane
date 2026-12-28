import { known, t } from './i18n.js';
import { Pairings } from './pairings.js';
import { PairedTransport, unpairHost } from './paired-transport.js';
import { RelayTransport } from './transport.js';

const $ = (id) => document.getElementById(id);
const lockName = (entry) => 'deskpane-desktop-' + entry.host;

async function claim(entry, move) {
  const name = lockName(entry);
  const abort = new AbortController();
  const timer = setTimeout(() => abort.abort(), 5000);
  try {
    if (move && typeof BroadcastChannel === 'function') {
      const channel = new BroadcastChannel(name);
      channel.postMessage('release');
      channel.close();
    }
    return await new Promise((resolve, reject) => {
      navigator.locks.request(name, move ? { signal: abort.signal } : { ifAvailable: true }, (held) => {
        if (!held) return resolve(null);
        return new Promise((release) => resolve(release));
      }).catch(reject);
    });
  } finally {
    clearTimeout(timer);
  }
}

// The vault belongs to the profile. Only an open desktop holds a Host lock.
// A handoff asks the old tab to disconnect, never to send its credentials.
export function setupPaired({ viewer, client, directory, show, render, busy, current }) {
  let live, prompt, notice, list;
  const pairs = new Pairings((error) => {
    if (error) notice = error;
    else if (live && !find(live.entry)) {
      stop();
      show('home');
      notice = 'pair_changed';
    }
    render();
  });
  const find = (entry) => pairs.confirmed.find((v) => v.id === entry.id);

  let menu;
  function dismiss() {
    if (!menu) return;
    menu.button.setAttribute('aria-expanded', 'false');
    menu.remove.hidden = true;
    menu = null;
  }
  document.addEventListener('click', (event) => {
    if (!menu?.group.contains(event.target)) dismiss();
  });
  document.addEventListener('keydown', (event) => {
    if (menu && event.key === 'Escape') {
      menu.button.focus();
      dismiss();
    }
  });

  function draw() {
    const entries = pairs.confirmed;
    if (prompt && !find(prompt.entry)) prompt = null;
    $('hosts').hidden = !entries.length && !notice;
    $('hosts-title').hidden = !entries.length;
    $('host-status').textContent = notice ? t(known('e_' + notice) ? 'e_' + notice : 'e_connection_lost') : '';
    const labels = JSON.stringify([entries.map(({ id, name }) => [id, name]), t('connect')]);
    if (labels !== list) {
      dismiss();
      list = labels;
      $('host-list').replaceChildren(...entries.map((entry) => {
        const row = document.createElement('div');
        const name = document.createElement('bdi');
        name.textContent = entry.name;
        const connect = document.createElement('button');
        connect.className = 'primary';
        connect.textContent = t('connect');
        connect.onclick = () => open(entry);
        const remove = document.createElement('button');
        remove.textContent = t('unpair');
        remove.className = 'unpair';
        remove.hidden = true;
        remove.onclick = () => { dismiss(); ask('unpair', entry); };
        const group = document.createElement('div');
        const button = document.createElement('button');
        button.textContent = '…';
        button.setAttribute('aria-label', t('host_more', { name: entry.name }));
        button.setAttribute('aria-expanded', 'false');
        button.onclick = () => {
          const open = remove.hidden;
          dismiss();
          if (open) {
            menu = { button, group, remove };
            button.setAttribute('aria-expanded', 'true');
            remove.hidden = false;
          }
        };
        group.onfocusout = (event) => {
          if (menu?.group === group && event.relatedTarget && !group.contains(event.relatedTarget)) dismiss();
        };
        group.append(button, remove);
        row.append(name, connect, group);
        return row;
      }));
    }
    $('host-choice').hidden = !prompt;
    if (prompt) {
      $('host-question').textContent = t({
        move: 'move_question', unpair: 'unpair_question', take_over: 'take_over_question',
      }[prompt.action], {
        name: prompt.entry.name, guest: prompt.guest || t('visitor'),
      });
      $('host-confirm').textContent = t(prompt.action);
    }
  }

  function ask(action, entry, guest) {
    prompt = { action, entry, guest };
    notice = '';
    render();
    $('host-confirm').focus();
  }

  function stop(error) {
    if (!live) return false;
    const { entry, channel, release, takeOver } = live;
    live = null;
    $('remembered').hidden = true;
    viewer.leave();
    channel?.close();
    release();
    if (!takeOver && error?.code === 'session_busy' && error.holder === 'guest') {
      ask('take_over', entry, error.guestName);
    } else if (error) {
      if (['deskpane:invalid_token', 'deskpane:revoked'].includes(error.message)) notice = 'pair_removed';
      else if (error.message === 'deskpane:sharing_required') notice = 'sharing';
      else if (error.code === 'session_busy') notice = 'pair_busy';
      else notice = error.code || 'connection_lost';
    }
    render();
    return true;
  }

  async function open(entry, action) {
    const valid = current();
    notice = prompt = null;
    busy('connecting');
    let release;
    try {
      release = await claim(entry, action === 'move');
      if (!valid()) return;
      if (!release) return ask('move', entry);
      await pairs.restore();
      if (!valid()) return;
      entry = find(entry);
      if (!entry) { notice = 'pair_missing'; return; }
      const channel = typeof BroadcastChannel === 'function' ? new BroadcastChannel(lockName(entry)) : null;
      const session = live = { entry, channel, release, takeOver: action === 'take_over' };
      release = null;
      if (channel) channel.onmessage = (event) => {
        if (event.data === 'release' && live === session) {
          stop();
          notice = 'pair_moved';
          show('home');
          render();
        }
      };
      let first = action === 'remember';
      const transport = new PairedTransport(entry, {
        directory, pairs, make: (route) => new RelayTransport(client(route)), takeOver: session.takeOver,
        ready(error) {
          if (live !== session) return;
          session.takeOver = false;
          if (first || error) {
            $('remembered-text').textContent = error ? t('e_pair_storage') : t('remembered', { name: entry.name });
            $('remembered').hidden = false;
            first = false;
          }
        },
      });
      transport.automatic = action === 'move';
      $('end-live').hidden = true;
      show('session');
      viewer.connect(transport);
    } catch (e) {
      stop();
      show('home');
      notice = e.name === 'AbortError' ? 'move_timeout' : 'pair_storage';
    } finally {
      release?.();
      busy(false);
    }
  }

  async function unpair(entry) {
    busy('unpairing');
    let saved = find(entry) ?? entry;
    let cleared = false;
    try {
      // Commit removal before starting any network work, including a retry
      // on another relay. Keep the in-memory copy if storage is unavailable.
      saved = await pairs.remove(saved);
      if (!saved) { notice = 'pair_missing'; busy(false); return; }
      cleared = true;
      render();
    } catch { /* Still request revocation using the last readable entry. */ }
    try {
      await unpairHost(saved, client);
      notice = cleared ? 'unpaired' : 'unpair_storage';
    } catch { notice = cleared ? 'unpair_offline' : 'unpair_storage'; }
    finally { busy(false); }
  }

  $('host-cancel').onclick = () => { prompt = null; render(); };
  $('host-confirm').onclick = () => {
    const { entry, action } = prompt;
    prompt = null;
    if (action === 'unpair') unpair(entry);
    else open(entry, action);
  };
  $('remembered-close').onclick = () => { $('remembered').hidden = true; };
  $('unpair-live').onclick = () => {
    const { entry } = live;
    stop();
    show('home');
    ask('unpair', entry);
  };
  window.addEventListener('pagehide', () => stop());
  return { pairs, draw, stop, open, clear() { prompt = notice = null; } };
}
