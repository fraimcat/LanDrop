const $ = (id) => document.getElementById(id);
const post = (body) => ({ method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) });

const version = new URL(document.currentScript.src).search; // ?v=…, меняется вместе с файлами страницы
const tab = String(Math.random()).slice(2);
const myFiles = new Map(); // id передачи -> File или Blob папки, пока получатель не принял
const sentItems = new Map(); // id передачи -> File или папка, чтобы отправить ещё раз
const queue = new Set(); // принятые файлы, которые ждут окончания текущих загрузок
const rows = new Map(); // id передачи -> элемент списка
let state = { devices: [], transfers: [] };
const selected = new Set(); // id устройств
let auto; // id устройства, выбранного само, а не человеком
let present = []; // id устройств, которые были в сети в прошлый раз
let uploading = 0;
const starting = new Map(); // id передачи -> когда начали загрузку
const frames = new Map(); // id передачи -> фрейм её загрузки

async function api(path, options) {
  let res;
  try {
    res = await fetch(path, options);
  } catch {
    throw new Error('Нет связи с компьютером');
  }
  if (res.status === 204) return null;
  const body = await res.json();
  if (!res.ok) throw new Error(body.error);
  return body;
}

const showError = (err) => { $('error').textContent = err?.message ?? ''; };

// --- Вход и связь ---

const { userAgent } = navigator;
const deviceName = () => localStorage.getItem('name') ||
  [['iPhone', 'iPhone'], ['iPad', 'iPad'], ['Android', 'Android'], ['Mac', 'Mac'], ['Windows', 'Windows'], ['Linux', 'Linux']]
    .find(([mark]) => userAgent.includes(mark))?.[1] || 'Устройство';

let source;
let lastMessage = 0;
let reconnectTimer;

// Пока LanDrop не отвечает, iPhone присоединяет новые попытки к зависшей и заново адрес не ищет. Поэтому попытки короткие,
// строго по одной и с перерывом. Изредка попытка длиннее: вдруг сеть просто медленная.
const BREAK = 200;
let tries = 0;
const patience = () => { tries += 1; return tries % 20 === 10 ? 5000 : 1000; };
let limit; // сколько ждать следующего сообщения

function lost(wait) {
  source.close();
  source = null;
  drain();
  $('offline').hidden = false;
  clearTimeout(reconnectTimer);
  reconnectTimer = setTimeout(connect, wait);
}

function connect() {
  clearTimeout(reconnectTimer);
  source?.close();
  lastMessage = Date.now();
  limit = patience();
  source = new EventSource(`/api/events?tab=${tab}`);
  source.onmessage = (event) => {
    lastMessage = Date.now();
    limit = 25_000;
    $('offline').hidden = true;
    $('off').hidden = true;
    $('login').hidden = true;
    $('app').hidden = false;
    $('pin').value = ''; // не раньше: пустое поле перед входом выглядело бы как отказ
    drain();
    state = JSON.parse(event.data);
    update();
  };
  source.addEventListener('login', () => {
    source.close();
    source = null;
    $('offline').hidden = true;
    $('off').hidden = true;
    $('app').hidden = true;
    $('login').hidden = false;
    showPin();
    drain();
    redraw(); // пока экран был скрыт, узор PIN-кода не рисовался и застыл на полпути
  });
  source.onerror = () => lost($('offline').hidden ? BREAK : 500);
}

// Сервер пишет хотя бы раз в 10 секунд. Тишина значит, что связь пропала без ошибки (сон, смена Wi-Fi).
setInterval(() => {
  if (source && Date.now() - lastMessage > limit) lost(BREAK);
}, 200);

async function login(credentials) {
  $('login-error').textContent = '';
  try {
    await api('/api/login', post({ ...credentials, name: deviceName() }));
    if (credentials.pin && animation.checked) await flood();
  } catch (err) {
    $('login-error').textContent = err.message;
    $('pin').value = '';
    showPin();
  }
  connect();
}

// Вход запоминается за адресом страницы, а адрес с цифрами роутер может сменить. Поэтому новое устройство
// переходит на постоянный, если он у него открывается: старые Android и гостевые сети таких имён не понимают.
async function stableAddress() {
  const { url } = await api('/api/address').catch(() => ({}));
  if (!url || url === location.origin || location.hostname === 'localhost') return null;
  return new Promise((resolve) => {
    const image = new Image();
    image.onload = () => resolve(url);
    image.onerror = () => resolve(null);
    setTimeout(() => resolve(null), 2500);
    image.src = `${url}/icon.png`;
  });
}

