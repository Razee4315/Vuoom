// Things below the fold rise in once. No library: the browser animates it.
export function initReveal() {
  const els = [...document.querySelectorAll<HTMLElement>('[data-reveal]')].filter(
    (el) => el.getBoundingClientRect().top > window.innerHeight * 0.92,
  );
  if (!els.length) return;
  els.forEach((el) => {
    el.style.opacity = '0';
  });
  const io = new IntersectionObserver(
    (list) => {
      for (const { isIntersecting, target } of list) {
        if (!isIntersecting) continue;
        io.unobserve(target);
        const el = target as HTMLElement;
        el.style.opacity = '';
        el.animate(
          { opacity: [0, 1], transform: ['translateY(22px)', 'none'] },
          { duration: 650, easing: 'cubic-bezier(0.16, 1, 0.3, 1)' },
        );
      }
    },
    { rootMargin: '0px 0px -8% 0px' },
  );
  els.forEach((el) => io.observe(el));
}
