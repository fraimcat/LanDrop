const $ = (id) => document.getElementById(id);
const post = (body) => ({ method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) });

const tab = String(Math.random()).slice(2);
const myFiles = new Map(); // id передачи -> File или Blob папки, пока получатель не принял
const queue = new Set(); // принятые файлы, которые ждут окончания текущих загрузок
const rows = new Map(); // id передачи -> элемент списка
let state = { devices: [], transfers: [] };
let selected = null;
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

function connect() {
  clearTimeout(reconnectTimer);
  source?.close();
  lastMessage = Date.now();
  source = new EventSource(`/api/events?tab=${tab}`);
  source.onmessage = (event) => {
    lastMessage = Date.now();
    $('offline').hidden = true;
    $('login').hidden = true;
    $('app').hidden = false;
    state = JSON.parse(event.data);
    update();
  };
  source.addEventListener('login', () => {
    source.close();
    source = null;
    $('offline').hidden = true;
    $('app').hidden = true;
    $('login').hidden = false;
  });
  source.onerror = () => {
    source.close();
    $('offline').hidden = false;
    clearTimeout(reconnectTimer);
    reconnectTimer = setTimeout(connect, 1500);
  };
}

// Сервер пишет хотя бы раз в 10 секунд. Тишина значит, что связь пропала без ошибки (сон, смена Wi-Fi).
setInterval(() => {
  if (source && Date.now() - lastMessage > 25_000) {
    $('offline').hidden = false;
    connect();
  }
}, 2000);

async function login(credentials) {
  $('login-error').textContent = '';
  try {
    await api('/api/login', post({ ...credentials, name: deviceName() }));
    $('pin').value = '';
    showPin();
  } catch (err) {
    $('login-error').textContent = err.message;
  }
  connect();
}