async function enter() {
  const url = await stableAddress();
  if (url) { location.replace(`${url}/${location.hash}`); return; }
  const token = location.hash.match(/^#t=(.+)/)?.[1];
  if (!token) return connect();
  history.replaceState(null, '', '/');
  login({ token });
}

let entering = false; // Enter сразу после последней цифры отправил бы PIN-код второй раз
async function enterPin() {
  const pin = $('pin').value;
  if (entering || !/^[0-9]{6}$/.test(pin)) return;
  entering = true;
  await login({ pin });
  entering = false;
}
$('login-form').addEventListener('submit', (event) => {
  event.preventDefault();
  enterPin();
});
addEventListener('hashchange', enter);

$('name').addEventListener('change', () => {
  const name = $('name').value.trim();
  if (!name) { $('name').value = state.me.name; return; }
  localStorage.setItem('name', name);
  api('/api/name', post({ name })).then(() => showError(), showError);
});
$('name').addEventListener('keydown', (event) => { if (event.key === 'Enter') $('name').blur(); });

// --- Отправка ---

// Файлы папки идут одним телом подряд. Blob их не читает, только ссылается.
const asOffer = (item) => (item.files
  ? { offer: { name: item.name, files: item.files.map(({ path, file }) => ({ name: path, size: file.size })) }, body: new Blob(item.files.map(({ file }) => file)) }
  : { offer: { name: item.name, size: item.size }, body: item });

// Кому отправлять: выбранные, которые сейчас в сети.
function recipients() {
  const to = state.devices.map((d) => d.id).filter((id) => selected.has(id));
  if (!to.length) throw new Error('Сначала выберите устройство');
  return to;
}

// items: File или папка { name, files: [{ path, file }] }
// to: кому, если не выбранным. Возвращает, всё ли предложено.
async function sendFiles(items, to) {
  showError();
  if (!items.length) return false;
  const sent = items.map(() => []); // для каждого файла — номера его передач
  try {
    const offers = items.map(asOffer);
    for (const device of to ?? recipients()) {
      const { ids } = await api('/api/transfers', post({ to: device, tab, files: offers.map(({ offer }) => offer) }));
      ids.forEach((id, i) => { myFiles.set(id, offers[i].body); sentItems.set(id, items[i]); sent[i].push(id); });
      startUploads(); // получатель мог принять раньше, чем пришёл этот ответ
    }
  } catch (err) {
    showError(err);
  }
  previews = previews.then(() => sendPreviews(items, sent));
  return sent.every((ids) => ids.length);
}

// Тот же файл тому же устройству новой передачей, прежняя уходит из списка.
async function sendAgain(id) {
  const old = state.transfers.find((t) => t.id === id);
  if (await sendFiles([sentItems.get(id)], [old.peer_id])) await hide(id);
}

let previews = Promise.resolve(); // по одной: большое фото занимает много памяти
async function sendPreviews(items, sent) {
  for (const [i, file] of items.entries()) {
    if (!file.type?.startsWith('image/') || !sent[i].length) continue;
    try {
      const photo = await createImageBitmap(file, { resizeHeight: 256, resizeQuality: 'medium' });
      const canvas = document.createElement('canvas');
      canvas.width = canvas.height = 128;
      const side = Math.min(photo.width, photo.height);
      canvas.getContext('2d').drawImage(photo, (photo.width - side) / 2, (photo.height - side) / 2, side, side, 0, 0, 128, 128);
      photo.close();
      const png = await new Promise((resolve) => { canvas.toBlob(resolve); });
      for (const id of sent[i]) await api(`/api/transfers/${id}/preview`, { method: 'PUT', body: png });
    } catch { /* без миниатюры останется узор */ }
  }
}

// Браузер держит до 6 соединений с сервером: одно для событий, одно для остальных запросов.
const UPLOADS = 4;

function startUploads() {
  for (const t of state.transfers) {
    const file = myFiles.get(t.id);
    if (!file || t.status === 'offered' || (t.status === 'waiting' && uploading >= UPLOADS)) continue;
    myFiles.delete(t.id);
    if (t.status !== 'waiting') continue;
    uploading += 1;
    api(`/api/transfers/${t.id}/upload`, { method: 'PUT', body: file })
      .catch(() => cancel(t.id, { unreadable: true })) // уже завершённую передачу сервер не изменит
      .finally(() => { uploading -= 1; startUploads(); });
  }
}

const cancel = (id, body = {}) => api(`/api/transfers/${id}/cancel`, post(body)).catch(showError);

$('pick').addEventListener('click', () => $('files').click());
$('files').addEventListener('change', () => {
  const files = [...$('files').files];
  $('files').value = '';
  sendFiles(files);
});

$('pick-folder').hidden = !('webkitdirectory' in HTMLInputElement.prototype);
$('pick-folder').addEventListener('click', () => $('folder').click());
$('folder').addEventListener('change', () => {
  const files = [...$('folder').files].map((file) => ({ path: file.webkitRelativePath, file }));
  $('folder').value = '';
  if (!files.length) return showError(new Error('В папке нет файлов'));
  const [name] = files[0].path.split('/');
  sendFiles([{ name, files: files.map(({ path, file }) => ({ path: path.slice(name.length + 1), file })) }]);
});

async function sendText(text) {
  showError();
  try {
    for (const to of recipients()) await api('/api/text', post({ to, text }));
    return true;
  } catch (err) {
    showError(err);
    return false;
  }
}

$('text-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  if (!await sendText($('text').value)) return;
  $('text').value = '';
  growText();
});

