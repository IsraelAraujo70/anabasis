// The small things of the landing page: the entrance, the menu, the tabs and the copy button.
const root = document.documentElement;
requestAnimationFrame(() => requestAnimationFrame(() => root.classList.add('m-enter-done')));

const toggle = document.querySelector<HTMLButtonElement>('.nav__toggle')!;
const menu = (open: boolean) => {
  toggle.setAttribute('aria-expanded', String(open));
  root.classList.toggle('menu-open', open);
};
toggle.addEventListener('click', () => menu(toggle.getAttribute('aria-expanded') !== 'true'));
document.getElementById('menu')!.addEventListener('click', () => menu(false));
addEventListener('keydown', (event) => {
  if (event.key === 'Escape' && root.classList.contains('menu-open')) { menu(false); toggle.focus(); }
});
matchMedia('(min-width: 1024px)').addEventListener('change', () => menu(false));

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
  button.addEventListener('click', async () => {
    await navigator.clipboard.writeText(button.dataset.copy!);
    button.dataset.copied = '';
    setTimeout(() => delete button.dataset.copied, 1800);
  });
}
