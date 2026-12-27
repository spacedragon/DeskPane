// Starts the page and runs the list of Hosts.
import { LANGUAGES, known, label, language, pick, setLanguage, t, translate } from './i18n.js';
import * as store from './store.js';
import { hostMessage, load, newKey, parsePairing, RelayTransport } from './transport.js';
import { Viewer } from './viewer.js';

const $ = (id) => document.getElementById(id);
let settings = { language: '', name: '', control: true, muted: false, direct: false, limit: null };
let hosts = [];
let key = null;
let transport = null;
let viewer = null;
let pairing = null;

function show(screen) {
  for (const id of ['home', 'session', 'notice']) $(id).hidden = id !== screen;
}

function notice({ title = 'DeskPane', text, button, go }) {
  $('notice-title').textContent = title;
  $('notice-text').textContent = text;
  $('notice-go').hidden = !button;
  $('notice-go').textContent = button ?? '';
  $('notice-go').onclick = go;
  show('notice');
}

let toastTimer;
function toast(text) {
  $('toast').textContent = text;
  $('toast').hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { $('toast').hidden = true; }, 4000);
}

/** Resolves to whether the user agreed. */
function ask({ title, text, yes, id }) {
  $('confirm-title').textContent = title;
  $('confirm-text').textContent = text;
  $('confirm-id').textContent = id;
  $('confirm-yes').textContent = yes;
  const dialog = $('confirm');
  dialog.showModal();
  $('confirm-no').focus();
  return new Promise((resolve) => {
    $('confirm-yes').onclick = () => dialog.close('yes');
    $('confirm-no').onclick = () => dialog.close('');
    dialog.onclose = () => { resolve(dialog.returnValue === 'yes'); dialog.returnValue = ''; };
  });
}

function browserName() {
  const agent = navigator.userAgent;
  const name = [['Edg', 'Edge'], ['Firefox', 'Firefox'], ['FxiOS', 'Firefox'], ['CriOS', 'Chrome'], ['Chrome', 'Chrome'], ['Safari', 'Safari']]
    .find(([mark]) => agent.includes(mark))?.[1] ?? 'Browser';
  const system = [['iPhone', 'iPhone'], ['iPad', 'iPad'], ['Android', 'Android'], ['Windows', 'Windows'], ['Mac', 'Mac'], ['CrOS', 'ChromeOS'], ['Linux', 'Linux']]
    .find(([mark]) => agent.includes(mark))?.[1];
  return system ? `${name} · ${system}` : name;
}

const saveSettings = () => store.write('settings', settings).catch(() => {});
const saveHosts = () => store.write('hosts', hosts);

function makeTransport() {
  transport = new RelayTransport(key, settings.name || browserName());
}

// Hosts ------------------------------------------------------------------------

function renderHosts() {
  $('no-hosts').hidden = hosts.length > 0;
  $('hosts').replaceChildren(...hosts.map((host) => {
    const item = document.createElement('li');
    const about = document.createElement('div');
    const name = document.createElement('strong');
    name.textContent = host.name;
    const used = document.createElement('span');
    const time = host.used && new Date(host.used).toLocaleString(language(), { dateStyle: 'medium', timeStyle: 'short' });
    used.textContent = time ? t('last_used', { time }) : t('never_used');
    about.append(name, used);
    const remove = document.createElement('button');
    remove.textContent = t('remove');
    label(remove, t('remove_label', { name: host.name }));
    remove.onclick = () => forget(host);
    const connect = document.createElement('button');
    connect.className = 'primary';
    connect.textContent = t('connect');
    label(connect, t('connect_label', { name: host.name }));
    connect.onclick = () => open(host);
    item.append(about, remove, connect);
    return item;
  }));
}

function open(host) {
  show('session');
  viewer.connect(transport, host, {
    connected: () => {
      host.used = Date.now();
      saveHosts().catch(() => {});
    },
  });
}

async function exit(action, host) {
  viewer.leave();
  renderHosts();
  show('home');
  if (action === 'forget') {
    hosts = hosts.filter((h) => h !== host);
    await saveHosts();
    renderHosts();
    $('ticket').focus();
  }
}

async function forget(host) {
  const sure = await ask({
    title: t('remove_title', { name: host.name }), text: t('remove_text'), yes: t('remove'), id: transport.deviceId,
  });
  if (!sure) return;
  hosts = hosts.filter((h) => h !== host);
  await saveHosts();
  renderHosts();
}

// Pairing ----------------------------------------------------------------------

function status(text = '', kind = '') {
  $('pair-status').textContent = text;
  $('pair-status').className = kind;
}

const problem = (code) => status(t(known(`e_${code}`) ? `e_${code}` : 'e_pairing_incomplete'), 'bad');

/** Moves the code out of the pasted text and says which Host it is for. */
function recognize() {
  if (!$('ticket').value.trim()) return status();
  try {
    const { ticket, id, code } = parsePairing($('ticket').value);
    if (code) {
      $('code').value = code;
      $('ticket').value = ticket;
    }
    status(t('found_host', { id: `${id.slice(0, 8)}…${id.slice(-8)}` }));
  } catch (error) {
    problem(error.code);
  }
}

