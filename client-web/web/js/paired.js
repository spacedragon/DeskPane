import { claim, receiveMove } from './handoff.js';
import { known, sharingNotice, t } from './i18n.js';
import { Pairings } from './pairings.js';
import { candidate, PairedTransport, unpairHost } from './paired-transport.js';
import { RelayTransport } from './transport.js';

const $ = (id) => document.getElementById(id);
const lockName = (entry) => 'deskpane-desktop-' + entry.host;

// A reload may outlive its old connection. Carry a one-use hint in this
// tab only, without storing a Host identifier or any pairing credentials.
const CLOSING = 'deskpane.closing.v1';

function afterReload() {
  try {
    const value = sessionStorage.getItem(CLOSING);
    if (!value) return;
    sessionStorage.removeItem(CLOSING);
    if (performance.getEntriesByType('navigation')[0]?.type === 'reload') return JSON.parse(value);
  } catch { /* An ordinary manual connection still works. */ }
}

async function pairingTag(entry) {
  const bytes = new TextEncoder().encode(entry.id);
  const digest = await crypto.subtle.digest('SHA-256', bytes);
  return new Uint8Array(digest, 0, 16).join('.');
}

// The vault belongs to the profile. Only an open desktop holds a Host lock.
// A handoff asks the old tab to disconnect, never to send its credentials.
export function setupPaired({ viewer, client, directory, show, render, busy, current }) {
  let live, prompt, notice, list, moving, remembered;
  let recent = afterReload();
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

  function label({ host, name }) {
    const peers = pairs.confirmed.filter((entry) => entry.name === name);
    if (peers.length < 2) return name;
    const prefix = host.slice(0, 4);
    const matches = peers.map((entry) => entry.host).filter((id) => id.startsWith(prefix)).sort();
    return name + ' · ' + prefix + (matches.length > 1 ? '-' + (matches.indexOf(host) + 1) : '');
  }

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
    if (remembered && !find(remembered)) remembered = null;
    $('saved-notice').hidden = !remembered;
    $('saved-text').textContent = remembered ? t('remembered', { name: label(remembered) }) : '';
    $('hosts-title').hidden = !entries.length;
    $('host-status').textContent = notice ? t(known('e_' + notice) ? 'e_' + notice : 'e_connection_lost') : '';
    const labels = JSON.stringify([entries.map(({ id, name }) => [id, name]), t('connect')]);
    if (labels !== list) {
      dismiss();
      list = labels;
      $('host-list').replaceChildren(...entries.map((entry) => {
        const row = document.createElement('div');
        const name = document.createElement('bdi');
        name.textContent = label(entry);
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
        button.setAttribute('aria-label', t('host_more', { name: label(entry) }));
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
        name: label(prompt.entry), guest: prompt.guest || t('visitor'),
      });
      $('host-confirm').textContent = t(prompt.action);
    }
  }

  function ask(action, entry, guest, relay) {
    prompt = { action, entry, guest, relay };
    notice = '';
    render();
    $('host-confirm').focus();
  }

  function stop(error) {
    if (!live) return false;
    const { entry, channel, release, connected, tag } = live;
    if (connected && !error) recent = { tag, at: Date.now() };
    window.removeEventListener('beforeunload', depart);
    live = null;
    $('remembered').hidden = true;
    viewer.leave();
    channel?.close();
    release();
    if (error?.busyRelay && error.code === 'session_busy' && error.holder === 'guest') {
      ask('take_over', entry, error.guestName, error.busyRelay);
    } else if (error) {
      if (['deskpane:invalid_token', 'deskpane:revoked'].includes(error.message)) notice = 'pair_removed';
      else if (sharingNotice(error.message)) notice = sharingNotice(error.message);
      else if (error.message === 'taken_over') notice = 'pair_taken';
      else if (error.code === 'control_disabled') notice = 'pair_disabled';
      else if (error.code === 'session_busy') notice = 'pair_busy';
      else notice = error.code || 'connection_lost';
    }
    render();
    return true;
  }

  async function open(entry, action, takeOverRelay) {
    const valid = current();
    notice = prompt = null;
    remembered = action === 'remember' ? entry : null;
    moving = new AbortController();
    busy('connecting');
    let release;
    try {
      release = await claim(lockName(entry), action === 'move', moving);
      if (!valid()) return;
      if (!release) return ask('move', entry);
      await pairs.restore();
      if (!valid()) return;
      const offered = entry;
      entry = find(offered);
      if (!entry) { notice = 'pair_missing'; return; }
      // The lookup reservation may have succeeded even if the next write
      // failed. Keep the responding candidate for this click only, with its
      // original expiry. Never override a newer route from another tab.
      if (takeOverRelay && candidate(offered) === takeOverRelay
          && entry.relay === offered.relay && !candidate(entry)) {
        entry = { ...entry, candidate: offered.candidate };
      }
      const tag = await pairingTag(entry);
      if (!valid()) return;
      const channel = typeof BroadcastChannel === 'function' ? new BroadcastChannel(lockName(entry)) : null;
      const session = live = { entry, channel, release, tag };
      release = null;
      if (channel) receiveMove(channel, () => {
        if (live === session) {
          stop();
          notice = 'pair_moved';
          show('home');
          render();
        }
      });
      let first = action === 'remember';
      const transport = new PairedTransport(entry, {
        directory, pairs, make: (route) => new RelayTransport(client(route)), takeOverRelay,
        ready(error) {
          if (live !== session) return;
          if (!error) {
            session.connected = true;
            window.addEventListener('beforeunload', depart);
          }
          remembered = null;
          if (first || error) {
            $('remembered-text').textContent = error ? t('e_pair_storage') : t('remembered', { name: label(entry) });
            $('remembered').hidden = false;
            first = false;
          }
        },
      });
      // Keep the first click manual. Only an actual busy reply after a
      // confirmed session may trigger bounded, non-takeover retries.
      if (!action && recent?.tag === tag && Number.isFinite(recent.at)) transport.closedAt = recent.at;
      recent = null;
      transport.automatic = action === 'move';
      $('end-live').hidden = true;
      show('session');
      viewer.connect(transport);
    } catch (e) {
      if (!valid()) return;
      stop();
      show('home');
      notice = e.name === 'AbortError' ? 'move_timeout' : 'pair_storage';
    } finally {
      release?.();
      moving = null;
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
    const { entry, action, relay } = prompt;
    prompt = null;
    if (action === 'unpair') unpair(entry);
    else open(entry, action, relay);
  };
  $('remembered-close').onclick = () => { $('remembered').hidden = true; };
  $('unpair-live').onclick = () => {
    const { entry } = live;
    stop();
    show('home');
    ask('unpair', entry);
  };
  $('saved-unpair').onclick = () => ask('unpair', remembered);
  $('saved-close').onclick = () => { remembered = null; render(); };
  // Firefox can tear down the relay socket before a close queued during
  // pagehide is sent. Start closing earlier, without prompting on exit.
  function depart() {
    moving?.abort();
    if (stop()) show('home');
    if (recent) {
      try { sessionStorage.setItem(CLOSING, JSON.stringify(recent)); }
      catch { /* The hint is optional. */ }
    }
  }
  window.addEventListener('pagehide', depart);
  return { pairs, draw, stop, open, clear() { moving?.abort(); remembered = prompt = notice = null; } };
}
