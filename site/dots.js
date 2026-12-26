// A field of dots that draws the mark, and anything else that can be drawn as
// a path or a word. Lit dots are the same few hundred from one picture to the
// next: they travel. All of them part around the pointer. A field is drawn
// only while it is in view and something on it moves; under reduced motion it
// is drawn once.

const reduce = matchMedia('(prefers-reduced-motion: reduce)').matches;
const dark = matchMedia('(prefers-color-scheme: dark)');

/** The mark: the rune thurisaz, a stave and a thorn, and a cursor. */
export const MARK = { path: 'M7 4V28M7 9.5L18.5 16L7 22.5M20.5 26.5H26.5', wide: 3.1, cursor: [19.5, 24] };

// Which dots a picture lights, sampled from a drawing of it, and where along
// its first stroke each one lies.
function sample(picture, columns, rows) {
  const scale = 4;
  const canvas = document.createElement('canvas');
  canvas.width = columns * scale;
  canvas.height = rows * scale;
  const context = canvas.getContext('2d', { willReadFrequently: true });
  context.fillStyle = context.strokeStyle = '#fff';
  const unit = canvas.height / 32;
  if (picture.word) {
    context.font = `${picture.weight || 700} ${rows * scale * (picture.size || 1.1)}px ${picture.font}`;
    context.textAlign = 'center';
    context.textBaseline = 'middle';
    context.letterSpacing = picture.spacing || '0px';
    context.fillText(picture.word, canvas.width / 2, canvas.height * (picture.at || .5));
  } else {
    context.scale(unit, unit);
    context.lineWidth = picture.wide || 3;
    context.lineJoin = 'miter';
    if (picture.path) context.stroke(new Path2D(picture.path));
    if (picture.fill) context.fill(new Path2D(picture.fill), 'evenodd');
  }
  const { data } = context.getImageData(0, 0, canvas.width, canvas.height);
  const points = [];
  if (picture.path) {
    const line = document.createElementNS('http://www.w3.org/2000/svg', 'path');
    line.setAttribute('d', picture.path);
    const total = line.getTotalLength();
    for (let i = 0; i <= 160; i++) {
      const point = line.getPointAtLength((total * i) / 160);
      points.push([point.x, point.y, i / 160]);
    }
  }
  const lit = [];
  for (let y = 0; y < rows; y++) {
    for (let x = 0; x < columns; x++) {
      let sum = 0;
      for (let sy = 0; sy < scale; sy++) {
        for (let sx = 0; sx < scale; sx++) sum += data[((y * scale + sy) * canvas.width + x * scale + sx) * 4 + 3];
      }
      const ink = sum / (255 * scale * scale);
      if (ink < .18) continue;
      const px = ((x + .5) * scale) / unit;
      const py = ((y + .5) * scale) / unit;
      let along = x / columns;
      let best = Infinity;
      for (const [sx, sy, t] of points) {
        const d = (sx - px) ** 2 + (sy - py) ** 2;
        if (d < best) { best = d; along = t; }
      }
      lit.push({ x, y, ink, along, cursor: Boolean(picture.cursor && px > picture.cursor[0] && py > picture.cursor[1]) });
    }
  }
  return lit;
}

/**
 * Draws `picture` on the canvas. Returns `show(picture)` to change it and
 * `ripple(x, y)` to send a wave through the dots from a point of the window.
 *
 * With `place(width, height)`, which returns `{ pitch, x, y }`, the field fills
 * the whole canvas with dots `pitch` pixels apart and the picture stands in it
 * from the dot at `x`, `y` on. `shade(x, y)` says how visible the unlit dots
 * are at a share of the width and the height.
 */