function growText() {
  const text = $('text');
  text.style.height = 'auto';
  text.style.height = `${text.scrollHeight}px`;
  $('send-text').disabled = $('pick').disabled || !text.value.trim();
}
$('text').addEventListener('input', growText);
// Enter отправляет, Shift + Enter переносит строку. На телефоне Shift + Enter не нажать, там Enter переносит.
$('text').addEventListener('keydown', (event) => {
  if (event.key !== 'Enter' || event.shiftKey || event.isComposing || matchMedia('(pointer: coarse)').matches) return;
  event.preventDefault();
  if (!event.repeat && !$('send-text').disabled) $('text-form').requestSubmit();
});

// Все файлы папки, которую перетащили: [{ path, file }].
async function readFolder(folder, prefix = '') {
  const found = [];
  const reader = folder.createReader();
  for (;;) {
    const entries = await new Promise((resolve, reject) => { reader.readEntries(resolve, reject); }); // отдаёт по частям
    if (!entries.length) return found;
    for (const entry of entries) {
      if (entry.isDirectory) found.push(...await readFolder(entry, `${prefix}${entry.name}/`));
      else found.push({ path: prefix + entry.name, file: await new Promise((resolve, reject) => { entry.file(resolve, reject); }) });
    }
  }
}

const hasFiles = (event) => event.dataTransfer?.types.includes('Files');
addEventListener('dragover', (event) => {
  if (!hasFiles(event)) return;
  event.preventDefault();
  document.body.classList.add('dragging');
});
addEventListener('dragleave', (event) => { if (!event.relatedTarget) document.body.classList.remove('dragging'); });
addEventListener('drop', (event) => {
  if (!hasFiles(event)) return;
  event.preventDefault();
  document.body.classList.remove('dragging');
  sendItems(event.dataTransfer);
});

// data: то, что перетащили или вставили.
async function sendItems(data) {
  // Всё нужно взять сразу: после первого ожидания браузер это очищает.
  const dropped = [...data.items].filter((item) => item.kind === 'file')
    .map((item) => ({ entry: item.webkitGetAsEntry(), file: item.getAsFile() }));
  try {
    const items = await Promise.all(dropped.map(async ({ entry, file }) => (entry?.isDirectory ? { name: entry.name, files: await readFolder(entry) } : file)));
    const full = items.filter((item) => !item.files || item.files.length);
    await sendFiles(full);
    if (full.length < items.length) showError(new Error('В папке нет файлов'));
  } catch {
    showError(new Error('Не удалось прочитать папку'));
  }
}

let lastPaste = -Infinity;
addEventListener('paste', (event) => {
  if ($('app').hidden || event.target === $('name')) return;
  const { files, items } = event.clipboardData;
  const text = event.clipboardData.getData('text/plain');
  // Вместе с текстом Office и браузеры кладут его картинку: тогда нужен текст.
  const isText = text.trim() && [...files].every((file) => file.name === 'image.png');
  if (isText && event.target === $('text')) return;
  if (!isText && !files.length) return;
  event.preventDefault();
  const again = event.timeStamp - lastPaste < 700; // пока клавиши держат, событие повторяется
  lastPaste = event.timeStamp;
  if (again) return;
  if (isText) sendText(text);
  else sendItems({ items });
});

// --- Получение ---

const isStarting = (t) => t.status === 'offered' && Date.now() - (starting.get(t.id) ?? 0) < 5000;

// Больше двух сразу нельзя: загрузки заняли бы все соединения браузера с сервером.
// iPhone и iPad (он называет себя Mac) спрашивают о каждой загрузке, поэтому там по одной.
const AT_ONCE = /iPhone|iPad/.test(userAgent) || (userAgent.includes('Mac') && navigator.maxTouchPoints > 1) ? 1 : 2;
const FROM_HOME_SCREEN = AT_ONCE === 1 && navigator.standalone === true; // только iPhone и iPad

