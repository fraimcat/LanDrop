const $ = (id) => document.getElementById(id);
const post = (body) => ({ method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) });

const tab = String(Math.random()).slice(2);
const myFiles = new Map(); // id передачи -> File, пока получатель не принял
const queue = new Set(); // принятые файлы, которые ждут окончания текущей загрузки
const rows = new Map(); // id передачи -> элемент списка
let state = { devices: [], transfers: [] };
let selected = null;
let starting = { id: null, at: 0 };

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

async function sendFiles(files) {
  showError();
  if (!files.length) return;
  if (!state.devices.some((d) => d.id === selected)) return showError(new Error('Сначала выберите устройство'));
  try {
    const { ids } = await api('/api/transfers', post({
      to: selected, tab, files: files.map(({ name, size }) => ({ name, size })),
    }));
    ids.forEach((id, i) => myFiles.set(id, files[i]));
    startUploads(); // получатель мог принять раньше, чем пришёл этот ответ
  } catch (err) {
    showError(err);
  }
}

// shortcut: одна отправка на получателя, а браузер держит до 6 соединений с сервером;
// если понадобится слать пяти и более устройствам сразу, перевести события на WebSocket.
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
  const items = [...event.dataTransfer.items].filter((item) => item.kind === 'file');
  const files = items.filter((item) => !item.webkitGetAsEntry()?.isDirectory).map((item) => item.getAsFile());
  sendFiles(files);
  if (files.length < items.length) showError(new Error('Папки не передаются, только файлы'));
});

// --- Получение ---

const isStarting = (t) => t.id === starting.id && t.status === 'offered' && Date.now() - starting.at < 5000;

// Загружаем по одному файлу, чтобы загрузки не заняли все соединения браузера с сервером.
function startDownloads() {
  const incoming = state.transfers.filter((t) => t.incoming);
  if (incoming.some((t) => ['waiting', 'active'].includes(t.status) || isStarting(t))) return;
  const next = incoming.find((t) => queue.has(t.id) && t.status === 'offered');
  if (!next) return queue.clear();
  queue.delete(next.id);
  starting = { id: next.id, at: Date.now() };
  // Именно фрейм: переход по ссылке в самой странице Safari считает уходом и обрывает её соединения.
  $('download-frame').src = `/api/transfers/${next.id}/download`;
}

function accept(id) {
  queue.add(id);
  startDownloads();
  render();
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
      if (queue.has(t.id)) return 'В очереди: начнётся после текущей загрузки';
      return isStarting(t) ? 'Начинаем…' : '';
    case 'waiting': return 'Начинаем…';
    case 'active': return t.paused ?? `${formatSize(t.speed)}/с · передано ${formatSize(t.sent)}`;
    case 'done': return t.incoming ? 'Получено' : 'Отправлено';
    case 'rejected': return t.incoming ? 'Вы отклонили файл' : 'Получатель отклонил файл';
    default: return t.reason;
  }
}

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

function renderTransfer(t) {
  const row = rows.get(t.id) ?? createRow(t.id);
  const undecided = t.incoming && t.status === 'offered' && !queue.has(t.id) && !isStarting(t);
  const running = ['offered', 'waiting', 'active'].includes(t.status);
  row.dataset.status = t.status;
  row.dataset.view = undecided ? 'offer' : running ? 'running' : 'ended';
  setText(row.querySelector('.file-name'), t.name);
  setText(row.querySelector('.meta'), `${formatSize(t.size)} · ${t.incoming ? 'от' : 'для'}: ${t.peer}`);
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
}

function render() {
  if (document.activeElement !== $('name')) $('name').value = state.me.name;
  renderDevices();
  const ids = new Set(state.transfers.map((t) => t.id));
  for (const [id, row] of rows) {
    if (!ids.has(id)) { row.remove(); rows.delete(id); }
  }
  state.transfers.forEach(renderTransfer);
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
