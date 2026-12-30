// The page of a tole window: puts the elements the program sends where it
// says, and tells it what the pointer and the keyboard do. The program
// (tole/src/web) lays everything out; nothing is decided here.
'use strict';

const view = document.getElementById('window');
const keys = document.getElementById('keys');
const lost = document.getElementById('lost');
const pen = document.createElement('canvas').getContext('2d');
const mac = /Mac|iPhone|iPad/.test(navigator.platform);

let nodes = new Map();
let socket = null;
let told = new Set();
let work = Promise.resolve();
let wait = 500;

const say = (what) => {
  if (socket && socket.readyState === WebSocket.OPEN) socket.send(what);
};

// Text. An element's place is its baseline's start. Where a browser puts
// the baseline depends on the font's own numbers and on rounding, so it is
// measured, once for each font and size.
const baselines = new Map();
const baseline = (face, size, weight) => {
  const name = face + ' ' + size + ' ' + weight;
  let at = baselines.get(name);
  if (at === undefined) {
    const probe = document.createElement('div');
    probe.className = 'probe';
    probe.style.font = `${weight} ${size} f${face}, sans-serif`;
    probe.append('x', document.createElement('i'));
    document.body.append(probe);
    at = probe.lastChild.getBoundingClientRect().bottom - probe.getBoundingClientRect().top;
    probe.remove();
    baselines.set(name, at);
  }
  return at;
};

const words = (el, pieces) => {
  const { fontSize: size, fontWeight: weight } = el.style;
  while (el.childNodes.length > pieces.length) el.lastChild.remove();
  pieces.forEach(([text, x, width, face], i) => {
    const span = el.childNodes[i] || el.appendChild(document.createElement('span'));
    if (span.textContent !== text) span.textContent = text;
    pen.font = `${weight} ${size} f${face}, sans-serif`;
    pen.textRendering = 'geometricPrecision';
    const off = width - pen.measureText(text).width;
    const style = span.style;
    style.fontFamily = `f${face}, sans-serif`;
    style.transform = `translate(${x}px, ${-baseline(face, size, weight)}px)`;
    // Held to the width the program laid it out with.
    style.letterSpacing = Math.abs(off) > 0.25 ? off / [...text].length + 'px' : '';
  });
};

const place = (el, x, y) => {
  // Text's place is held to the screen's pixels, others' to the page's.
  if (el.className === 't') {
    el.style.transform = `translate(${x}px, ${y}px)`;
    return;
  }
  el.style.left = x + 'px';
  el.style.top = y + 'px';
};

const fill = (el, css, x, y, data) => {
  el.style.cssText = css;
  place(el, x, y);
  if (Array.isArray(data)) words(el, data);
  // An SVG's drawing: numbers and colours the program wrote, no text.
  else if (typeof data === 'string') el.innerHTML = data;
  else if (data) {
    const source = 'img/' + data.i;
    if (el.getAttribute('src') !== source) el.src = source;
  }
};

const make = (kind) => {
  if (kind === 'd') return document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  const el = document.createElement(kind === 'i' ? 'img' : 'div');
  if (kind === 't') el.className = 't';
  if (kind === 'i') el.alt = '';
  return el;
};

const forget = (el) => {
  if (el.tole) nodes.delete(el.tole);
  for (const child of el.children) forget(child);
};

const step = {
  '+': (id, parent, before, kind, css, x, y, data) => {
    const el = make(kind);
    el.tole = id;
    nodes.set(id, el);
    fill(el, css, x, y, data);
    (nodes.get(parent) || view).insertBefore(el, nodes.get(before) || null);
  },
  '=': (id, css, x, y, data) => fill(nodes.get(id), css, x, y, data),
  '@': (id, x, y) => place(nodes.get(id), x, y),
  '<': (id, before) => {
    const el = nodes.get(id);
    el.parentNode.insertBefore(el, nodes.get(before) || null);
  },
  '-': (id) => {
    const el = nodes.get(id);
    forget(el);
    el.remove();
  },
};

const faces = (list) => Promise.all(list.map(async ([index, file, name, weight]) => {
  if (told.has(index)) return;
  told.add(index);
  const local = `local(${JSON.stringify(name)})`;
  const face = new FontFace('f' + index, file ? `url(font/${file})` : local, { weight });
  document.fonts.add(face);
  // One that cannot be had leaves the browser's own in its place.
  await face.load().catch(() => {});
}));

