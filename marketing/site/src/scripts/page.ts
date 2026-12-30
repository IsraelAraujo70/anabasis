// The small things of the landing page: the entrance, the late button, the tabs and the copy buttons.
const root = document.documentElement;
requestAnimationFrame(() => requestAnimationFrame(() => root.classList.add('m-enter-done')));

// The button of the header shows up when the one of the hero is gone.
const main = document.querySelector('.hero .btn')!;
new IntersectionObserver(([entry]) => root.classList.toggle('past-hero', !entry!.isIntersecting), { rootMargin: '-64px 0px 0px' }).observe(main);

for (const list of document.querySelectorAll('[role=tablist]')) {
  const tabs = [...list.querySelectorAll<HTMLButtonElement>('[role=tab]')];
  const choose = (tab: HTMLButtonElement) => {
    for (const t of tabs) {
      const on = t === tab;
      t.setAttribute('aria-selected', String(on));
      t.tabIndex = on ? 0 : -1;
      document.getElementById(t.getAttribute('aria-controls')!)!.hidden = !on;
    }
  };
  tabs.forEach((tab, i) => {
    tab.addEventListener('click', () => choose(tab));
    tab.addEventListener('keydown', (event) => {
      const to = { ArrowRight: i + 1, ArrowLeft: i - 1, Home: 0, End: tabs.length - 1 }[event.key];
      if (to === undefined) return;
      event.preventDefault();
      const next = tabs[(to + tabs.length) % tabs.length]!;
      choose(next);
      next.focus();
    });
  });
}

for (const button of document.querySelectorAll<HTMLButtonElement>('[data-copy]')) {
  const label = button.querySelector<HTMLElement>('[data-label]')!;
  const words = label.textContent;
  button.addEventListener('click', async () => {
    try {
      await navigator.clipboard.writeText(button.dataset.copy!);
      label.textContent = 'Copied';
    } catch {
      label.textContent = 'Not copied';
    }
    setTimeout(() => (label.textContent = words), 1800);
  });
}
