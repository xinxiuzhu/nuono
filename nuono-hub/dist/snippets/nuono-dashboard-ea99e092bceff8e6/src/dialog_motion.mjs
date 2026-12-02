// 通过 WAAPI 驱动遮罩透明度与弹体 transform/opacity（全程走合成器线程，支持中途无缝打断反转）。
const motions = new WeakMap();
const reduced = () => matchMedia('(prefers-reduced-motion: reduce)');

export function animateDialog(mask, open) {
  const previous = motions.get(mask);
  if (previous?.open === open) return previous.finished;
  const panel = mask.querySelector('[data-slot="dialog-content"]');
  const isDrawer = mask.dataset.variant === 'drawer';
  const first = !previous && open && !mask.dataset.motionReady;
  const panelStyle = getComputedStyle(panel);
  const start = {
    maskOpacity: first ? '0' : getComputedStyle(mask).opacity,
    panelOpacity: first ? '0' : panelStyle.opacity,
    transform: first
      ? (isDrawer ? 'translate3d(36px, 0, 0)' : 'translate3d(0, 10px, 0) scale(0.968)')
      : panelStyle.transform,
  };
  destroyDialogMotion(mask);
  mask.dataset.motionReady = 'true';
  const opacity = open ? '1' : '0';
  const transform = open
    ? 'translate3d(0, 0, 0) scale(1)'
    : (isDrawer ? 'translate3d(28px, 0, 0)' : 'translate3d(0, 6px, 0) scale(0.985)');
  mask.style.opacity = opacity;
  panel.style.opacity = opacity;
  panel.style.transform = open ? 'none' : transform;
  const media = reduced();
  if (media.matches || !mask.animate) {
    if (open) {
      mask.style.removeProperty('opacity');
      panel.style.removeProperty('opacity');
      panel.style.removeProperty('transform');
    }
    return Promise.resolve();
  }
  const options = isDrawer
    ? { duration: open ? 260 : 180, easing: open ? 'cubic-bezier(0.19, 1, 0.22, 1)' : 'cubic-bezier(0.4, 0, 1, 1)' }
    : { duration: open ? 180 : 140, easing: open ? 'cubic-bezier(0.22, 1, 0.36, 1)' : 'cubic-bezier(0.4, 0, 1, 1)' };
  const animations = [
    mask.animate([{ opacity: start.maskOpacity }, { opacity }], options),
    panel.animate(
      [
        { opacity: start.panelOpacity, transform: start.transform },
        { opacity, transform },
      ],
      options,
    ),
  ];
  const finish = () => { if (media.matches) animations.forEach(animation => animation.finish()); };
  media.addEventListener('change', finish);
  const state = { open, animations, media, finish };
  state.finished = Promise.all(animations.map(animation => animation.finished.catch(() => {}))).then(() => {
    media.removeEventListener('change', finish);
    if (motions.get(mask) === state) {
      motions.delete(mask);
      animations.forEach(animation => animation.cancel());
      // 打开动画结束后移除内联 transform/opacity，避免面板变成新的包含块（影响内部 fixed 定位元素）。
      if (open) {
        mask.style.removeProperty('opacity');
        panel.style.removeProperty('opacity');
        panel.style.removeProperty('transform');
      }
    }
  });
  motions.set(mask, state);
  return state.finished;
}

export function destroyDialogMotion(mask) {
  const state = motions.get(mask);
  if (!state) return;
  motions.delete(mask);
  state.media.removeEventListener('change', state.finish);
  state.animations.forEach(animation => animation.cancel());
}