const show = async (said) => {
  if (said.copy !== undefined) return copy(said.copy);
  if (said.file !== undefined) return ask(said);
  if (said.save !== undefined) return fetched(said);
  if (said.f.length) await faces(said.f);
  if (said.b) document.documentElement.style.background = view.style.background = said.b;
  document.title = said.t;
  view.style.cursor = said.c;
  view.style.width = said.s[0] + 'px';
  view.style.height = said.s[1] + 'px';
  keys.inputMode = said.e ? 'text' : 'none';
  for (const [what, ...rest] of said.o) step[what](...rest);
  requestAnimationFrame(() => say('a'));
};

const open = () => {
  const at = new URL('ws', location.href);
  at.protocol = at.protocol === 'https:' ? 'wss:' : 'ws:';
  at.search = at.hash = '';
  const mine = new WebSocket(at);
  socket = mine;
  mine.onopen = () => {
    wait = 500;
    lost.hidden = true;
    nodes = new Map();
    view.replaceChildren();
    ask({ file: 0 });
    resize();
    if (document.hasFocus()) say('f 1');
  };
  mine.onmessage = ({ data }) => {
    work = work.then(() => (mine === socket ? show(JSON.parse(data)) : null)).catch((error) => {
      // A page that lost its place starts again.
      console.error(error);
      mine.close();
    });
  };
  mine.onclose = () => {
    lost.hidden = false;
    setTimeout(open, wait);
    wait = Math.min(wait * 2, 8000);
  };
};

const resize = () => say(`s ${innerWidth} ${innerHeight}`);
addEventListener('resize', resize);

// The pointer.
const mask = (e) => (e.shiftKey ? 1 : 0) | (e.ctrlKey || (mac && e.metaKey) ? 4 : 0)
  | (e.altKey ? 8 : 0) | (!mac && e.metaKey ? 64 : 0);
const move = (e) => say(`m ${e.clientX} ${e.clientY} ${mask(e)}`);

// A finger that moves scrolls; one that does not is a click.
let finger = null;

view.addEventListener('pointerdown', (e) => {
  e.preventDefault();
  keys.focus({ preventScroll: true });
  if (e.pointerType === 'touch') {
    finger = { id: e.pointerId, x: e.clientX, y: e.clientY, moved: false };
    move(e);
    return;
  }
  view.setPointerCapture(e.pointerId);
  move(e);
  say(`d ${e.button} ${mask(e)}`);
});
let moving = null;
view.addEventListener('pointermove', (e) => {
  if (e.pointerType === 'touch') {
    if (!finger || finger.id !== e.pointerId) return;
    const [dx, dy] = [finger.x - e.clientX, finger.y - e.clientY];
    if (!finger.moved && Math.hypot(dx, dy) < 8) return;
    Object.assign(finger, { moved: true, x: e.clientX, y: e.clientY });
    say(`w ${dx / 3} ${dy / 3} 0`);
    return;
  }
  // One place a frame is enough.
  if (!moving) requestAnimationFrame(() => { if (moving) move(moving); moving = null; });
  moving = e;
});
const settle = () => { if (moving) { move(moving); moving = null; } };
view.addEventListener('pointerup', (e) => {
  if (e.pointerType === 'touch') {
    if (finger && !finger.moved) {
      move(e);
      say('d 0 0');
      say('u 0 0');
    }
    finger = null;
    say('l');
    return;
  }
  settle();
  say(`u ${e.button} ${mask(e)}`);
});
view.addEventListener('pointercancel', () => { finger = null; });
view.addEventListener('pointerleave', (e) => {
  if (e.pointerType !== 'touch') { moving = null; say('l'); }
});
view.addEventListener('wheel', (e) => {
  e.preventDefault();
  if (e.ctrlKey) return;
  settle();
  // tole scrolls three pixels for each of the wheel's units.
  const unit = [1, 16, innerHeight][e.deltaMode] / 3;
  say(`w ${e.deltaX * unit} ${e.deltaY * unit} ${mask(e)}`);
}, { passive: false });
view.addEventListener('contextmenu', (e) => e.preventDefault());

