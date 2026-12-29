import { Directory } from './directory.js';
import { known, language, sharingNotice, t } from './i18n.js';
import { setupPaired } from './paired.js';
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
    if (options.automatic && !this.visits.canRetry(this.entry)) throw { code: 'manual' };
    return super.open(options);
  }

  connected() {
    this.visits.update(this.entry, { until: null, reason: null, busySince: null });
  }

  get busySince() { return this.automatic ? this.entry.busySince : null; }

  lost(busySince) {
    this.visits.disconnected(this.entry, busySince == null ? this.entry.reason : 'busy', busySince);
  }
}

export function setupVisits({ viewer, name, show }) {
  const client = ({ host, relay, secret, token }) => Client.visit(host, relay, name(), secret, token);
  let active, retry, selected, unfinished, busy = false, problem = '', generation = 0;

  const paired = setupPaired({
    viewer, client, directory, show, render,
    busy(value) { busy = value; render(); },
    current() {
      const start = generation;
      return () => start === generation;
    },
  });
  const { pairs } = paired;
  // A storage warning must survive navigation and the independent Host result.
  let endWarning;
  const visits = new Visits(client, (code) => {
    if (code === 'end_storage' || code === 'end_cleared') endWarning = { local: 'e_' + code };
    else problem = code;
  }, pairs);
  const attempts = () => [...visits.unfinished, ...pairs.unfinished].sort((a, b) => b.created - a.created);

  // Keep the same selection while updating the countdown or pruning a
  // different entry. Option values are positions, never credentials.
  function choose(id, entries, current) {
    const field = $(id);
    field.hidden = entries.length < 2;
    current = entries.find((item) => item.id === current?.id) ?? entries[0];
    if (!field.hidden) {
      const labels = entries.map((entry, i) => {
        const time = new Date(entry.created).toLocaleTimeString(language());
        return [i + 1, entry.name, time].filter(Boolean).join(' · ');
      });
      if (field.length !== labels.length || labels.some((text, i) => field.options[i].textContent !== text)) {
        field.replaceChildren(...labels.map((text, index) => new Option(text, index)));
      }
      field.selectedIndex = entries.indexOf(current);
    }
    return current;
  }

  const delayed = () => problem === 'limited' || problem === 'unavailable';

  function renderProblem() {
    const warning = endWarning && [t(endWarning.local), endWarning.result && t(endWarning.result)].filter(Boolean).join(' ');
    const message = problem && t(known('e_' + problem) ? 'e_' + problem : 'e_connection_lost');
    const seconds = delayed() && directory.waitSeconds;
    let wait;
    if (seconds) {
      const pad = (n) => String(n).padStart(2, '0');
      const minutes = Math.floor(seconds / 60);
      const time = (minutes >= 60 ? Math.floor(minutes / 60) + ':' + pad(minutes % 60) : minutes) + ':' + pad(seconds % 60);
      wait = t('lookup_wait', { time });
    }
    $('end-dismiss').hidden = !endWarning;
    const text = [warning, message, wait].filter(Boolean).join(' ');
    if ($('problem').textContent !== text) $('problem').textContent = text;
  }

  function render() {
    selected = choose('visit-choice', visits.available, selected);
    paired.draw();
    const pending = attempts();
    unfinished = choose('attempt-choice', pending, unfinished);
    if (retry && !pending.some((item) => item.id === retry.id)) {
      retry = null;
      $('code').value = '';
    }
    const entry = selected;
    $('return').hidden = !entry || !!active;
    if (entry && !active) {
      const remaining = Math.max(0, Math.ceil((entry.until - Date.now()) / 1000));
      const time = Math.floor(remaining / 60) + ':' + String(remaining % 60).padStart(2, '0');
      $('reason').textContent = t(entry.reason || 'disconnected', { name: entry.name });
      $('remaining').textContent = t(['busy', 'taken_over'].includes(entry.reason) ? 'remaining' : 'reconnect_time', { time });
    }
    $('pending').hidden = !pending.length || !!retry;
    $('fresh').hidden = !retry;
    $('number').hidden = document.querySelector('label[for="number"]').hidden = !!retry;
    $('submit').textContent = t(busy || (retry ? 'recover' : 'connect'));
    $('code-hint').textContent = t(retry ? 'retry_hint' : 'code_hint');
    renderProblem();
    for (const node of document.querySelectorAll('#home button, #home input, #visit-choice, #attempt-choice')) node.disabled = busy;
  }

  function stop(error, end = false) {
    if (paired.stop(error)) return;
    const entry = active;
    active = null;
    if (end && entry) return notifyEnd(entry, () => viewer.leave(true));
    viewer.leave(!entry);
    if (!entry) return;
    if (error?.code === 'expired'
        || ['deskpane:invalid_token', 'deskpane:revoked'].includes(error?.message)) {
      visits.remove(entry);
      problem = error?.code === 'expired' ? 'expired' : 'ended';
    } else {
      const reason = error?.message === 'taken_over' ? 'taken_over'
        : error?.code === 'session_busy' ? 'busy' : 'disconnected';
      visits.disconnected(entry, reason);
      if (error && error.code !== 'manual' && reason === 'disconnected') {
        problem = sharingNotice(error.message) ?? error.code;
      }
    }
    render();
  }

  function open(entry, automatic = false) {
    if (!entry || visits.expired(entry)) return expire();
    problem = '';
    retry = null;
    paired.clear();
    if (entry.purpose === 'paired') return paired.open(entry, 'remember');
    selected = active = entry;
    const transport = new VisitTransport(client(entry), visits, entry, automatic);
    $('end-live').hidden = false;
    show('session');
    viewer.connect(transport);
  }

  function expire() {
    const entry = active ?? selected;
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
    const count = visits.unfinished.length;
    visits.prune();
    pairs.prune();
    if ((entry && !active) || count !== visits.unfinished.length) render();
    else if (delayed()) renderProblem();
  }

  function link(fragment) {
    if (fragment === undefined) return false;
    generation++;
    paired.clear();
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
    paired.clear();
    busy = 'connecting';
    render();
    try {
      const route = previous ?? await directory.lookup(number);
      if (current !== generation) return;
      const entry = await visits.admit(route, number ?? '', code, previous);
      if (current !== generation) {
        if (entry.purpose !== 'paired') visits.disconnected(entry, 'disconnected');
        return;
      }
      $('number').value = '';
      await open(entry);
    } catch (error) {
      if (current !== generation) return;
      problem = error.code ?? 'connection_lost';
      if (!previous && problem !== 'wrong_code') directory.forget();
      if (problem === 'code_used' && attempts().length) problem = 'used_retry';
      if (previous && !attempts().some((item) => item.id === previous.id)) retry = null;
    } finally {
      busy = false;
      render();
    }
  }

  $('join').onsubmit = submit;
  $('visit-choice').onchange = (event) => {
    selected = visits.available[event.target.selectedIndex];
    problem = '';
    render();
  };
  $('attempt-choice').onchange = (event) => {
    unfinished = attempts()[event.target.selectedIndex];
  };
  $('recover').onclick = () => {
    retry = unfinished;
    $('code').value = problem = '';
    render();
    $('code').focus();
  };
  $('fresh').onclick = () => {
    retry = null;
    $('code').value = problem = '';
    render();
  };
  async function notifyEnd(entry, close) {
    busy = 'ending';
    problem = '';
    endWarning = null;
    const notification = visits.end(entry, close);
    render();
    try {
      await notification;
      if (endWarning) endWarning.result = 'end_sent';
    } catch {
      endWarning ??= { local: 'end_removed' };
      endWarning.result = 'e_end_offline';
    } finally {
      busy = false;
      render();
    }
  }
  $('resume').onclick = () => open(selected);
  $('end-dismiss').onclick = () => {
    endWarning = null;
    renderProblem();
  };
  $('end').onclick = () => notifyEnd(selected);
  $('end-live').onclick = () => { stop(null, true); show('home'); };
  window.addEventListener('pagehide', () => {
    if (active) visits.disconnected(active, active.reason, active.busySince);
  });

  return {
    render, stop,
    async start() {
      pairs.restore().then(render, () => { problem = 'pair_storage'; render(); });
      try { problem = await visits.restore(); }
      catch { problem = 'storage'; }
      window.addEventListener('deskpane-link', () => link(window.takeDeskPaneLink()));
      setInterval(expire, 1000);
      document.addEventListener('visibilitychange', () => {
        if (!document.hidden && delayed()) renderProblem();
      });
      const linked = link(window.takeDeskPaneLink());
      const entry = visits.automatic;
      if (!linked && entry) open(entry, true);
      else {
        for (const item of visits.available) {
          if (!item.until) visits.disconnected(item, 'disconnected');
        }
        show('home');
        render();
      }
    },
  };
}
