(() => {
  const box = () => document.getElementById('boards');
  const pages = new Map([[location.pathname + location.search, Promise.resolve(document.documentElement.outerHTML)]]);
  const load = (url) => {
    if (!pages.has(url)) pages.set(url, fetch(url).then((r) => (r.ok ? r.text() : Promise.reject(new Error(String(r.status))))));
    return pages.get(url);
  };
  const tab = (e) => e.target.closest && e.target.closest('#boards .seg a');

  async function go(url, push) {
    const slow = setTimeout(() => box().classList.add('loading'), 80);
    try {
      const fresh = new DOMParser().parseFromString(await load(url), 'text/html').getElementById('boards');
      if (!fresh) throw new Error('not the same page');
      const focused = box().contains(document.activeElement);
      box().replaceWith(fresh);
      if (push) history.pushState(null, '', url);
      if (focused) fresh.querySelector(`.seg a[href="${CSS.escape(url)}"]`)?.focus();
    } catch {
      pages.delete(url);
      location.href = url;
    } finally {
      clearTimeout(slow);
    }
  }

  ['pointerover', 'focusin', 'touchstart'].forEach((type) => document.addEventListener(type, (e) => {
    const a = tab(e);
    if (a) load(a.getAttribute('href')).catch(() => {});
  }, { passive: true }));
  document.addEventListener('click', (e) => {
    const a = tab(e);
    if (!a || e.button || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    e.preventDefault();
    if (!a.hasAttribute('aria-current')) go(a.getAttribute('href'), true);
  });
  document.addEventListener('click', (e) => document.querySelectorAll('.drop[open]').forEach((d) => d.contains(e.target) || d.removeAttribute('open')));
  document.addEventListener('keydown', (e) => e.key === 'Escape' && document.querySelectorAll('.drop[open]').forEach((d) => d.removeAttribute('open')));
  addEventListener('popstate', () => go(location.pathname + location.search, false));
})();
