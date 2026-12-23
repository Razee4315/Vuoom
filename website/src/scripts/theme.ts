// Light or dark, remembered on this device. The first paint is set inline in Base.astro.
export function initTheme() {
  const root = document.documentElement;
  const btn = document.querySelector<HTMLButtonElement>('[data-theme-toggle]');
  const label = document.querySelector<HTMLElement>('[data-theme-label]');
  const bar = document.querySelector<HTMLMetaElement>('meta[name="theme-color"]');
  if (!btn) return;
  const show = () => {
    const dark = root.dataset.theme === 'dark';
    btn.setAttribute('aria-label', dark ? 'Switch to light' : 'Switch to dark');
    btn.removeAttribute('aria-pressed');
    if (label) label.textContent = dark ? 'Light' : 'Dark';
    bar?.setAttribute('content', dark ? '#111114' : '#f3f3f5');
  };
  btn.addEventListener('click', () => {
    root.dataset.theme = root.dataset.theme === 'dark' ? 'light' : 'dark';
    try {
      localStorage.setItem('vuoom-theme', root.dataset.theme);
    } catch {}
    show();
  });
  show();
}
