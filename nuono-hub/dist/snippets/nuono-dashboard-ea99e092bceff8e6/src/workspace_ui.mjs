// 仅负责主工作区的 DOM 交互（自定义滚动条、滚动位置恢复、二级导航键盘焦点）；路由、权限与业务状态由 Rust 管理。
export function attachWorkspace(main, rail) {
  const doc = main.ownerDocument, win = doc.defaultView;
  const root = doc.documentElement, thumb = rail.querySelector('.workspace-scrollbar-thumb');
  const forced = win.matchMedia('(forced-colors: active)');
  const listeners = [];
  let frame = 0, disposed = false, drag = null, restoration = null, restoreTimer = 0;
  let layoutDirty = true, range = 0, length = 0, travel = 0, selectedPluginKey = '';
  let lastCustom = null, lastLength = '', lastOffset = '', lastMax = '', lastNow = '', lastPercent = '';
  let percentLang = '', percentFormat = null;
  const listen = (node, type, fn, options) => { node.addEventListener(type, fn, options); listeners.push(() => node.removeEventListener(type, fn, options)); };
  function formatPercent(ratio) {
    const lang = root.lang || 'en';
    if (!percentFormat || percentLang !== lang) {
      percentLang = lang;
      percentFormat = new Intl.NumberFormat(lang, { style: 'percent', maximumFractionDigits: 0 });
    }
    return percentFormat.format(ratio);
  }
  function schedule(measure = true) {
    if (measure) layoutDirty = true;
    if (!disposed && !frame) frame = win.requestAnimationFrame(update);
  }
  const scheduleScroll = () => schedule(false);
  const scheduleLayout = () => schedule(true);
  function cancelRestore() { restoration = null; win.clearTimeout(restoreTimer); restoreTimer = 0; }
  function release() {
    const pointer = drag?.id; drag = null;
    rail.removeAttribute('data-dragging');
    if (pointer !== undefined && rail.hasPointerCapture(pointer)) rail.releasePointerCapture(pointer);
  }
  function scroll(top) { cancelRestore(); main.scrollTo({ top: Math.max(0, Math.min(range, top)), behavior: 'instant' }); scheduleScroll(); }
  function revealSelectedPlugin() {
    const list = main.querySelector('.plugin-list');
    const selected = list?.querySelector('[aria-pressed="true"]');
    const key = selected ? `${selected.getAttribute('title')}/${selected.offsetLeft}/${list.clientWidth}` : '';
    if (selected && key !== selectedPluginKey) {
      const x = selected.offsetLeft - list.offsetLeft;
      if (x < list.scrollLeft) list.scrollLeft = x;
      else if (x + selected.offsetWidth > list.scrollLeft + list.clientWidth) list.scrollLeft = x + selected.offsetWidth - list.clientWidth;
    }
    selectedPluginKey = key;
  }
  function update() {
    frame = 0;
    if (disposed) return;
    const measure = layoutDirty || !!restoration;
    layoutDirty = false;
    if (measure) {
      revealSelectedPlugin();
      if (restoration) {
        let anchor = null;
        try { anchor = restoration.hash && doc.getElementById(decodeURIComponent(restoration.hash.replace(/^#/, ''))); } catch { /* URL 片段无效时保留正常的阅读位置。 */ }
        if (anchor && main.contains(anchor)) { anchor.scrollIntoView({ block: 'start', behavior: 'instant' }); cancelRestore(); }
        else if (!restoration.hash) {
          const target = restoration.top;
          main.scrollTo({ top: Math.min(target, Math.max(0, main.scrollHeight - main.clientHeight)), behavior: 'instant' });
          if (main.scrollHeight - main.clientHeight >= target - 1) cancelRestore();
        }
      }
      const enabled = !forced.matches;
      if (enabled !== lastCustom) {
        lastCustom = enabled;
        if (enabled) main.dataset.scrollbar = 'custom'; else delete main.dataset.scrollbar;
      }
      range = Math.max(0, main.scrollHeight - main.clientHeight);
      const hidden = !enabled || range <= 1 || !main.getClientRects().length;
      if (rail.hidden !== hidden) rail.hidden = hidden;
      if (hidden) { release(); return; }
      length = Math.min(rail.clientHeight, Math.max(52, rail.clientHeight * main.clientHeight / main.scrollHeight));
      travel = Math.max(0, rail.clientHeight - length);
      const nextLength = length.toFixed(2) + 'px';
      if (nextLength !== lastLength) {
        lastLength = nextLength;
        if (thumb) thumb.style.height = nextLength;
      }
      const nextMax = String(Math.round(range));
      if (nextMax !== lastMax) { lastMax = nextMax; rail.setAttribute('aria-valuemax', nextMax); }
    } else if (rail.hidden || range <= 1) {
      return;
    }
    const position = Math.max(0, Math.min(range, main.scrollTop));
    const ratio = position / range;
    const nextOffset = (ratio * travel).toFixed(2) + 'px';
    if (nextOffset !== lastOffset) {
      lastOffset = nextOffset;
      // 直接更新滑块自身 transform，避免在父节点修改可继承 CSS 变量触发子树样式重算。
      if (thumb) thumb.style.transform = `translate3d(-50%, ${nextOffset}, 0)`;
    }
    const nextNow = String(Math.round(position));
    if (nextNow !== lastNow) { lastNow = nextNow; rail.setAttribute('aria-valuenow', nextNow); }
    const nextPercent = formatPercent(ratio);
    if (nextPercent !== lastPercent) { lastPercent = nextPercent; rail.setAttribute('aria-valuetext', nextPercent); }
  }
  listen(main, 'scroll', scheduleScroll, { passive: true });
  for (const type of ['wheel', 'pointerdown', 'keydown']) listen(main, type, cancelRestore, { passive: true });
  listen(main, 'click', event => { if (event.target?.closest?.('.plugin-list')) scheduleLayout(); }, { passive: true });
  listen(rail, 'pointerdown', event => {
    if (event.button !== 0 || travel <= 0) return;
    event.preventDefault(); cancelRestore();
    const y = event.clientY - rail.getBoundingClientRect().top;
    const top = main.scrollTop / range * travel;
    const inside = y >= top && y <= top + length;
    drag = { id: event.pointerId, grab: inside ? y - top : length / 2 };
    rail.setAttribute('data-dragging', ''); rail.setPointerCapture(event.pointerId); rail.focus({ preventScroll: true });
    if (!inside) scroll((y - drag.grab) / travel * range);
  });
  listen(rail, 'pointermove', event => { if (drag?.id === event.pointerId && travel > 0) scroll((event.clientY - rail.getBoundingClientRect().top - drag.grab) / travel * range); });
  for (const type of ['pointerup', 'pointercancel', 'lostpointercapture']) listen(rail, type, release);
  listen(rail, 'keydown', event => {
    const page = Math.max(40, main.clientHeight * .9);
    const next = { ArrowDown: main.scrollTop + 40, ArrowUp: main.scrollTop - 40, PageDown: main.scrollTop + page, PageUp: main.scrollTop - page, Home: 0, End: range }[event.key];
    if (next !== undefined) { event.preventDefault(); scroll(next); }
  });
  listen(rail, 'wheel', event => { event.preventDefault(); scroll(main.scrollTop + event.deltaY * (event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? main.clientHeight : 1)); }, { passive: false });
  listen(doc, 'keydown', event => {
    const item = event.target.closest?.('.module-navigation a');
    if (!item || !['ArrowLeft', 'ArrowRight', 'ArrowUp', 'ArrowDown', 'Home', 'End'].includes(event.key)) return;
    const items = [...item.closest('.module-navigation').querySelectorAll('a')]
      .filter(link => link.getClientRects().length > 0 && !link.closest('[inert]'));
    const index = items.indexOf(item);
    if (index < 0) return;
    const forward = event.key === 'ArrowRight' || event.key === 'ArrowDown';
    const next = event.key === 'Home' ? 0 : event.key === 'End' ? items.length - 1 : (index + (forward ? 1 : -1) + items.length) % items.length;
    event.preventDefault(); items[next]?.focus({ preventScroll: true }); items[next]?.scrollIntoView({ block: 'nearest', inline: 'nearest' });
  });
  listen(win, 'resize', scheduleLayout); listen(forced, 'change', scheduleLayout);
  const resize = new win.ResizeObserver(scheduleLayout); resize.observe(main);
  let observed = new Set();
  function observeContent() {
    const children = new Set(main.children);
    for (const child of observed) if (!children.has(child)) resize.unobserve(child);
    for (const child of children) if (!observed.has(child)) resize.observe(child);
    observed = children;
  }
  observeContent();
  // 只观察直接子节点的增删（切页替换）；页内高度变化交给 ResizeObserver，避免高频文本/日志变动触发全树重测。
  const content = new win.MutationObserver(() => { observeContent(); scheduleLayout(); });
  content.observe(main, { childList: true });
  const theme = new win.MutationObserver(() => { lastPercent = ''; scheduleLayout(); }); theme.observe(root, { attributes: true, attributeFilter: ['data-theme', 'lang'] });
  scheduleLayout();
  return {
    restore(top, hash) {
      cancelRestore(); release(); selectedPluginKey = '';
      restoration = { top, hash };
      restoreTimer = win.setTimeout(() => { cancelRestore(); scheduleLayout(); }, 8000);
      scheduleLayout();
    },
    get restoring() { return !!restoration; },
    destroy() {
      disposed = true; cancelRestore(); release(); if (frame) win.cancelAnimationFrame(frame);
      resize.disconnect(); content.disconnect(); theme.disconnect(); listeners.forEach(remove => remove());
      delete main.dataset.scrollbar; rail.hidden = true;
    },
  };
}
export function restoreWorkspace(handle, top, hash) { handle.restore(top, hash); }
export function workspaceRestoring(handle) { return handle.restoring; }
export function destroyWorkspace(handle) { handle.destroy(); }
