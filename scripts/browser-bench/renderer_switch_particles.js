// 仅拼入受控粒子专项。首次脚本应答先结束计时，再对前台窗口取两次样。
async function inspectParticles(win, phase, index, start) {
  const read = async () => JSON.parse(await win.webContents.executeJavaScript(`(() => {
    const dots = Array.from(document.querySelectorAll('#verve-particles span'));
    const animations = document.getAnimations();
    const running = animations.filter(a => a.playState === 'running');
    const particles = running.filter(a => a.animationName === 'verveParticleDrift');
    return JSON.stringify({
      hidden: document.hidden, running: running.length,
      others: running.length - particles.length,
      dots: dots.map(node => {
        const style = getComputedStyle(node);
        const box = node.getBoundingClientRect();
        const anim = particles.find(a => a.effect && a.effect.target === node);
        return {
          opacity: Number(style.opacity), transform: style.transform,
          clock: anim ? anim.currentTime : null,
          visible: style.visibility !== 'hidden' && box.width > 0 && box.height > 0 &&
                   box.left >= 0 && box.top >= 0 &&
                   box.right <= innerWidth && box.bottom <= innerHeight
        };
      })
    });
  })()`));
  const before = await read();
  const firstMs = Date.now() - start;
  await sleep(200);
  const after = await read();
  const lastMs = Date.now() - start;
  console.log('VERVE_PARTICLES', phase, index, JSON.stringify({firstMs,lastMs,before,after}));
}
