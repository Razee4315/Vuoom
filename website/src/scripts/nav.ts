export function initNav() {
  const nav = document.querySelector<HTMLElement>('[data-nav]');
  if (!nav) return;

  const btn = nav.querySelector<HTMLButtonElement>('[data-menu-toggle]');
  const sheet = nav.querySelector<HTMLElement>('[data-menu]');
  if (!btn || !sheet) return;
  const html = document.documentElement;
  const events = new AbortController();
  const options = { signal: events.signal };
  const topZone = 32;
  let lastY = 0;
  let frame = 0;

  const reveal = () => {
    lastY = Math.max(0, window.scrollY);
    nav.classList.toggle('is-scrolled', lastY > topZone);
    nav.classList.remove('is-hidden');
  };
  const update = () => {
    frame = 0;
    const y = Math.max(0, window.scrollY);
    // Ignore tiny reversals from trackpads and touch scrolling.
    if (y > topZone && Math.abs(y - lastY) < 8) return;
    const hide = y > topZone && y > lastY && sheet.hidden && !nav.querySelector(':focus-visible');
    lastY = y;
    nav.classList.toggle('is-hidden', hide);
    if (!hide) nav.classList.toggle('is-scrolled', y > topZone);
  };
  const cancelFrame = () => {
    cancelAnimationFrame(frame);
    frame = 0;
  };
  reveal();
  window.addEventListener('scroll', () => {
    if (!frame && !document.hidden) frame = requestAnimationFrame(update);
  }, { passive: true, ...options });
  nav.addEventListener('focusin', reveal, options);
  window.addEventListener('pageshow', reveal, options);
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) cancelFrame();
    else reveal();
  }, options);
  window.addEventListener('pagehide', (event) => {
    cancelFrame();
    if (!event.persisted) events.abort();
  }, options);

  const focusables = () =>
    [...nav.querySelectorAll<HTMLElement>('a, button')].filter(
      (el) => el.offsetParent !== null,
    );

  const setOpen = (open: boolean) => {
    btn.setAttribute('aria-expanded', String(open));
    sheet.hidden = !open;
    html.classList.toggle('menu-open', open);
    btn.setAttribute('aria-label', open ? 'Close menu' : 'Menu');
    document.querySelectorAll<HTMLElement>('main, footer').forEach(el => { el.inert = open; });
    window.dispatchEvent(new CustomEvent(open ? 'vuoom:lock' : 'vuoom:unlock'));
    if (open) sheet.querySelector<HTMLElement>('a')?.focus();
    else btn.focus();
  };

  btn.addEventListener('click', () => setOpen(btn.getAttribute('aria-expanded') !== 'true'), options);
  document.addEventListener('keydown', (e) => {
    if (sheet.hidden) return;
    if (e.key === 'Escape') setOpen(false);
    if (e.key === 'Tab') {
      const list = focusables();
      const first = list[0];
      const lastEl = list[list.length - 1];
      if (e.shiftKey && document.activeElement === first) {
        e.preventDefault();
        lastEl.focus();
      } else if (!e.shiftKey && document.activeElement === lastEl) {
        e.preventDefault();
        first.focus();
      }
    }
  }, options);
  sheet.addEventListener('click', (e) => {
    if ((e.target as HTMLElement).closest('a')) setOpen(false);
  }, options);
  window.matchMedia('(min-width: 821px)').addEventListener('change', (e) => {
    if (e.matches && !sheet.hidden) setOpen(false);
  }, options);
}
