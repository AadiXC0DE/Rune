// What moves on the landing page: the dots, the race, and the demo. The page
// is complete without it.

import { field, MARK } from './dots.js';

const reduce = matchMedia('(prefers-reduced-motion: reduce)').matches;
const $ = (selector, root = document) => root.querySelector(selector);
const $$ = (selector, root = document) => [...root.querySelectorAll(selector)];

/** Calls back once, when an element is well in view. */
function seen(element, callback, share = .25) {
  const watch = new IntersectionObserver(([entry]) => {
    if (!entry.isIntersecting) return;
    watch.disconnect();
    callback();
  }, { threshold: share });
  watch.observe(element);
}

// ---------- the pictures ----------

const SHAPES = {
  undo: { path: 'M13 5L5 13L13 21M5 13H20C29 13 29 26.5 20 26.5H12', wide: 3.2 },
  ask: { path: 'M9.5 11.5C9.5 2.5 23 3.5 22.5 11.5C22 16.5 16 15.5 16 21.5M16 25V29', wide: 3.4 },
  box: { path: 'M4.5 5H27.5V27H4.5ZM10.5 11L15.5 16L10.5 21M17.5 21.5H22.5', wide: 2.7 },
  lines: { path: 'M5 6.5H27M5 13H27M5 19.5H20M5 26H12M15 26H18', wide: 3 },
  check: { path: 'M4.5 17L13 25.5L27.5 7', wide: 3.8 },
  plug: { path: 'M4 7H11L18 16H28M4 25H11L18 16M4 16H28', wide: 2.9 },
};

// The hero is one field from edge to edge, with the mark standing in it where
// the page leaves room for it.
const hero = $('.hero');
const room = $('.mark');
const dots = field($('#mark'), {
  picture: MARK,
  listen: hero,
  place() {
    const all = hero.getBoundingClientRect();
    const box = room.getBoundingClientRect();
    const pitch = all.width / Math.round(all.width / (box.width / 37));
    return { pitch, x: Math.round((box.left - all.left) / pitch), y: Math.round((box.top - all.top) / pitch) };
  },
  // Quiet behind the words, and gone before the next section.
  shade: (x, y) => (innerWidth < 800 ? .55 : Math.min(1, .22 + Math.max(0, x - .42) * 3)) * Math.min(1, (1 - y) * 4) * Math.min(1, .25 + y * 6),
});
hero.addEventListener('pointerdown', (event) => {
  if (!event.target.closest('a, button, code, p, h1')) dots?.ripple(event.clientX, event.clientY);
});
for (const button of $$('.hero .copy')) {
  button.addEventListener('click', () => {
    const box = button.getBoundingClientRect();
    dots?.ripple(box.left + box.width / 2, box.top + box.height / 2);
  });
}

const items = $$('.does li');
const show = field($('#show'), { picture: SHAPES[items[0].dataset.shape] });
let current = items[0].dataset.shape;
// The feature nearest to the middle of the window is the one that is drawn.
{
  const watch = new IntersectionObserver((entries) => {
    for (const { isIntersecting, target } of entries) {
      if (!isIntersecting || target.dataset.shape === current) continue;
      current = target.dataset.shape;
      show?.show(SHAPES[current]);
    }
  }, { rootMargin: '-48% 0px -48% 0px' });
  items.forEach((item) => watch.observe(item));
}
// On a phone there is no room beside the text, so each feature has its own.
if (matchMedia('(max-width: 50rem)').matches) {
  for (const item of items) {
    const box = document.createElement('div');
    box.className = 'small-show';
    box.setAttribute('aria-hidden', 'true');
    const canvas = document.createElement('canvas');
    box.append(canvas);
    item.prepend(box);
    field(canvas, { columns: 25, rows: 25, picture: SHAPES[item.dataset.shape], faint: .8 });
  }
}

const word = $('#word');
if (word) {
  document.fonts.load('700 20px Geologica').catch(() => {}).then(() => {
    field(word, { columns: 128, rows: 34, picture: { word: 'rune', font: 'Geologica', weight: 700, size: 1.5, at: .42, spacing: '-4px' }, faint: .8 });
  });
}

// ---------- one dot, one megabyte; one dot, one run ----------

for (const grid of $$('.grid')) {
  const count = Number(grid.dataset.dots) || grid.dataset.runs?.length || 0;
  const made = document.createDocumentFragment();
  for (let i = 0; i < count; i++) {
    const dot = document.createElement('i');
    dot.style.setProperty('--i', i);
    if (grid.dataset.runs?.[i] === '0') dot.className = 'lost';
    made.append(dot);
  }
  grid.append(made);
}
if (!reduce) {
  for (const part of $$('[data-play]')) {
    part.classList.add('wait');
    seen(part, () => part.classList.remove('wait'), .15);
  }
}

// ---------- the race, at the speed it really has ----------

const race = $('[data-race]');
const again = $('[data-again]');
if (race && !reduce) {
  const lanes = $$('[data-ms]', race).map((lane) => ({
    bar: $('.bar i', lane), value: $('dd', lane), text: $('dd', lane).textContent, ms: Number(lane.dataset.ms),
    full: parseFloat(getComputedStyle($('.bar i', lane)).getPropertyValue('--w')),
  }));
  let round = 0;
  const run = () => {
    const mine = ++round;
    const begun = performance.now();
    const step = (now) => {
      if (mine !== round) return;
      let left = 0;
      for (const lane of lanes) {
        const share = Math.min(1, Math.max(0, now - begun) / lane.ms);
        lane.bar.style.setProperty('--w', `${lane.full * share}%`);
        lane.value.textContent = share < 1 ? `${Math.round(lane.ms * share)} ms` : lane.text;
        if (share < 1) left++;
      }
      if (left) requestAnimationFrame(step);
    };
    requestAnimationFrame(step);
  };
  again.hidden = false;
  again.addEventListener('click', run);
  seen(race, run, .6);
}

// ---------- models ----------

const names = $$('[data-connect]');
const command = $('#cmd-connect');
let writing = 0;
function choose(button) {
  for (const other of names) other.setAttribute('aria-pressed', String(other === button));
  const name = button.dataset.connect;
  clearInterval(writing);
  if (reduce) { command.textContent = `rune connect ${name}`; return; }
  let shown = 0;
  writing = setInterval(() => {
    command.textContent = `rune connect ${name.slice(0, ++shown)}`;
    if (shown >= name.length) clearInterval(writing);
  }, 28);
}
for (const button of names) button.addEventListener('click', () => choose(button));

// ---------- the demo ----------

// It loads as its section comes near, so a reader who never scrolls there
// downloads none of it, and plays once it is mostly in view.
const term = $('#term');
const near = new IntersectionObserver(async ([entry]) => {
  if (!entry.isIntersecting) return;
  near.disconnect();
  const { mount } = await import('./demo/demo.js');
  const demo = await mount(term);
  seen(term, () => demo.autoplay(), .5);
}, { rootMargin: '400px 0px' });
near.observe(term);

// What this page cost to load, measured rather than claimed.
addEventListener('load', () => setTimeout(() => {
  const bytes = [...performance.getEntriesByType('navigation'), ...performance.getEntriesByType('resource')]
    .filter((entry) => !/\.wasm$|\/demo\//.test(entry.name))
    .reduce((sum, entry) => sum + (entry.encodedBodySize || 0), 0);
  if (bytes) $('[data-weight]').textContent = `This page is ${Math.round(bytes / 1024)} KB.`;
}, 0));