const isLoading = (t) => t.incoming && (['waiting', 'active'].includes(t.status) || isStarting(t));

function startDownloads() {
  const incoming = state.transfers.filter((t) => t.incoming);
  const waiting = incoming.filter((t) => queue.has(t.id) && t.status === 'offered');
  const busy = incoming.filter(isLoading).length;
  for (const { id } of waiting.slice(0, Math.max(0, AT_ONCE - busy))) {
    queue.delete(id);
    starting.set(id, Date.now());
    // Именно фрейм: переход по ссылке в самой странице Safari считает уходом и обрывает её соединения.
    const frame = document.createElement('iframe');
    frame.hidden = true;
    frame.src = `/api/transfers/${id}/download`;
    frames.get(id)?.remove();
    frames.set(id, frame);
    document.body.append(frame);
  }
}

function accept(id) {
  // На странице с экрана «Домой» iPhone показывает файл поверх неё без кнопки «Назад», поэтому там — отдельное окно.
  if (FROM_HOME_SCREEN) {
    starting.set(id, Date.now());
    window.open(`/api/transfers/${id}/window`);
    render();
    setTimeout(render, 5000); // окно могло не открыться, тогда файлы снова можно принять
    return;
  }
  queue.add(id);
  startDownloads();
  render();
}

const isRunning = (t) => ['offered', 'waiting', 'active'].includes(t.status);
const isUndecided = (t) => t.incoming && t.status === 'offered' && !queue.has(t.id) && !isStarting(t);

$('accept-all').addEventListener('click', () => {
  for (const t of state.transfers.filter(isUndecided)) queue.add(t.id);
  startDownloads();
  render();
});

// navigator.clipboard работает только по HTTPS, поэтому копируем по-старому.
function copy(text, button) {
  const field = document.createElement('textarea');
  field.value = text;
  field.readOnly = true;
  field.className = 'sr-only';
  document.body.append(field);
  field.select();
  const copied = document.execCommand('copy');
  field.remove();
  button.focus();
  button.textContent = copied ? 'Скопировано' : 'Не удалось';
  setTimeout(() => { button.textContent = 'Скопировать'; }, 1500);
}

// --- Узоры: canvas, где один пиксель — одна клетка; растягивает его CSS ---

const noise = (x, y) => { const n = Math.sin(x * 127.1 + y * 311.7) * 43758.5453; return n - Math.floor(n); };
// colors: белый текст поверх любого из них читается (контраст не ниже 4,5)
const TEXTURES = [
  { cell: [4, 4], colors: ['#24439f', '#3159c9', '#3f68dc'], tone: (x, y) => (y % 2 ? 0 : 1 + (noise(9, y) > 0.5)), byRow: true },
  { cell: [8, 8], colors: ['#8a3411', '#bf4a17'], tone: (x, y) => (x + y) % 2 },
  { cell: [4, 4], colors: ['#33560f', '#436e17', '#4d7c1c'], tone: (x, y) => Math.floor(noise(x, y) * 3) },
  { cell: [3, 2], colors: ['#6f2350', '#8f3269', '#b04583'], tone: (x, y) => Math.floor(noise(3, y) * 3), byRow: true },
  { cell: [2, 2], colors: ['#523d9f', '#6049b6', '#6f57c8'], tone: (x, y) => Math.floor(noise(x, y) * 3) },
];
const moving = new Set();
const animation = $('animation');
animation.checked = (localStorage.getItem('animation') ?? (matchMedia('(prefers-reduced-motion: reduce)').matches ? 'off' : 'on')) === 'on';
animation.addEventListener('change', () => {
  localStorage.setItem('animation', animation.checked ? 'on' : 'off');
  render();
});

// Тёмные цвета лежат в стилях под условием «в системе тёмная тема». Своя тема подменяет само условие.
const SYSTEM_DARK = '(prefers-color-scheme: dark)';
const darkRule = [...document.styleSheets].flatMap((sheet) => [...sheet.cssRules]).find((rule) => rule.media?.mediaText === SYSTEM_DARK);
function setTheme(theme) { // без темы — как в системе
  darkRule.media.mediaText = { dark: 'all', light: 'not all' }[theme] ?? SYSTEM_DARK;
  document.documentElement.style.colorScheme = theme ?? '';
}
setTheme(localStorage.getItem('theme'));

