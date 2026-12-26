// One menu at a time, positioned at the pointer or at the element that opened it.
let closeCurrent = null;

export function closeContextMenu() {
  closeCurrent?.();
}

// Keeps the whole menu inside the window.
export function menuPosition(x, y, width, height, viewportWidth, viewportHeight, margin = 8) {
  return {
    left: Math.max(margin, Math.min(x, viewportWidth - width - margin)),
    top: Math.max(margin, Math.min(y, viewportHeight - height - margin)),
  };
}

// `items` holds `{ label, action, disabled, danger }`; `null` draws a separator.
export function openContextMenu({ x, y, label, items, returnFocus = null }) {
  closeContextMenu();
  const menu = document.createElement('div');
  menu.className = 'context-menu';
  menu.setAttribute('role', 'menu');
  menu.setAttribute('aria-label', label);
  for (const item of items) {
    if (!item) {
      const separator = document.createElement('div');
      separator.className = 'context-menu-separator';
      separator.setAttribute('role', 'separator');
      menu.append(separator);
      continue;
    }
    const button = document.createElement('button');
    button.type = 'button';
    button.className = `context-menu-item${item.danger ? ' danger' : ''}`;
    button.setAttribute('role', 'menuitem');
    button.tabIndex = -1;
    button.textContent = item.label;
    button.disabled = Boolean(item.disabled);
    button.addEventListener('click', () => { close(true); item.action(); });
    menu.append(button);
  }

  const close = (restoreFocus = false) => {
    if (closeCurrent !== close) return;
    closeCurrent = null;
    menu.remove();
    document.removeEventListener('pointerdown', onOutside, true);
    document.removeEventListener('scroll', onOutside, true);
    window.removeEventListener('resize', onDismiss);
    window.removeEventListener('blur', onDismiss);
    if (restoreFocus && returnFocus?.isConnected) returnFocus.focus();
  };
  const onOutside = (event) => { if (!menu.contains(event.target)) close(); };
  const onDismiss = () => close();

  menu.addEventListener('contextmenu', (event) => event.preventDefault());
  menu.addEventListener('keydown', (event) => {
    const enabled = [...menu.querySelectorAll('.context-menu-item:not(:disabled)')];
    const index = enabled.indexOf(document.activeElement);
    const targets = { ArrowDown: index + 1, ArrowUp: index < 0 ? -1 : index - 1, Home: 0, End: -1 };
    if (event.key in targets) enabled.at(targets[event.key] % enabled.length)?.focus();
    else if (event.key === 'Escape' || event.key === 'Tab') close(true);
    else return;
    event.preventDefault();
    event.stopPropagation();
  });

  document.body.append(menu);
  const bounds = menu.getBoundingClientRect();
  const position = menuPosition(x, y, bounds.width, bounds.height, window.innerWidth, window.innerHeight);
  menu.style.left = `${position.left}px`;
  menu.style.top = `${position.top}px`;
  closeCurrent = close;
  document.addEventListener('pointerdown', onOutside, true);
  document.addEventListener('scroll', onOutside, true);
  window.addEventListener('resize', onDismiss);
  window.addEventListener('blur', onDismiss);
  (menu.querySelector('.context-menu-item:not(:disabled)') || menu).focus();
}