function enter() {
  const token = location.hash.match(/^#t=(.+)/)?.[1];
  if (!token) return connect();
  history.replaceState(null, '', '/');
  login({ token });
}

$('login-form').addEventListener('submit', (event) => {
  event.preventDefault();
  login({ pin: $('pin').value });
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

// items: File или папка { name, files: [{ path, file }] }
async function sendFiles(items) {
  showError();
  if (!items.length) return;
  if (!state.devices.some((d) => d.id === selected)) return showError(new Error('Сначала выберите устройство'));
  try {
    const offers = items.map(asOffer);
    const { ids } = await api('/api/transfers', post({ to: selected, tab, files: offers.map(({ offer }) => offer) }));
    ids.forEach((id, i) => myFiles.set(id, offers[i].body));
    startUploads(); // получатель мог принять раньше, чем пришёл этот ответ
  } catch (err) {
    showError(err);
  }
}

// shortcut: до двух отправок на получателя, а браузер держит до 6 соединений с сервером;
// если понадобится слать трём и более устройствам сразу, ввести общую очередь отправок.
function startUploads() {
  for (const t of state.transfers) {
    const file = myFiles.get(t.id);
    if (!file || t.status === 'offered') continue;
    myFiles.delete(t.id);
    if (t.status !== 'waiting') continue;
    api(`/api/transfers/${t.id}/upload`, { method: 'PUT', body: file })
      .catch(() => cancel(t.id, { unreadable: true })); // уже завершённую передачу сервер не изменит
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
    if (!state.devices.some((d) => d.id === selected)) throw new Error('Сначала выберите устройство');
    await api('/api/text', post({ to: selected, text }));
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

function startDownloads() {
  const incoming = state.transfers.filter((t) => t.incoming);
  const waiting = incoming.filter((t) => queue.has(t.id) && t.status === 'offered');
  const busy = incoming.filter((t) => ['waiting', 'active'].includes(t.status) || isStarting(t)).length;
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
  queue.add(id);
  startDownloads();
  render();
}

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
let rowsCreated = 0;
const moving = new Set();
const calm = matchMedia('(prefers-reduced-motion: reduce)');

function draw(canvas) {
  const { cell, colors, tone, byRow } = canvas.texture;
  const columns = Math.ceil(canvas.clientWidth / cell[0]);
  const lines = Math.ceil(canvas.clientHeight / cell[1]);
  if (!columns || !lines) return;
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
  if (canvas.shown === undefined || !smooth || calm.matches) canvas.shown = filled;
  if (canvas.shown === filled) return draw(canvas);
  if (!moving.size) requestAnimationFrame(animate);
  moving.add(canvas);
}

function redraw() {
  for (const canvas of document.querySelectorAll('canvas')) if (canvas.texture) draw(canvas);
}
addEventListener('resize', redraw);

const showPin = () => setTexture($('pin-texture'), TEXTURES[0], $('pin').value.length / 6);
$('pin').addEventListener('input', showPin);

// --- Отображение: всё, что пришло от других, выводится только через textContent ---

const number = (value) => value.toLocaleString('ru', { maximumFractionDigits: 1 });
function formatSize(bytes) {
  const units = ['Б', 'КБ', 'МБ', 'ГБ', 'ТБ'];
  let i = 0;
  while (bytes >= 1024 && i < units.length - 1) { bytes /= 1024; i += 1; }
  return `${number(bytes)} ${units[i]}`;
}

function statusText(t) {
  switch (t.status) {
    case 'offered':
      if (!t.incoming) return 'Ждём, пока получатель примет';
      if (queue.has(t.id)) return 'В очереди: начнётся после текущих';
      return isStarting(t) ? 'Начинаем…' : '';
    case 'waiting': return 'Начинаем…';
    case 'active': return t.paused ?? `${formatSize(t.speed)}/с · передано ${formatSize(t.sent)}`;
    case 'done': return t.incoming ? 'Получено' : 'Отправлено';
    case 'rejected': return t.incoming ? 'Вы отклонили файл' : 'Получатель отклонил файл';
    default: return t.reason;
  }
}

const sizeText = (t) => (t.files ? `папка, файлов: ${t.files} · ${formatSize(t.size)}` : formatSize(t.size));

function setText(element, text) {
  if (element.textContent !== text) element.textContent = text;
}

function createRow(id) {
  const row = $('transfer-template').content.firstElementChild.cloneNode(true);
  row.querySelector('.accept').addEventListener('click', () => accept(id));
  row.querySelector('.cancel').addEventListener('click', () => { queue.delete(id); cancel(id); });
  row.texture = TEXTURES[rowsCreated++ % TEXTURES.length];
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
  row.querySelector('.hide').addEventListener('click', () => api(`/api/transfers/${t.id}/hide`, post({})).catch(showError));
  const open = row.querySelector('.open');
  if (isLink(t.text)) open.href = t.text; else open.hidden = true;
  rows.set(t.id, row);
  $('transfers').prepend(row);
}

function renderTransfer(t) {
  if (t.text !== undefined) return renderMessage(t);
  const row = rows.get(t.id) ?? createRow(t.id);
  const undecided = isUndecided(t);
  const running = ['offered', 'waiting', 'active'].includes(t.status);
  row.dataset.status = t.status;
  row.dataset.view = undecided ? 'offer' : running ? 'running' : 'ended';
  setText(row.querySelector('.file-name'), t.name);
  setText(row.querySelector('.meta'), `${sizeText(t)} · ${t.incoming ? 'от' : 'для'}: ${t.peer}`);
  setText(row.querySelector('.status'), statusText(t));
  const percent = t.size ? Math.floor((t.sent / t.size) * 100) : 100;
  setText(row.querySelector('.percent'), t.status === 'active' ? `${percent}%` : '');
  const progress = row.querySelector('progress');
  progress.hidden = t.status !== 'active';
  progress.value = t.size ? t.sent / t.size : 1;
  progress.setAttribute('aria-label', `Передача файла ${t.name}`);
  row.querySelector('.accept').hidden = !undecided;
  row.querySelector('.actions').hidden = !running;
  setText(row.querySelector('.cancel'), undecided ? 'Отклонить' : 'Отменить');
  const place = row.parentNode;
  if (undecided && row.parentNode !== $('offers')) $('offers').append(row);
  if (!undecided && row.parentNode !== $('transfers')) $('transfers').prepend(row);
  // Узор — это прогресс. У ещё не принятого и у завершённого файла он целиком заполняет маленький значок.
  const filled = undecided || !running ? 1 : t.status === 'active' && t.size ? t.sent / t.size : 0;
  setTexture(row.querySelector('canvas'), row.texture, filled, place === row.parentNode);
}

function renderDevices() {
  const old = new Map([...$('devices').children].map((el) => [el.dataset.id, el]));
  for (const { id, name } of state.devices) {
    let el = old.get(id);
    old.delete(id);
    if (!el) {
      el = $('device-template').content.firstElementChild.cloneNode(true);
      el.dataset.id = id;
      const radio = el.querySelector('input');
      radio.checked = id === selected;
      radio.addEventListener('change', () => { selected = id; showError(); render(); });
      $('devices').append(el);
    }
    setText(el.querySelector('span'), name);
  }
  for (const el of old.values()) el.remove();
  $('no-devices').hidden = state.devices.length > 0;
  $('pick').disabled = !state.devices.some((d) => d.id === selected);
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
      frames.get(id)?.remove();
      for (const map of [frames, starting, queue]) map.delete(id);
    }
  }
  state.transfers.forEach(renderTransfer);
  $('accept-all').hidden = $('offers').children.length < 2;
  $('offers-section').hidden = !$('offers').children.length;
  $('transfers-section').hidden = !$('transfers').children.length;
  $('empty').hidden = rows.size > 0;
  redraw(); // разделы могли только что показаться, а до этого у узоров не было размера
}

function update() {
  startUploads();
  startDownloads();
  render();
}

enter();