$('theme').addEventListener('click', async () => {
  const system = matchMedia(SYSTEM_DARK).matches ? 'dark' : 'light';
  const theme = (localStorage.getItem('theme') ?? system) === 'dark' ? 'light' : 'dark';
  // Тема как в системе не запоминается: страница и дальше меняется вместе с ней.
  if (theme === system) localStorage.removeItem('theme'); else localStorage.setItem('theme', theme);
  const change = () => setTheme(localStorage.getItem('theme'));
  if (!animation.checked || !document.startViewTransition) return change();
  const { left, top, width, height } = $('theme').getBoundingClientRect();
  const [x, y] = [left + width / 2, top + height / 2];
  const far = Math.hypot(Math.max(x, innerWidth - x), Math.max(y, innerHeight - y));
  await document.startViewTransition(change).ready;
  document.documentElement.animate(
    { clipPath: [0, far].map((radius) => `circle(${radius}px at ${x}px ${y}px)`) },
    { duration: 550, easing: 'cubic-bezier(.4, 0, .2, 1)', fill: 'both', pseudoElement: '::view-transition-new(root)' },
  );
});

function draw(canvas) {
  const { cell, colors, tone, byRow } = canvas.texture;
  const columns = Math.ceil(canvas.clientWidth / cell[0]);
  const lines = Math.ceil(canvas.clientHeight / cell[1]);
  if (!columns || !lines) return;
  if (canvas.plain) { // без анимации — ровная заливка вместо узора
    canvas.width = canvas.clientWidth;
    canvas.height = 1;
    const context = canvas.getContext('2d');
    [context.fillStyle] = colors;
    context.fillRect(0, 0, canvas.width * canvas.shown, 1);
    return;
  }
  canvas.width = columns; // присваивание заодно очищает
  canvas.height = lines;
  const context = canvas.getContext('2d');
  const edge = Math.max(4, columns * 0.12); // ширина края, который рассыпается
  const front = canvas.shown * (columns + edge);
  for (let y = 0; y < lines; y += 1) {
    for (let x = 0; x < Math.min(columns, front); x += 1) {
      if ((front - x) / edge <= noise(byRow ? 1 : x, y)) continue;
      context.fillStyle = colors[tone(x, y)];
      context.fillRect(x, y, 1, 1);
    }
  }
}

function animate() {
  for (const canvas of moving) {
    const rest = canvas.filled - canvas.shown;
    canvas.shown = Math.abs(rest) < 0.002 ? canvas.filled : canvas.shown + rest * 0.1;
    draw(canvas);
    if (canvas.shown === canvas.filled || !canvas.isConnected) moving.delete(canvas);
  }
  if (moving.size) requestAnimationFrame(animate);
}

function setTexture(canvas, texture, filled, smooth = true) {
  canvas.texture = texture;
  canvas.filled = filled;
  if (canvas.shown === undefined || !smooth || !animation.checked) canvas.shown = filled;
  if (canvas.shown === filled) return draw(canvas);
  if (!moving.size) requestAnimationFrame(animate);
  moving.add(canvas);
}

function redraw() {
  for (const canvas of document.querySelectorAll('canvas')) if (canvas.texture) draw(canvas);
}
addEventListener('resize', redraw);

const PIN_TEXTURE = { cell: [6, 6], colors: ['#b5dd57', '#c9f26b', '#d6f98a'], tone: (x, y) => Math.floor(noise(x, y) * 3) };
function showPin() {
  const { length } = $('pin').value;
  // Чуть дальше последней цифры: край рассыпается, а она должна целиком лежать на узоре.
  setTexture($('pin-texture'), PIN_TEXTURE, length ? Math.min(1, (length + 0.6) / 6) : 0);
}
$('pin').addEventListener('input', () => {
  // Не maxlength: он обрезал бы вставленное «123 456» раньше, чем уйдёт пробел.
  const digits = $('pin').value.replace(/\D/g, '').slice(0, 6);
  if ($('pin').value !== digits) $('pin').value = digits; // лишнее присваивание сдвинуло бы курсор
  showPin();
  enterPin();
});

// Верный PIN-код: узор выплёскивается из поля на весь экран, а под ним уже открыто приложение.
let sea; // { canvas, cells }, пока экран залит

function sweep(ms, touch) {
  const start = performance.now();
  let before = -1;
  return new Promise((resolve) => {
    const step = () => {
      const time = Math.min(1, (performance.now() - start) / ms);
      const front = time * time * (3 - 2 * time);
      for (const cell of sea.cells) if (cell.at > before && cell.at <= front) touch(cell);
      before = front;
      if (time < 1) requestAnimationFrame(step); else resolve();
    };
    step();
  });
}

