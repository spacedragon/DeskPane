import { Directory } from './directory.js';
import { known, t } from './i18n.js';
import { RelayTransport } from './transport.js';
import { Visits } from './visits.js';
import { Client, directory_route, short_number, visit_code } from './wasm/deskpane_web.js';

const $ = (id) => document.getElementById(id);
const directory = new Directory((record) => JSON.parse(directory_route(record)));

class VisitTransport extends RelayTransport {
  access = 'guest';

  constructor(client, visits, entry, automatic) {
    super(client);
    this.visits = visits;
    this.entry = entry;
    this.automatic = automatic;
  }

  open(options) {
    if (this.visits.expired(this.entry)) throw { code: 'expired' };
    return super.open(options);
  }

  connected() {
    this.visits.update(this.entry, { until: null, reason: null });
  }

  lost() {
    this.visits.disconnected(this.entry, this.entry.reason);
  }
}

export function setupVisits({ viewer, name, show }) {
  const client = ({ host, relay, secret, token }) => Client.visit(host, relay, name, secret, token);
  let active, retry, busy = false, problem = '', generation = 0;

  const visits = new Visits(client, (code) => { problem = code; });

  function render() {
    const entry = visits.confirmed;
    $('return').hidden = !entry || !!active;
    if (entry && !active) {
      const remaining = Math.max(0, Math.ceil((entry.until - Date.now()) / 1000));
      const time = Math.floor(remaining / 60) + ':' + String(remaining % 60).padStart(2, '0');
      $('reason').textContent = t(entry.reason || 'disconnected', { name: entry.name });
      $('remaining').textContent = t('remaining', { time });
    }
    $('pending').hidden = !visits.pending || !!retry;
    $('fresh').hidden = !retry;
    $('number').hidden = document.querySelector('label[for="number"]').hidden = !!retry;
    $('submit').textContent = t(busy ? 'connecting' : retry ? 'recover' : 'connect');
    $('code-hint').textContent = t(retry ? 'retry_hint' : 'code_hint');
    $('problem').textContent = problem ? t(known('e_' + problem) ? 'e_' + problem : 'e_connection_lost') : '';
    for (const node of document.querySelectorAll('#home button, #home input')) node.disabled = busy;
  }

  function stop(error, end = false) {
    const entry = active;
    active = null;
    viewer.leave(end || !entry);
    if (!entry) return;
    if (end || error?.code === 'expired' || error?.code === 'unauthorized'
        || ['deskpane:invalid_token', 'deskpane:revoked'].includes(error?.message)) {
      visits.remove(entry);
      if (!end) problem = error?.code === 'expired' ? 'expired' : 'ended';
    } else {
      const reason = error?.message === 'taken_over' ? 'taken_over'
        : error?.code === 'session_busy' ? 'busy' : 'disconnected';
      visits.disconnected(entry, reason);
      if (error && reason === 'disconnected') problem = error.code;
    }
    render();
  }

  function open(entry, automatic = false) {
    if (!entry || visits.expired(entry)) return expire();
    problem = '';
    retry = null;
    active = entry;
    const transport = new VisitTransport(client(entry), visits, entry, automatic);
    $('end-live').hidden = false;
    show('session');
    viewer.connect(transport);
  }

  function expire() {
    const entry = visits.confirmed;
    if (entry && visits.expired(entry)) {
      if (active) stop({ code: 'expired' });
      problem = 'expired';
      if (!viewer.running) show('home');
    }
    if (retry && visits.expired(retry)) {
      retry = null;
      $('code').value = '';
      problem = 'retry_unknown';
    }
    const pending = visits.pending;
    visits.prune();
    if ((entry && (!active || visits.expired(entry))) || pending !== visits.pending) render();
  }

  function link(fragment) {
    if (fragment === undefined) return false;
    generation++;
    const params = new URLSearchParams(fragment);
    $('number').value = $('code').value = '';
    retry = null;
    try {
      if (params.size !== 2 || !params.has('id') || !params.has('key')) throw Error();
      const number = short_number(params.get('id'));
      const code = visit_code(params.get('key'));
      $('number').value = number.match(/.../g).join(' ');
      $('code').value = code;
      problem = '';
    } catch { problem = 'link'; }
    if (viewer.running) stop();
    show('home');
    render();
    return true;
  }

  async function submit(event) {
    event.preventDefault();
    if (busy) return;
    const previous = retry;
    const current = generation;
    let number, code;
    try {
      if (!previous) number = short_number($('number').value);
      code = visit_code($('code').value);
    } catch (error) {
      problem = error.code;
      if (problem === 'number' && /[a-z]/i.test($('number').value)) problem = 'misplaced';
      if (problem === 'code_format' && /^\d{6}$/.test($('code').value.replace(/[ -]/g, ''))) problem = 'digits';
      render();
      return;
    }
    $('code').value = problem = '';
    busy = true;
    render();
    try {
      const route = previous ?? await directory.lookup(number);
      if (current !== generation) return;
      const entry = await visits.admit(route, number ?? '', code, previous);
      if (current !== generation) {
        visits.disconnected(entry, 'disconnected');
        return;
      }
      $('number').value = '';
      open(entry);
    } catch (error) {
      if (current !== generation) return;
      problem = error.code ?? 'connection_lost';
      if (!previous && problem !== 'wrong_code') directory.forget();
      if (problem === 'code_used' && visits.pending) problem = 'used_retry';
      if (previous && previous !== visits.pending) retry = null;
    } finally {
      busy = false;
      render();
    }
  }

  $('join').onsubmit = submit;
  $('recover').onclick = () => {
    retry = visits.pending;
    $('code').value = problem = '';
    render();
    $('code').focus();
  };
  $('fresh').onclick = () => {
    retry = null;
    $('code').value = problem = '';
    render();
  };
  $('resume').onclick = () => open(visits.confirmed);
  $('end').onclick = async () => {
    const entry = visits.confirmed;
    busy = true;
    problem = '';
    render();
    try { await client(entry).end_visit(); }
    catch { problem = 'end_offline'; }
    finally {
      visits.remove(entry);
      busy = false;
      render();
    }
  };
  $('end-live').onclick = () => { stop(null, true); show('home'); };
  window.addEventListener('pagehide', () => {
    if (active) visits.disconnected(active, active.reason);
  });

  return {
    render, stop,
    async start() {
      try { problem = await visits.restore(); }
      catch { problem = 'storage'; }
      window.addEventListener('deskpane-link', () => link(window.takeDeskPaneLink()));
      setInterval(expire, 1000);
      const linked = link(window.takeDeskPaneLink());
      const entry = visits.confirmed;
      if (!linked && entry && !entry.reason && !visits.pending) open(entry, true);
      else {
        if (entry && !entry.until) visits.disconnected(entry, 'disconnected');
        show('home');
        render();
      }
    },
  };
}