export function field(canvas, { columns = 37, rows = 37, picture, faint = 1, listen = canvas, place = null, shade = () => 1 } = {}) {
  const context = canvas.getContext('2d');
  if (!context) return null;
  let width = 0;
  let height = 0;
  let ratio = 1;
  let visible = false;
  let running = false;
  let started = 0;
  let changed = 0;
  let last = 0;
  let timer = 0;
  let blinking = false;
  const pointer = { x: -1e4, y: -1e4, tx: -1e4, ty: -1e4 };
  const waves = [];
  let across = columns;
  let down = rows;
  let shiftX = 0;
  let shiftY = 0;
  let shades = [];
  // A lit dot: where it is, where it belongs, and how bright each is.
  let dots = [];

  function show(next) {
    const lit = sample(next, columns, rows);
    const now = performance.now();
    blinking = lit.some((dot) => dot.cursor);
    // Neighbours stay neighbours: both pictures are walked in the same order.
    const order = (a, b) => (a.x + a.y * .35) - (b.x + b.y * .35);
    const old = dots.filter((dot) => dot.goal > 0).sort((a, b) => order({ x: a.hx, y: a.hy }, { x: b.hx, y: b.hy }));
    const fresh = [...lit].sort(order);
    const made = fresh.map((dot, index) => {
      const from = old.length ? old[Math.floor((index * old.length) / fresh.length)] : null;
      return {
        x: from ? from.x : dot.x, y: from ? from.y : dot.y, vx: 0, vy: 0, hx: dot.x, hy: dot.y,
        ink: from ? from.ink : 0, goal: dot.ink, cursor: dot.cursor,
        wait: from ? now + ((dot.x + dot.y) / (columns + rows)) * 260 : now + 150 + dot.along * 900,
      };
    });
    dots = made;
    changed = now;
    if (reduce) for (const dot of dots) Object.assign(dot, { x: dot.hx, y: dot.hy, ink: dot.goal });
    wake();
  }

  function resize() {
    const box = canvas.getBoundingClientRect();
    if (!box.width) return;
    ratio = Math.min(2, devicePixelRatio || 1);
    width = box.width;
    height = box.height;
    canvas.width = Math.round(width * ratio);
    canvas.height = Math.round(height * ratio);
    if (!place) return;
    const stand = place(width, height);
    across = Math.ceil(width / stand.pitch);
    down = Math.ceil(height / stand.pitch);
    shiftX = stand.x;
    shiftY = stand.y;
    shades = Array.from({ length: across * down }, (_, i) => shade((i % across) / across, Math.floor(i / across) / down));
  }

  function draw(now) {
    const passed = Math.min(.04, (now - last) / 1000 || .016);
    last = now;
    const time = (now - started) / 1000;
    const pitch = place ? width / across : Math.min(width / columns, height / rows);
    const left = place ? 0 : (width - pitch * columns) / 2;
    const top = place ? 0 : (height - pitch * rows) / 2;
    pointer.x += (pointer.tx - pointer.x) * .2;
    pointer.y += (pointer.ty - pointer.y) * .2;
    const reach = Math.max(pitch * 7, 60);
    while (waves.length && now - waves[0].t > 1500) waves.shift();
    const style = getComputedStyle(canvas);
    const accent = style.getPropertyValue('--dot-on').trim() || '#ff6b2c';
    const base = style.getPropertyValue('--dot-off').trim() || (dark.matches ? '#ecebe6' : '#141413');
    context.setTransform(ratio, 0, 0, ratio, 0, 0);
    context.clearRect(0, 0, width, height);
    const part = (cx, cy) => {
      const dx = cx - pointer.x;
      const dy = cy - pointer.y;
      const distance = Math.hypot(dx, dy);
      let near = distance < reach ? (1 - distance / reach) ** 2 : 0;
      for (const wave of waves) {
        const wx = cx - wave.x;
        const wy = cy - wave.y;
        const far = Math.hypot(wx, wy);
        const age = (now - wave.t) / 1500;
        const front = Math.abs(far - (1 - (1 - age) ** 2) * 760);
        if (front > 70 || far < .01) continue;
        const push = (1 - front / 70) ** 2 * (1 - age);
        cx += (wx / far) * push * pitch * .8;
        cy += (wy / far) * push * pitch * .8;
        near = Math.max(near, push * .8);
      }
      return near && distance > .01 && distance < reach ? [cx + (dx / distance) * near * pitch * 1.1, cy + (dy / distance) * near * pitch * 1.1, near] : [cx, cy, near];
    };
    if (faint) {
      for (let y = 0; y < down; y++) {
        for (let x = 0; x < across; x++) {
          const seen = place ? shades[y * across + x] : 1;
          const [cx, cy, near] = part(left + (x + .5) * pitch, top + (y + .5) * pitch);
          const drift = reduce ? 0 : Math.sin(time * 1.1 + x * .42 + y * .27) * .03;
          context.globalAlpha = Math.min(.9, (.16 + drift + near * .6) * faint * seen);
          if (context.globalAlpha < .012) continue;
          context.fillStyle = near > .05 ? accent : base;
          const r = pitch * (.07 + near * .12);
          context.fillRect(cx - r, cy - r, r * 2, r * 2);
        }
      }
    }
    let moving = false;
    const blink = reduce || !blinking || now - changed < 1500 ? 1 : Math.floor((now - changed - 1500) / 556) % 2 ? .1 : 1;
    context.fillStyle = accent;
    for (const dot of dots) {
      if (now >= dot.wait) {
        // A spring, a little under its critical damping, so the dots arrive with some life.
        dot.vx += ((dot.hx - dot.x) * 150 - dot.vx * 19) * passed;
        dot.vy += ((dot.hy - dot.y) * 150 - dot.vy * 19) * passed;
        dot.x += dot.vx * passed;
        dot.y += dot.vy * passed;
        dot.ink += (dot.goal - dot.ink) * (1 - Math.exp(-passed * 11));
      }
      if (now < dot.wait || Math.abs(dot.hx - dot.x) + Math.abs(dot.hy - dot.y) > .02 || Math.abs(dot.goal - dot.ink) > .02) moving = true;
      const [cx, cy, near] = part(left + (dot.x + shiftX + .5) * pitch, top + (dot.y + shiftY + .5) * pitch);
      const drift = reduce ? 0 : Math.sin(time * 1.1 + dot.hx * .42 + dot.hy * .27) * .1;
      const lit = dot.ink * (dot.cursor ? blink : 1);
      if (lit < .03) continue;
      context.globalAlpha = Math.min(1, lit * (.92 + drift) + near * .2);
      const r = pitch * (.21 + .16 * lit + near * .07);
      context.fillRect(cx - r, cy - r, r * 2, r * 2);
    }
    context.globalAlpha = 1;
    return moving;
  }

  let quiet = 0;
  function frame(now) {
    running = false;
    if (!visible || !width) return;
    const moving = draw(now) || waves.length || Math.abs(pointer.tx - pointer.x) + Math.abs(pointer.ty - pointer.y) > .5;
    if (moving || pointer.tx > -1e3) quiet = now;
    if (now - quiet < 6000) go();
    // At rest only the cursor still blinks.
    else if (blinking && !reduce) timer = setTimeout(go, 278);
  }
  function go() {
    clearTimeout(timer);
    if (running || !visible) return;
    running = true;
    requestAnimationFrame(frame);
  }
  function wake() {
    quiet = performance.now();
    if (reduce) { if (width) draw(performance.now()); } else go();
  }

  const follow = (event) => {
    const box = canvas.getBoundingClientRect();
    pointer.tx = event.clientX - box.left;
    pointer.ty = event.clientY - box.top;
    if (pointer.x < -1e3) { pointer.x = pointer.tx; pointer.y = pointer.ty; }
    wake();
  };
  if (!reduce) {
    listen.addEventListener('pointermove', follow, { passive: true });
    listen.addEventListener('pointerdown', follow, { passive: true });
    for (const name of ['pointerleave', 'pointercancel']) {
      listen.addEventListener(name, () => { pointer.tx = pointer.ty = pointer.x = pointer.y = -1e4; wake(); });
    }
  }
  new ResizeObserver(() => { resize(); wake(); }).observe(canvas);
  dark.addEventListener('change', wake);
  new IntersectionObserver(([entry]) => {
    const first = !visible && entry.isIntersecting && !dots.length;
    visible = entry.isIntersecting;
    if (first) { resize(); started = performance.now(); show(picture); }
    if (visible) wake();
  }).observe(canvas);

  return {
    show,
    ripple(x, y) {
      if (reduce) return;
      const box = canvas.getBoundingClientRect();
      waves.push({ x: x - box.left, y: y - box.top, t: performance.now() });
      if (waves.length > 4) waves.shift();
      wake();
    },
  };
}
