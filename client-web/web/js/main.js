// Starts the page and preserves legacy session keys.
import { setupVisits } from './join.js';
import { LANGUAGES, known, language, pick, setLanguage, t, translate } from './i18n.js';
import { checkKey, hostMessage, load, RelayTransport } from './transport.js';
import { Viewer } from './viewer.js';

const $ = (id) => document.getElementById(id);
const SETTINGS = 'deskpane';
const settings = { language: '', control: true, muted: false, direct: false, limit: null };
let viewer = null, join;

function show(screen) {
  for (const id of ['home', 'session', 'notice']) $(id).hidden = id !== screen;
}

function notice(text, button) {
  $('notice-text').textContent = text;
  $('notice-go').hidden = !button;
  $('notice-go').textContent = button ?? '';
  $('notice-go').onclick = () => location.reload();
  show('notice');
}

let toastTimer;
function toast(text) {
  $('toast').textContent = text;
  $('toast').hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { $('toast').hidden = true; }, 4000);
}

function browserName() {
  const agent = navigator.userAgent;
  const name = [['Edg', 'Edge'], ['Firefox', 'Firefox'], ['FxiOS', 'Firefox'], ['CriOS', 'Chrome'], ['Chrome', 'Chrome'], ['Safari', 'Safari']]
    .find(([mark]) => agent.includes(mark))?.[1];
  const system = [['iPhone', 'iPhone'], ['iPad', 'iPad'], ['Android', 'Android'], ['Windows', 'Windows'], ['Mac', 'Mac'], ['CrOS', 'ChromeOS'], ['Linux', 'Linux']]
    .find(([mark]) => agent.includes(mark))?.[1];
  if (!name) return t('browser');
  return system ? `${name} · ${system}` : name;
}

/** Only how the page looks and behaves. Nothing about a Host is ever stored. */
function save() {
  try {
    localStorage.setItem(SETTINGS, JSON.stringify(settings));
  } catch { /* Private browsing. The settings last until the page is closed. */ }
}

function restore() {
  try {
    const stored = JSON.parse(localStorage.getItem(SETTINGS)) ?? {};
    for (const name of Object.keys(settings)) {
      if (name in stored) settings[name] = stored[name];
    }
  } catch { /* As above, or damaged. */ }
}

// Session key ------------------------------------------------------------------

function status(code) {
  const key = known(`e_${code}`) ? `e_${code}` : 'e_connection_lost';
  $('key-status').textContent = code ? t(key) : '';
  $('key-status').dataset.code = code ?? '';
}

/** Explains a wrong paste at once, but not a key that is still being typed. */
function check() {
  const text = $('key').value;
  try {
    if (text.trim()) checkKey(text);
    status();
  } catch (error) {
    status(error.code);
  }
}

function connect(event) {
  event.preventDefault();
  let transport;
  try {
    transport = new RelayTransport($('key').value, browserName());
  } catch (error) {
    status(error.code);
    return $('key').focus();
  }
  // From here on only the WASM module has it.
  $('key').value = '';
  status();
  show('session');
  $('end-live').hidden = true;
  viewer.connect(transport);
}

function exit(error) {
  join.stop(error);
  show('home');
  if ($('legacy').open) $('key').focus();
}

function render() {
  translate(document);
  const [first] = $('language').options;
  first.textContent = t('follow_system');
  if ($('key-status').dataset.code) status($('key-status').dataset.code);
  viewer?.render();
  join?.render();
}

const applyLanguage = () => setLanguage(settings.language || pick(navigator.languages ?? [navigator.language]));

async function start() {
  const failed = !window.takeDeskPaneLink || location.hash;
  if (failed) {
    const clear = () => {
      try { history.replaceState(null, '', location.pathname); }
      catch { /* Stay on the local safety notice if history is blocked. */ }
    };
    window.addEventListener('hashchange', clear);
    clear();
  }
  restore();
  applyLanguage();
  $('language').append(new Option('', ''), ...Object.entries(LANGUAGES).map(([tag, name]) => new Option(name, tag)));
  $('language').value = settings.language;
  render();
  if (failed) return notice(t('e_link_load'));
  notice(t('loading'));
  if (!window.isSecureContext) return notice(t('e_insecure'));
  if (typeof WebAssembly === 'undefined' || typeof VideoDecoder === 'undefined') return notice(t('e_unsupported'));
  try {
    await load();
  } catch {
    return notice(t('e_load'), t('retry'));
  }
  viewer = new Viewer({ settings, save, message: (text) => hostMessage(language(), text), exit, toast });
  await viewer.prepare();
  // Before a key is spent on a picture that never appears.
  if (!viewer.codecs.length) return notice(t('e_undecodable'));
  $('iphone').hidden = !/iPhone/.test(navigator.userAgent);
  join = setupVisits({ viewer, name: browserName, show });
  render();
  await join.start();
}

$('language').onchange = (event) => {
  settings.language = event.target.value;
  save();
  applyLanguage();
  render();
};
$('key').addEventListener('input', check);
$('connect').addEventListener('submit', connect);
// A page from the back/forward cache has lost its connection.
window.addEventListener('pageshow', (event) => { if (event.persisted) location.reload(); });

start();
