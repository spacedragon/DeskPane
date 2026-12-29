// Run synchronously before modules. No parsing, decoding or requests until
// the fragment is gone. Keep at most one link, including during startup.
(() => {
  let pending;
  function read() {
    const fragment = location.hash;
    if (!fragment) return;
    try { history.replaceState(null, '', location.pathname); }
    catch { return; } // Startup will show the local safety notice.
    pending = fragment.slice(1);
    window.dispatchEvent(new Event('deskpane-link'));
  }
  read();
  window.addEventListener('hashchange', read);
  window.takeDeskPaneLink = () => {
    const value = pending;
    pending = undefined;
    return value;
  };
})();