function flood() {
  const [size] = PIN_TEXTURE.cell;
  const field = $('pin-texture').getBoundingClientRect();
  const canvas = document.createElement('canvas');
  // Клетки продолжают узор поля, поэтому сетка начинается от его угла.
  const left = Math.ceil(field.left / size);
  const top = Math.ceil(field.top / size);
  canvas.width = left + Math.ceil((innerWidth - field.left) / size);
  canvas.height = top + Math.ceil((innerHeight - field.top) / size);
  canvas.className = 'sea';
  canvas.setAttribute('aria-hidden', 'true');
  canvas.style.cssText = `left:${field.left - left * size}px;top:${field.top - top * size}px;width:${canvas.width * size}px;height:${canvas.height * size}px`;
  const [columns, lines] = [field.width / size, field.height / size];
  const cells = [];
  for (let y = 0; y < canvas.height; y += 1) {
    for (let x = 0; x < canvas.width; x += 1) {
      const far = Math.hypot(Math.max(left - x, 0, x - left - columns), Math.max(top - y, 0, y - top - lines));
      cells.push({ x, y, far });
    }
  }
  const farthest = cells.reduce((most, { far }) => Math.max(most, far), 1);
  for (const cell of cells) cell.at = (cell.far / farthest) * 0.8 + noise(cell.x, cell.y) * 0.2; // край рассыпается
  sea = { canvas, cells };
  document.body.append(canvas);
  document.body.classList.add('entering');
  const context = canvas.getContext('2d');
  return sweep(300, ({ x, y }) => {
    context.fillStyle = PIN_TEXTURE.colors[PIN_TEXTURE.tone(x - left, y - top)];
    context.fillRect(x, y, 1, 1);
  });
}

async function drain() {
  if (!sea || sea.leaving) return;
  sea.leaving = true;
  document.body.classList.remove('entering');
  const context = sea.canvas.getContext('2d');
  await sweep(380, ({ x, y }) => context.clearRect(x, y, 1, 1));
  sea.canvas.remove();
  sea = undefined;
}

showPin(); // иначе первая цифра появилась бы без анимации: узору не от чего расти

// --- Отображение: всё, что пришло от других, выводится только через textContent ---

const number = (value) => value.toLocaleString('ru', { maximumFractionDigits: 1 });
function formatSize(bytes) {
  const units = ['Б', 'КБ', 'МБ', 'ГБ', 'ТБ'];
  let i = 0;
  while (bytes >= 1024 && i < units.length - 1) { bytes /= 1024; i += 1; }
  return `${number(bytes)} ${units[i]}`;
}

function formatTime(seconds) {
  if (seconds < 60) return `${seconds} с`;
  const minutes = Math.ceil(seconds / 60);
  return seconds < 3600 ? `${minutes} мин` : `${Math.floor(minutes / 60)} ч ${minutes % 60} мин`;
}

function statusText(t) {
  switch (t.status) {
    case 'offered':
      if (!t.incoming) return 'Ждём, пока получатель примет';
      if (queue.has(t.id)) return 'В очереди: начнётся после текущих';
      return isStarting(t) ? 'Начинаем…' : '';
    case 'waiting': return 'Начинаем…';
    case 'active': return t.paused ?? (t.speed ? `${formatSize(t.speed)}/с\nосталось ${formatTime(Math.ceil((t.size - t.sent) / t.speed))}` : 'Начинаем…');
    case 'done': return t.incoming ? 'Получено' : 'Отправлено';
    case 'rejected': return t.incoming ? 'Вы отклонили файл' : 'Получатель отклонил файл';
    default: return t.reason;
  }
}

const sizeText = (t) => (t.files ? `папка, файлов: ${t.files} · ${formatSize(t.size)}` : formatSize(t.size));

function setText(element, text) {
  if (element.textContent !== text) element.textContent = text;
}

// Убирает законченное из списка только у себя, сам файл остаётся.
const hide = (id) => api(`/api/transfers/${id}/hide`, post({})).catch(showError);

$('clear').addEventListener('click', () => {
  for (const t of state.transfers) if (!isRunning(t)) hide(t.id);
});

function createRow(id) {
  const row = $('transfer-template').content.firstElementChild.cloneNode(true);
  row.querySelector('.accept').addEventListener('click', () => accept(id));
  row.querySelector('.cancel').addEventListener('click', () => { queue.delete(id); cancel(id); });
  row.querySelector('.hide').addEventListener('click', () => hide(id));
  const again = row.querySelector('.again');
  again.addEventListener('click', async () => {
    again.dataset.busy = again.disabled = true; // второе нажатие отправило бы файл дважды
    await sendAgain(id);
    delete again.dataset.busy;
    render();
  });
  // По id, как в окне приложения: у обеих сторон файл одного цвета.
  row.texture = TEXTURES[[...id].reduce((sum, c) => sum + c.charCodeAt(0), 0) % TEXTURES.length];
  rows.set(id, row);
  return row;
}