async function pair(event) {
  event.preventDefault();
  if (pairing) return;
  let target;
  try {
    target = parsePairing($('ticket').value);
  } catch (error) {
    problem(error.code);
    return $('ticket').focus();
  }
  const code = $('code').value.trim() || target.code || '';
  if (!/^\d{6}$/.test(code)) {
    status(t('code_needed'), 'bad');
    return $('code').focus();
  }
  settings.name = $('name').value.trim();
  saveSettings();
  makeTransport();
  const attempt = pairing = {};
  $('pair-go').disabled = true;
  $('pair-cancel').hidden = false;
  status(t('pairing'));
  try {
    const reply = await transport.pair(target.ticket, code);
    // The Host has used the code up, even if the user cancelled just now.
    if (!reply.approved || !reply.auth_token) {
      const reason = reply.reason && hostMessage(language(), reply.reason);
      if (pairing === attempt) status(reason || t('e_pairing_incomplete'), 'bad');
      $('code').value = '';
      return;
    }
    const host = { id: target.id, ticket: target.ticket, token: reply.auth_token, name: reply.host_name || target.id.slice(0, 8), used: 0 };
    hosts = [host, ...hosts.filter((h) => h.id !== host.id)];
    await saveHosts();
    store.keep();
    $('ticket').value = $('code').value = '';
    renderHosts();
    status(`${t('paired', { name: host.name })}. ${t('paired_linux')}`, 'good');
  } catch (error) {
    if (pairing !== attempt) return;
    if (error.kind === 'host') status(viewer.explain(error), 'bad');
    else problem(error.kind ? error.code : 'storage');
  } finally {
    if (pairing === attempt) endPairing();
  }
}

function endPairing() {
  pairing = null;
  $('pair-go').disabled = false;
  $('pair-cancel').hidden = true;
}

// This browser -----------------------------------------------------------------

async function clearIdentity() {
  const sure = await ask({ title: t('clear_title'), text: t('clear_text'), yes: t('clear'), id: transport.deviceId });
  if (!sure) return;
  transport.abort();
  const kept = { language: settings.language };
  try {
    await store.clear();
    hosts = [];
    settings = Object.assign(settings, { name: '', control: true, muted: false, direct: false, limit: null }, kept);
    key = newKey();
    await store.write('key', key);
    await saveSettings();
  } catch {
    return toast(t('e_storage'));
  }
  makeTransport();
  render();
  status();
  toast(t('clear_done'));
}

async function copyId() {
  try {
    await navigator.clipboard.writeText($('device-id').value);
    toast(t('copied'));
  } catch {
    $('device-id').select();
    toast(t('copy_failed'));
  }
}

function render() {
  translate(document);
  const [first] = $('language').options;
  if (first) first.textContent = t('follow_system');
  $('device-id').value = transport.deviceId;
  $('name').placeholder = browserName();
  $('name').value = settings.name;
  renderHosts();
  viewer.render();
}

function applyLanguage() {
  setLanguage(settings.language || pick(navigator.languages ?? [navigator.language]));
}

async function start() {
  applyLanguage();
  translate(document);
  notice({ text: t('loading') });
  if (!window.isSecureContext) return notice({ text: t('e_insecure') });
  if (typeof WebAssembly === 'undefined' || typeof VideoDecoder === 'undefined' || !window.indexedDB) {
    return notice({ text: t('e_unsupported') });
  }
  try {
    await load();
  } catch {
    return notice({ text: t('e_load'), button: t('retry'), go: () => location.reload() });
  }
  try {
    settings = { ...settings, ...await store.read('settings') };
    applyLanguage();
  } catch {
    return notice({ text: t('e_storage') });
  }
  await enter(false);
}

async function enter(takeOver) {
  const mine = await store.claim({
    takeOver,
    lost: () => {
      viewer?.leave();
      transport?.abort();
      elsewhere();
    },
  });
  if (!mine) return elsewhere();
  try {
    key = await store.read('key');
    if (!key) {
      key = newKey();
      await store.write('key', key);
    }
    hosts = await store.read('hosts') ?? [];
  } catch {
    return notice({ text: t('e_storage') });
  }
  viewer ??= new Viewer({
    settings, save: saveSettings, message: (text) => hostMessage(language(), text), exit, toast,
  });
  await viewer.prepare();
  try {
    makeTransport();
  } catch {
    return notice({ text: t('e_identity_damaged'), button: t('clear'), go: () => store.clear().then(() => location.reload()) });
  }
  render();
  show('home');
}

function elsewhere() {
  notice({ title: t('other_page'), text: t('other_page_hint'), button: t('use_here'), go: () => enter(true) });
}

$('language').append(new Option('', ''), ...Object.entries(LANGUAGES).map(([tag, name]) => new Option(name, tag)));
$('language').onchange = (event) => {
  settings.language = event.target.value;
  saveSettings();
  applyLanguage();
  render();
  recognize();
};
$('ticket').addEventListener('input', recognize);
$('pair').addEventListener('submit', pair);
$('pair-cancel').onclick = () => { endPairing(); transport.abort(); status(); };
$('copy-id').onclick = copyId;
$('clear').onclick = clearIdentity;
// A page from the back/forward cache has lost its connections.
window.addEventListener('pageshow', (event) => { if (event.persisted) location.reload(); });
// Only an iPhone or iPad deletes the storage of pages that are not visited.
$('storage-hint').hidden = !(/iPhone|iPad/.test(navigator.userAgent) || (/Mac/.test(navigator.platform) && !/Chrome|Firefox/.test(navigator.userAgent)));

start().then(() => { $('language').value = settings.language; });