// The keyboard. Keys go to the program but for the browser's own; what an
// input method writes comes as text once it is done.
const blank = ' ';
const reset = () => { keys.value = blank; keys.setSelectionRange(1, 1); };
const typed = (text) => {
  for (const one of text) {
    say(`k 1 0 0\t${one}\t${one}`);
    say(`k 0 0 0\t${one}\t`);
  }
};
const browsers = (e) => {
  const chord = e.ctrlKey || e.metaKey;
  return ['F5', 'F11', 'F12'].includes(e.key)
    || (chord && /^[rtwnl+\-0=]$/i.test(e.key))
    || (chord && e.shiftKey && /^[ijc]$/i.test(e.key))
    || (chord && e.key === 'Tab');
};
const pastes = (e) => (e.ctrlKey || e.metaKey) && !e.altKey && e.key.toLowerCase() === 'v';

keys.addEventListener('keydown', (e) => {
  if (e.isComposing || e.keyCode === 229 || e.key === 'Dead' || browsers(e) || pastes(e)) return;
  e.preventDefault();
  const held = mask(e);
  const plain = [...e.key].length === 1 && (!(held & 76) || e.getModifierState('AltGraph'));
  say(`k 1 ${e.repeat ? 1 : 0} ${held}\t${e.key}\t${plain ? e.key : ''}`);
});
keys.addEventListener('keyup', (e) => {
  if (e.isComposing || e.key === 'Dead' || browsers(e) || pastes(e)) return;
  say(`k 0 0 ${mask(e)}\t${e.key}\t`);
});
keys.addEventListener('input', (e) => {
  if (e.isComposing) return;
  if (keys.value === '') press('Backspace');
  else typed(keys.value.replace(blank, ''));
  reset();
});
const press = (key) => { say(`k 1 0 0\t${key}\t`); say(`k 0 0 0\t${key}\t`); };
keys.addEventListener('compositionend', () => {
  typed(keys.value.replace(blank, ''));
  reset();
});
keys.addEventListener('paste', (e) => {
  e.preventDefault();
  const text = e.clipboardData.getData('text/plain');
  if (text) say('p\t' + text);
});
const copy = async (text) => {
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    // Without TLS there is no clipboard for a page but the old way.
    keys.value = text;
    keys.select();
    document.execCommand('copy');
    reset();
  }
};
addEventListener('focus', () => { keys.focus({ preventScroll: true }); say('f 1'); });
addEventListener('blur', () => say('f 0'));

// Files. The program asks for one of the viewer's, whose own chooser is
// the browser's; what is chosen is sent.
const card = document.getElementById('file');
const why = document.getElementById('why');
const pick = document.getElementById('pick');
let asked = null;

const ask = ({ file, title, accept }) => {
  if (!file) {
    asked = null;
    card.close();
    return;
  }
  const input = document.createElement('input');
  input.type = 'file';
  input.accept = accept;
  asked = { number: file, input };
  const mine = asked;
  input.addEventListener('cancel', () => { if (asked === mine && !why.textContent) none(); });
  input.addEventListener('change', () => { if (input.files[0]) send(mine, input.files[0]); });
  document.getElementById('asked').textContent = title;
  why.textContent = '';
  pick.disabled = false;
  if (!card.open) card.showModal();
  pick.focus();
  // At once where the browser allows it, which it does for a moment after
  // a click; else the button is the click.
  if (navigator.userActivation && navigator.userActivation.isActive) input.click();
};
const none = () => {
  if (asked) say('c ' + asked.number);
  asked = null;
  card.close();
};
const send = async (mine, file) => {
  why.textContent = `Sending ${file.name}…`;
  pick.disabled = true;
  let answer = 'The program is not answering.';
  try {
    const to = `file?n=${mine.number}&name=${encodeURIComponent(file.name)}`;
    const got = await fetch(to, { method: 'POST', body: file });
    answer = got.ok ? '' : await got.text() || got.statusText;
  } catch { /* As it says. */ }
  if (asked !== mine) return;
  if (!answer) {
    asked = null;
    card.close();
    return;
  }
  why.textContent = answer;
  pick.disabled = false;
  mine.input.value = '';
};
pick.addEventListener('click', () => { if (asked) asked.input.click(); });
document.getElementById('none').addEventListener('click', none);
card.addEventListener('cancel', (e) => { e.preventDefault(); none(); });
card.addEventListener('close', () => keys.focus({ preventScroll: true }));

const fetched = ({ save, name }) => {
  const link = document.createElement('a');
  link.href = 'saved/' + save;
  link.download = name;
  link.click();
};

reset();
keys.focus({ preventScroll: true });
open();