// Ссылкой считается сообщение, в котором больше ничего нет.
const isLink = (text) => /^https?:\/\/\S+$/.test(text) && URL.canParse(text);

function renderMessage(t) {
  if (rows.has(t.id)) return;
  const row = $('text-template').content.firstElementChild.cloneNode(true);
  setText(row.querySelector('.meta'), `${t.incoming ? 'От' : 'Для'}: ${t.peer}`);
  setText(row.querySelector('.text'), t.text);
  row.querySelector('.actions').hidden = !t.incoming;
  const button = row.querySelector('.copy');
  button.addEventListener('click', () => copy(t.text, button));
  row.querySelector('.hide').addEventListener('click', () => hide(t.id));
  const open = row.querySelector('.open');
  if (isLink(t.text)) open.href = t.text; else open.hidden = true;
  rows.set(t.id, row);
  $('transfers').prepend(row);
}

function renderTransfer(t) {
  if (t.text !== undefined) return renderMessage(t);
  const row = rows.get(t.id) ?? createRow(t.id);
  const undecided = isUndecided(t);
  const running = isRunning(t);
  row.dataset.status = t.status;
  row.dataset.view = undecided ? 'offer' : running ? 'running' : 'ended';
  setText(row.querySelector('.file-name'), t.name);
  setText(row.querySelector('.meta'), `${sizeText(t)} · ${t.incoming ? 'от' : 'для'}: ${t.peer}`);
  setText(row.querySelector('.status'), statusText(t));
  const photo = row.querySelector('.photo');
  photo.hidden = !t.preview || row.dataset.view === 'running';
  if (t.preview && !photo.src) photo.src = `/api/transfers/${t.id}/preview`;
  const percent = t.size ? Math.floor((t.sent / t.size) * 100) : 100;
  setText(row.querySelector('.percent'), t.status === 'active' ? `${percent}%` : '');
  const progress = row.querySelector('progress');
  progress.hidden = t.status !== 'active';
  progress.value = t.size ? t.sent / t.size : 1;
  progress.setAttribute('aria-label', `Передача файла ${t.name}`);
  row.querySelector('.accept').hidden = !undecided;
  row.querySelector('.accept').disabled = FROM_HOME_SCREEN && state.transfers.some(isLoading); // вторую загрузку iPhone там обрывает
  row.querySelector('.actions').hidden = !running;
  setText(row.querySelector('.cancel'), undecided ? 'Отклонить' : 'Отменить');
  if (['done', 'rejected'].includes(t.status)) sentItems.delete(t.id);
  const again = row.querySelector('.again');
  row.querySelector('.hide').hidden = running;
  again.hidden = running || !sentItems.has(t.id);
  again.disabled = 'busy' in again.dataset || !state.devices.some((d) => d.id === t.peer_id);
  const place = row.parentNode;
  if (undecided && row.parentNode !== $('offers')) $('offers').append(row);
  if (!undecided && row.parentNode !== $('transfers')) $('transfers').prepend(row);
  // Узор — это прогресс. У ещё не принятого и у завершённого файла он целиком заполняет маленький значок.
  const filled = undecided || !running ? 1 : t.status === 'active' && t.size ? t.sent / t.size : 0;
  const canvas = row.querySelector('canvas');
  canvas.plain = row.dataset.view === 'running' && !animation.checked;
  setTexture(canvas, row.texture, filled, place === row.parentNode);
}

// Первое появившееся устройство выбирается само, как в окне приложения. После перезапуска LanDrop — тоже: устройства там новые.
function selectFirst() {
  const ids = state.devices.map((d) => d.id);
  if (ids.length && !ids.some((id) => present.includes(id) || selected.has(id))) {
    selected.clear();
    selected.add(auto = ids[0]);
  }
  present = ids;
}

function renderDevices() {
  selectFirst();
  const old = new Map([...$('devices').children].map((el) => [el.dataset.id, el]));
  for (const { id, name } of state.devices) {
    let el = old.get(id);
    old.delete(id);
    if (!el) {
      el = $('device-template').content.firstElementChild.cloneNode(true);
      el.dataset.id = id;
      const box = el.querySelector('input');
      box.addEventListener('change', () => {
        // Ушедшие из сети забываются: вернувшись, они не должны незаметно стать получателями.
        for (const old of selected) if (!state.devices.some((d) => d.id === old)) selected.delete(old);
        if (box.checked) {
          selected.delete(auto); // выбранное само уступает место: иначе файл ушёл бы и ему
          selected.add(id);
        } else selected.delete(id);
        auto = undefined;
        showError();
        render();
      });
      $('devices').append(el);
    }
    el.querySelector('input').checked = selected.has(id);
    setText(el.querySelector('span'), name);
  }
  for (const el of old.values()) el.remove();
  $('no-devices').hidden = state.devices.length > 0;
  $('pick').disabled = !state.devices.some((d) => selected.has(d.id));
  $('pick-folder').disabled = $('pick').disabled;
  $('send-text').disabled = $('pick').disabled || !$('text').value.trim();
}

function render() {
  if (document.activeElement !== $('name')) $('name').value = state.me.name;
  renderDevices();
  const ids = new Set(state.transfers.map((t) => t.id));
  for (const [id, row] of rows) {
    if (!ids.has(id)) {
      row.remove();
      rows.delete(id);
      const frame = frames.get(id);
      if (frame) setTimeout(() => frame.remove(), 600_000); // файл могут ещё не успеть подтвердить или сохранить
      for (const map of [frames, starting, queue, sentItems]) map.delete(id);
    }
  }
  state.transfers.forEach(renderTransfer);
  $('accept-all').hidden = FROM_HOME_SCREEN || $('offers').children.length < 2; // окно открывается только по нажатию, на каждый файл своё
  $('wait').hidden = !FROM_HOME_SCREEN || !state.transfers.some(isLoading);
  $('offers-section').hidden = !$('offers').children.length;
  $('transfers-section').hidden = !$('transfers').children.length;
  $('animation-switch').hidden = !$('transfers').querySelector('[data-view="running"]');
  $('clear').hidden = !$('animation-switch').hidden; // вдвоём им на телефоне тесно
  $('empty').hidden = rows.size > 0;
  redraw(); // разделы могли только что показаться, а до этого у узоров не было размера
}

function update() {
  startUploads();
  startDownloads();
  render();
}

// --- LanDrop выключен: страница открылась из памяти браузера ---

let litAt; // когда LanDrop ответил и буква стала загораться

function drawOff() {
  const canvas = $('off').querySelector('canvas');
  const width = canvas.width = innerWidth < 600 ? 25 : 33;
  const height = canvas.height = 19;
  const left = (width - 9) / 2;
  const now = performance.now();
  const lit = !litAt ? 0 : animation.checked ? (now - litAt) / 900 : 1;
  const context = canvas.getContext('2d');
  for (let y = 0; y < height; y++) {
    for (let x = 0; x < width; x++) {
      const random = noise(x, y);
      const isLetter = x >= left && y >= 4 && y <= 14 && (x < left + 3 || (x < left + 9 && y >= 12));
      if (!isLetter && random <= 0.9) continue;
      const glow = animation.checked ? Math.sin(now / 900 + random * 6.28) : 0;
      if (!isLetter) context.fillStyle = 'rgb(255 255 255 / 0.05)';
      else if (lit >= (1 - y / height) * 0.6 + random * 0.4) context.fillStyle = PIN_TEXTURE.colors[Math.floor(random * 3)];
      else context.fillStyle = `rgb(201 242 107 / ${0.2 + 0.08 * glow})`;
      context.fillRect(x, y, 1, 1);
    }
  }
}

// Пока ответа ещё нет, сразу после открытия, LanDrop может быть и включён.
function showOff(connecting) {
  $('off').classList.toggle('on', connecting);
  setText($('off').querySelector('h1'), connecting ? 'Подключаюсь…' : 'LanDrop не запущен');
  if (!$('off').hidden) return;
  $('off').hidden = false;
  drawOff();
  const timer = setInterval(() => { if ($('off').hidden) clearInterval(timer); else drawOff(); }, 90);
}

// Страница могла открыться из памяти: ждём сам LanDrop, а если он обновился или по этому адресу уже не он, берём новую.
async function start() {
  // Выключенный LanDrop телефон ищет в сети несколько секунд, а в чужой сети и минуту: пустой экран выглядел бы зависшим.
  const timers = [setTimeout(showOff, 200, true), setTimeout(showOff, 2500, false)];
  let page;
  while (page === undefined) {
    try {
      page = await (await fetch('/?now', { cache: 'no-store', signal: AbortSignal.timeout?.(patience()) })).text();
    } catch {
      await new Promise((resolve) => { setTimeout(resolve, BREAK); });
    }
  }
  timers.forEach(clearTimeout);
  if (!page.includes(version)) { location.reload(); return; }
  if (!$('off').hidden && !$('off').classList.contains('on')) {
    litAt = performance.now();
    showOff(true);
  }
  enter();
}

start();
