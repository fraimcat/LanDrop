use std::collections::HashMap;
use std::convert::Infallible;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use futures_util::stream;
use http_body_util::{BodyExt, Full, Limited, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use unicode_normalization::UnicodeNormalization;

use crate::preview;
use crate::zip::{self, Archive};

const MAX_ATTEMPTS: u32 = 5;
const LOCK: Duration = Duration::from_secs(5 * 60);
const KEEP_ENDED: Duration = Duration::from_secs(10 * 60);
/// Столько без движения — и вместо скорости показываем, кого ждём.
const PAUSE: Duration = Duration::from_secs(3);
const MAX_JSON: usize = 100_000;
/// Список файлов папки длиннее остальных запросов, его принимаем только от вошедших.
const MAX_LIST: usize = 8_000_000;
pub const MAX_FILES: usize = 20_000;
const MAX_PATH: usize = 4096;
/// Текст рассылается вкладкам целиком при каждом изменении.
pub const MAX_TEXT: usize = 10_000;
/// Столько ждём iPhone, пока он показывает принятый файл: страница под ним спит.
const VIEWING: Duration = Duration::from_secs(600);
/// Столько устройство помнят после последнего посещения.
const REMEMBER: u64 = 30 * 24 * 3600;
pub const HOST_TAB: &str = "window";
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

type Body = UnsyncBoxBody<Bytes, std::io::Error>;
type Reply = Result<Response<Body>, Fail>;

pub enum Fail {
    Http(StatusCode, String),
    /// Разорвать соединение без ответа: недокачанный файл не должен выглядеть целым.
    Abort,
}

fn fail<T>(status: StatusCode, message: impl Into<String>) -> Result<T, Fail> {
    Err(Fail::Http(status, message.into()))
}

pub struct Options {
    /// Сколько ждать возвращения закрытой вкладки.
    pub grace: Duration,
    /// Сколько ждать, пока отправитель начнёт передачу.
    pub answer: Duration,
    /// Через сколько без движения передача считается оборванной.
    pub stall: Duration,
    /// Где хранить знакомые устройства; None — помнить только до выхода.
    pub devices: Option<PathBuf>,
}

/// Предложение: файл или папка со списком (путь внутри папки, размер).
#[derive(Clone)]
pub struct Offer { pub name: String, pub size: u64, pub files: Vec<(String, u64)> }

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status { Offered, Waiting, Active, Done, Rejected, Canceled, Failed }

impl Status {
    pub fn ended(self) -> bool { !matches!(self, Status::Offered | Status::Waiting | Status::Active) }
}

struct Tab {
    connection: u64,
    /// Удаление закрывает поток событий этой вкладки.
    _close: oneshot::Sender<()>,
}

struct Device {
    secret: String,
    id: String,
    name: String,
    tabs: HashMap<String, Tab>,
    /// Когда заходило, в секундах Unix. None — устройство не запоминается: это сам компьютер или его забыли.
    seen: Option<u64>,
}

/// Знакомое устройство на диске.
#[derive(Serialize, Deserialize)]
struct Saved { secret: String, name: String, seen: u64 }

/// То, что отправка передаёт ждущей загрузке.
struct Start { chunks: mpsc::Receiver<Bytes>, delivered: oneshot::Sender<()> }

struct Transfer {
    id: String,
    name: String,
    size: u64,
    /// У папки — её файлы, у остальных пусто.
    files: Vec<(String, u64)>,
    text: Option<String>,
    /// Миниатюра фотографии, PNG.
    preview: Option<Bytes>,
    /// Кто из двоих убрал её из своего списка.
    hidden: Vec<usize>,
    from: usize, // номера в State::devices, устройства не удаляются
    to: usize,
    tab: String,
    status: Status,
    reason: Option<&'static str>,
    sent: u64,
    speed: f64,
    measured: u64,
    measured_at: Instant,
    moved_at: Instant,
    /// Следующий шаг за получателем: он ещё не забрал то, что прислал отправитель.
    on_receiver: bool,
    start: Option<oneshot::Sender<Start>>,
    cancel: CancellationToken,
    /// Заменяет вход в окне загрузки на iPhone: оно открыто по другому адресу, где устройство не вошло.
    key: Option<String>,
}

struct State {
    token: String,
    attempts: HashMap<IpAddr, (u32, Option<Instant>)>,
    devices: Vec<Device>,
    transfers: Vec<Transfer>,
    connections: u64,
    last_push: Instant,
}

#[derive(Serialize)]
pub struct Peer { pub id: String, pub name: String }

#[derive(Serialize)]
pub struct TransferView {
    pub id: String,
    pub name: String,
    pub size: u64,
    /// Сколько файлов в папке; 0 — это не папка.
    pub files: usize,
    /// Сообщение вместо файла.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Есть миниатюра. Сама она не здесь: этот список рассылается дважды в секунду.
    pub preview: bool,
    pub sent: u64,
    pub speed: u64,
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    /// Передача стоит: кого она ждёт.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<&'static str>,
    pub incoming: bool,
    pub peer: String,
    pub peer_id: String,
}

/// Всё, что видит одно устройство.
#[derive(Serialize)]
pub struct View { pub me: Peer, pub devices: Vec<Peer>, pub transfers: Vec<TransferView> }

pub struct App {
    pub pin: String,
    options: Options,
    on_token_used: Box<dyn Fn(&App) + Send + Sync>,
    state: Mutex<State>,
    /// Постоянный адрес, http://landrop.local:8000. Пустой, пока имя не занято.
    address: Mutex<Option<String>>,
    /// Адрес LanDrop на другом компьютере, если постоянный адрес держит он.
    other: Mutex<Option<String>>,
    /// Ещё не известно, открыт ли LanDrop на другом компьютере.
    searching: AtomicBool,
    /// Меняется при каждом изменении. Вкладки забирают состояние целиком, поэтому после обрыва догонять нечего.
    version: watch::Sender<u64>,
}

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).expect("система не даёт случайные числа");
    bytes
}

pub fn random_id() -> String { base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random::<16>()) }

fn unix_now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() }

/// Имя у каждого входа своё: адрес landrop.local у всех компьютеров общий, и вход на одном стирал бы вход на другом.
fn session(secret: &str) -> HeaderValue {
    HeaderValue::try_from(format!("landrop-{}={secret}; Path=/; HttpOnly; SameSite=Lax; Max-Age={REMEMBER}", &secret[..8])).unwrap()
}

fn clean_part(value: &str) -> String {
    value.nfc().filter(|c| !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')).collect()
}

/// Убирает управляющие символы и переключатели направления текста (ими маскируют расширение файла).
/// NFC: Apple отдаёт «й» и «ё» двумя символами, и на других системах имя выглядит разорванным.
fn clean(value: &str, max: usize) -> String {
    let text = clean_part(value);
    let mut length = 0;
    text.trim().chars().take_while(|c| { length += c.len_utf16(); length <= max }).collect()
}

/// То же для сообщения: строки и отступы остаются.
fn clean_text(value: &str) -> String {
    let lines: Vec<_> = value.trim().lines().map(|line| line.split('\t').map(|part| clean_part(part)).collect::<Vec<_>>().join("\t")).collect();
    lines.join("\n")
}

/// Путь внутри папки: ни одна часть не должна уводить из неё.
fn clean_path(path: &str) -> String {
    path.split(['/', '\\']).map(|part| clean(part, 255)).filter(|part| !part.is_empty())
        .map(|part| if part.chars().all(|c| c == '.') { "_".into() } else { part }).collect::<Vec<_>>().join("/")
}

fn or(text: String, default: &str) -> String { if text.is_empty() { default.into() } else { text } }

/// Второй «iPhone» становится «iPhone 2»: иначе в списке их не различить.
fn free_name(devices: &[Device], name: String) -> String {
    let free = |name: &String| devices.iter().all(|d| d.name != *name);
    if free(&name) { return name }
    (2..).map(|n| format!("{name} {n}")).find(free).unwrap()
}

fn content_disposition(name: &str) -> String {
    let ascii: String = name.chars().map(|c| if matches!(c, ' '..='~') && !matches!(c, '"' | '\\' | '%') { c } else { '_' }).collect();
    let utf8: String = name.bytes().map(|b| match b {
        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' => (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect();
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{utf8}")
}

fn full(body: impl Into<Bytes>) -> Body { Full::new(body.into()).map_err(|e: Infallible| match e {}).boxed_unsync() }

const CLIENT: &[u8] = include_bytes!("../public/client.js");
const STYLE: &[u8] = include_bytes!("../public/style.css");
/// Видна в окне загрузки на iPhone, пока файл не скачается целиком.
const WINDOW: &str = include_str!("../public/window.html");
const ICON: &[u8] = include_bytes!("../assets/icon-256.png");
/// Без полей и скруглений: прозрачное iPhone заливает чёрным, а углы скругляет сам.
const HOME_ICON: &[u8] = include_bytes!("../assets/icon-home.png");
static PAGE: LazyLock<String> = LazyLock::new(|| {
    let page = include_str!("../public/index.html");
    let mut hasher = DefaultHasher::new();
    (page, CLIENT, STYLE, ICON, HOME_ICON).hash(&mut hasher);
    page.replace("{version}", &format!("{:016x}", hasher.finish()))
});

fn reply(status: StatusCode, content_type: &'static str, body: Body) -> Response<Body> {
    let mut res = Response::new(body);
    *res.status_mut() = status;
    res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn send_json(status: StatusCode, body: Value) -> Response<Body> { reply(status, "application/json; charset=utf-8", full(body.to_string())) }

fn no_content() -> Response<Body> { reply(StatusCode::NO_CONTENT, "application/json; charset=utf-8", full("")) }

async fn read_json(req: Request<Incoming>, max: usize) -> Result<Value, Fail> {
    let bytes = match Limited::new(req.into_body(), max).collect().await {
        Ok(body) => body.to_bytes(),
        Err(e) if e.is::<http_body_util::LengthLimitError>() => return fail(StatusCode::PAYLOAD_TOO_LARGE, "Слишком много файлов за один раз"),
        Err(_) => return Err(Fail::Abort),
    };
    serde_json::from_slice(&bytes).or_else(|_| fail(StatusCode::BAD_REQUEST, "Некорректный запрос"))
}

/// Вкладка перестала слушать события.
struct TabGuard { app: Arc<App>, device: usize, tab: String, connection: u64 }

impl Drop for TabGuard {
    fn drop(&mut self) {
        let mut state = self.app.lock();
        let tabs = &mut state.devices[self.device].tabs;
        if tabs.get(&self.tab).is_none_or(|t| t.connection != self.connection) { return }
        tabs.remove(&self.tab);
        self.app.push(&mut state);
        let (app, device, tab) = (self.app.clone(), self.device, std::mem::take(&mut self.tab));
        tokio::spawn(async move {
            sleep(app.options.grace).await;
            app.tab_closed(device, &tab, false);
            sleep(VIEWING).await;
            app.tab_closed(device, &tab, true);
        });
    }
}

/// Следит за загрузкой: её могут оборвать и пока она ждёт отправителя, и на середине файла.
pub struct DownloadGuard { app: Arc<App>, id: String, left: u64, delivered: Option<oneshot::Sender<()>> }

impl Drop for DownloadGuard {
    fn drop(&mut self) {
        match self.delivered.take() {
            Some(delivered) if self.left == 0 => { let _ = delivered.send(()); }
            _ => self.app.finish(&self.id, Status::Failed, Some("Загрузка прервана на стороне получателя")),
        }
    }
}

/// Принятый файл или папка, чьи файлы идут подряд.
pub struct Download { pub name: String, pub size: u64, pub files: Vec<(String, u64)>, rest: Bytes, chunks: mpsc::Receiver<Bytes>, cancel: CancellationToken, guard: DownloadGuard }

impl Download {
    /// Следующий кусок, не длиннее max.
    pub async fn read(&mut self, max: u64) -> std::io::Result<Bytes> {
        if self.rest.is_empty() {
            let chunk = tokio::select! { biased; _ = self.cancel.cancelled() => None, chunk = self.chunks.recv() => chunk };
            self.rest = chunk.ok_or_else(|| std::io::Error::other("передача прервана"))?;
        }
        let chunk = self.rest.split_to(self.rest.len().min(max.try_into().unwrap_or(usize::MAX)));
        self.guard.left -= chunk.len() as u64;
        Ok(chunk)
    }

    /// Получатель заберёт ещё столько байт сверх присланных: служебные части архива.
    pub fn expect(&mut self, bytes: u64) { self.guard.left += bytes }

    pub fn added(&mut self, bytes: u64) { self.guard.left -= bytes }
}

struct UploadGuard { app: Arc<App>, id: String }

impl Drop for UploadGuard {
    fn drop(&mut self) { self.app.finish(&self.id, Status::Failed, Some("Связь с отправителем прервалась")) }
}

impl Transfer {
    fn new(from: usize, to: usize, tab: &str, offer: Offer) -> Transfer {
        let now = Instant::now();
        Transfer {
            id: random_id(), name: or(clean(&offer.name, 255), "file"), size: offer.size, files: offer.files, text: None, preview: None, hidden: Vec::new(), from, to, tab: tab.into(),
            status: Status::Offered, reason: None, sent: 0, speed: 0.0, measured: 0, measured_at: now, moved_at: now, on_receiver: false,
            start: None, cancel: CancellationToken::new(), key: None,
        }
    }
}

fn recipient(state: &State, device: usize, to: &str) -> Result<usize, Fail> {
    let to = state.devices.iter().position(|d| d.id == to && !d.tabs.is_empty()).filter(|&to| to != device);
    to.map_or_else(|| fail(StatusCode::CONFLICT, "Устройство не в сети"), Ok)
}

/// {name, size} — файл, {name, files: [{name, size}]} — папка.
fn parse_offer(value: &Value) -> Option<Offer> {
    let name = |v: &Value| v["name"].as_str().unwrap_or_default().to_owned();
    let size = |v: &Value| v["size"].as_u64().filter(|&size| size <= MAX_SAFE_INTEGER);
    let Some(files) = value["files"].as_array() else { return Some(Offer { name: name(value), size: size(value)?, files: Vec::new() }) };
    let files: Vec<_> = files.iter().map(|f| Some((name(f), size(f)?))).collect::<Option<_>>()?;
    let total = files.iter().try_fold(0u64, |sum, (_, size)| sum.checked_add(*size)).filter(|&total| total <= MAX_SAFE_INTEGER && !files.is_empty())?;
    Some(Offer { name: name(value), size: total, files })
}

impl App {
    pub fn new(options: Options, on_token_used: impl Fn(&App) + Send + Sync + 'static) -> Arc<App> {
        let saved: Vec<Saved> = options.devices.as_ref().and_then(|path| serde_json::from_slice(&std::fs::read(path).ok()?).ok()).unwrap_or_default();
        let devices = saved.into_iter().filter(|d| d.seen + REMEMBER > unix_now())
            .map(|d| Device { secret: d.secret, id: random_id(), name: d.name, tabs: HashMap::new(), seen: Some(d.seen) }).collect();
        Arc::new(App {
            pin: format!("{:06}", u64::from_le_bytes(random()) % 1_000_000),
            options,
            on_token_used: Box::new(on_token_used),
            state: Mutex::new(State {
                token: random_id(),
                attempts: HashMap::new(),
                devices,
                transfers: Vec::new(),
                connections: 0,
                last_push: Instant::now(),
            }),
            address: Mutex::default(),
            other: Mutex::default(),
            searching: AtomicBool::new(true),
            version: watch::Sender::new(0),
        })
    }

    pub fn address(&self) -> Option<String> { self.address.lock().unwrap().clone() }

    pub fn other(&self) -> Option<String> { self.other.lock().unwrap().clone() }

    pub fn searching(&self) -> bool { self.searching.load(Ordering::Relaxed) }

    pub fn set_address(&self, ours: Option<String>, other: Option<String>) {
        *self.address.lock().unwrap() = ours;
        *self.other.lock().unwrap() = other;
        self.searching.store(false, Ordering::Relaxed);
        self.version.send_modify(|v| *v += 1);
    }

    pub fn token(&self) -> String { self.lock().token.clone() }

    fn lock(&self) -> MutexGuard<'_, State> { self.state.lock().unwrap() }

    fn push(&self, state: &mut State) {
        state.last_push = Instant::now();
        self.version.send_modify(|v| *v += 1);
    }

    /// Не записалось — устройства просто войдут заново после перезапуска.
    fn save(&self, state: &State) {
        let Some(path) = &self.options.devices else { return };
        let saved: Vec<_> = state.devices.iter().filter_map(|d| Some(Saved { secret: d.secret.clone(), name: d.name.clone(), seen: d.seen? })).collect();
        let write = || {
            std::fs::create_dir_all(path.parent().unwrap_or(path))?;
            let part = path.with_extension("part");
            let _ = std::fs::remove_file(&part);
            let mut options = std::fs::OpenOptions::new();
            // По этим ключам входят без PIN: другим пользователям компьютера читать их нельзя.
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            options.write(true).create_new(true).open(&part)?.write_all(&serde_json::to_vec(&saved)?)?;
            std::fs::rename(part, path)
        };
        let _: std::io::Result<()> = write();
    }

    /// Знакомые устройства и в сети ли они.
    pub fn known(&self) -> Vec<(Peer, bool)> {
        self.lock().devices.iter().filter(|d| d.seen.is_some()).map(|d| (Peer { id: d.id.clone(), name: d.name.clone() }, !d.tabs.is_empty())).collect()
    }

    /// Устройству снова понадобится PIN или QR-код, а его передачи прекращаются.
    pub fn forget(&self, id: &str) {
        let mut state = self.lock();
        let Some(device) = state.devices.iter().position(|d| d.id == id && d.seen.is_some()) else { return };
        let d = &mut state.devices[device];
        d.secret = random_id();
        d.seen = None;
        d.tabs.clear(); // закрывает потоки событий: страница переподключится и попросит войти
        let lost: Vec<_> = state.transfers.iter().filter(|t| t.from == device || t.to == device).map(|t| t.id.clone()).collect();
        self.save(&state);
        self.push(&mut state);
        drop(state);
        for id in lost { self.finish(&id, Status::Failed, Some("Устройство отключено")) }
    }

    pub fn view(&self, device: usize) -> View {
        let state = self.lock();
        let peer = |d: &Device| Peer { id: d.id.clone(), name: d.name.clone() };
        View {
            me: peer(&state.devices[device]),
            devices: state.devices.iter().enumerate().filter(|(i, d)| *i != device && !d.tabs.is_empty()).map(|(_, d)| peer(d)).collect(),
            transfers: state.transfers.iter().filter(|t| (t.from == device || t.to == device) && !t.hidden.contains(&device)).map(|t| TransferView {
                id: t.id.clone(), name: t.name.clone(), size: t.size, files: t.files.len(), text: t.text.clone(), preview: t.preview.is_some(), sent: t.sent, speed: t.speed.round() as u64, status: t.status, reason: t.reason,
                paused: (t.status == Status::Active && t.moved_at.elapsed() > PAUSE)
                    .then_some(if t.on_receiver { "Передача стоит: ждём получателя" } else { "Передача стоит: ждём отправителя" }),
                incoming: t.to == device,
                peer: state.devices[if t.to == device { t.from } else { t.to }].name.clone(),
                peer_id: state.devices[if t.to == device { t.from } else { t.to }].id.clone(),
            }).collect(),
        }
    }

    pub fn changes(&self) -> watch::Receiver<u64> { self.version.subscribe() }

    /// Просит всех перечитать состояние, хотя на сервере ничего не изменилось.
    pub fn refresh(&self) { self.push(&mut self.lock()) }

    /// Устройство самого приложения: оно в сети, пока приложение открыто.
    pub fn add_host(&self, name: &str) -> usize {
        let mut state = self.lock();
        let tabs = HashMap::from([(HOST_TAB.into(), Tab { connection: 0, _close: oneshot::channel().0 })]);
        state.devices.push(Device { secret: random_id(), id: random_id(), name: name.into(), tabs, seen: None });
        state.devices.len() - 1
    }

    /// Пустое имя не принимается: остаётся прежнее.
    pub fn rename(&self, device: usize, name: &str) {
        let name = clean(name, 40);
        let mut state = self.lock();
        if !name.is_empty() { state.devices[device].name = name }
        self.save(&state);
        self.push(&mut state);
    }

    fn tick(&self) {
        let now = Instant::now();
        let mut state = self.lock();
        let mut stalled = Vec::new();
        let mut active = false;
        for t in state.transfers.iter_mut().filter(|t| t.status == Status::Active) {
            active = true;
            let current = (t.sent - t.measured) as f64 / (now - t.measured_at).as_secs_f64().max(0.001);
            t.speed = if t.speed > 0.0 { t.speed * 0.7 + current * 0.3 } else { current };
            if t.sent != t.measured { t.moved_at = now } else if now - t.moved_at > PAUSE { t.speed = 0.0 } // после паузы считаем заново
            t.measured = t.sent;
            t.measured_at = now;
            if now - t.moved_at > self.options.stall { stalled.push(t.id.clone()) }
        }
        // Раз в 10 секунд шлём и без изменений: по тишине страница узнаёт, что связь пропала.
        if active || state.last_push.elapsed() > Duration::from_secs(10) { self.push(&mut state) }
        drop(state);
        for id in stalled { self.finish(&id, Status::Failed, Some("Передача остановилась: нет связи")) }
    }

    // --- Передачи: offered -> waiting (получатель принял) -> active -> done | rejected | canceled | failed ---

    pub fn finish(&self, id: &str, status: Status, reason: Option<&'static str>) {
        let mut state = self.lock();
        if let Some(t) = state.transfers.iter_mut().find(|t| t.id == id && !t.status.ended()) {
            t.status = status;
            t.reason = reason;
            t.start = None;
            t.moved_at = Instant::now();
            if status != Status::Done { t.cancel.cancel() }
            self.push(&mut state);
        }
    }

    fn forget_ended(&self) {
        let mut state = self.lock();
        let before = state.transfers.len();
        state.transfers.retain(|t| !t.status.ended() || t.moved_at.elapsed() < KEEP_ENDED);
        if state.transfers.len() != before { self.push(&mut state) }
    }

    /// gone — ждать устройство больше нет смысла, даже если оно показывает принятый файл.
    fn tab_closed(&self, device: usize, tab: &str, gone: bool) {
        let state = self.lock();
        let d = &state.devices[device];
        let viewing = !gone && state.transfers.iter().any(|t| t.to == device && t.key.is_some());
        let lost: Vec<_> = state.transfers.iter().filter_map(|t| {
            let sender = t.from == device && t.tab == tab && !d.tabs.contains_key(tab) && matches!(t.status, Status::Offered | Status::Waiting);
            let receiver = t.to == device && d.tabs.is_empty() && t.status == Status::Offered && !viewing;
            (sender || receiver).then(|| (t.id.clone(), if sender { "Отправитель отключился" } else { "Получатель отключился" }))
        }).collect();
        drop(state);
        for (id, reason) in lost { self.finish(&id, Status::Failed, Some(reason)) }
    }

    /// Принимает файл и ждёт, пока отправитель начнёт.
    pub async fn accept(self: Arc<App>, id: String) -> Result<Download, Fail> {
        let (start, mut started) = oneshot::channel();
        let (name, size, files, cancel) = {
            let mut state = self.lock();
            let t = state.transfers.iter_mut().find(|t| t.id == id && t.status == Status::Offered);
            let Some(t) = t else { return fail(StatusCode::CONFLICT, "Файл уже недоступен") };
            t.status = Status::Waiting;
            t.start = Some(start);
            let found = (t.name.clone(), t.size, t.files.clone(), t.cancel.clone());
            self.push(&mut state);
            found
        };
        let mut guard = DownloadGuard { app: self.clone(), id: id.clone(), left: size, delivered: None };
        let started = loop {
            tokio::select! {
                started = &mut started => break started,
                _ = sleep(self.options.answer) => {
                    if self.is_sender_busy(&id) { continue }
                    let waiting = self.lock().transfers.iter().any(|t| t.id == id && t.status == Status::Waiting);
                    if waiting { self.finish(&id, Status::Failed, Some("Отправитель не ответил")) }
                    break started.await; // отправитель мог начать в этот же миг, иначе здесь сразу ошибка
                }
            }
        };
        let Ok(Start { chunks, delivered }) = started else { return Err(Fail::Abort) };
        guard.delivered = Some(delivered);

        Ok(Download { name, size, files, rest: Bytes::new(), chunks, cancel, guard })
    }

    /// Вкладка шлёт не больше нескольких файлов сразу: до этого очередь дойдёт, когда закончатся другие.
    fn is_sender_busy(&self, id: &str) -> bool {
        let state = self.lock();
        let Some(t) = state.transfers.iter().find(|t| t.id == id) else { return false };
        state.transfers.iter().any(|other| other.from == t.from && other.tab == t.tab && other.sent > 0
            && (other.status == Status::Active || (other.status.ended() && other.moved_at.elapsed() < self.options.answer)))
    }

    async fn download(self: Arc<App>, id: String) -> Reply {
        let download = self.accept(id).await?;
        let (mut name, mut size) = (download.name.clone(), download.size);
        let body = if download.files.is_empty() {
            StreamBody::new(stream::unfold(download, |mut download| async {
                if download.guard.left == 0 { return None }
                Some((download.read(u64::MAX).await.map(Frame::data), download))
            })).boxed_unsync()
        } else {
            name += ".zip";
            size = zip::length(&download.files);
            StreamBody::new(stream::unfold(Archive::new(download), |mut archive| async { Some((archive.next().await?.map(Frame::data), archive)) })).boxed_unsync()
        };
        let mut res = reply(StatusCode::OK, "application/octet-stream", body);
        let headers = res.headers_mut();
        headers.insert(header::CONTENT_LENGTH, size.into());
        headers.insert(header::CONTENT_DISPOSITION, HeaderValue::try_from(content_disposition(&name)).unwrap());
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("none"));
        Ok(res)
    }

    /// length — размер, который отправитель называет сейчас; None, если неизвестен.
    pub async fn upload(self: Arc<App>, id: String, length: Option<u64>, mut body: impl hyper::body::Body<Data = Bytes> + Unpin) -> Result<(), Fail> {
        // Два куска в очереди: у отправителя читаем не быстрее, чем забирает получатель.
        let (chunks, receiver) = mpsc::channel(2);
        let (delivered, on_delivered) = oneshot::channel();
        let cancel = {
            let mut state = self.lock();
            let t = state.transfers.iter_mut().find(|t| t.id == id && t.status == Status::Waiting);
            let Some(t) = t else { return fail(StatusCode::CONFLICT, "Передача уже недоступна") };
            if length != Some(t.size) {
                drop(state);
                self.finish(&id, Status::Failed, Some("Файл изменился после выбора"));
                return fail(StatusCode::CONFLICT, "Файл изменился после выбора");
            }
            t.status = Status::Active;
            t.measured_at = Instant::now();
            t.moved_at = t.measured_at;
            // Не отправилось — значит, загрузку только что закрыли, и её страж завершит передачу сам.
            let _ = t.start.take().map(|start| start.send(Start { chunks: receiver, delivered }));
            let cancel = t.cancel.clone();
            self.push(&mut state);
            cancel
        };
        let _guard = UploadGuard { app: self.clone(), id: id.clone() };
        let receive = async {
            let mut left = length.unwrap_or(0);
            let step = |sent: usize, on_receiver| if let Some(t) = self.lock().transfers.iter_mut().find(|t| t.id == id) { t.sent += sent as u64; t.on_receiver = on_receiver };
            while let Some(frame) = body.frame().await {
                let Ok(chunk) = frame.map_err(|_| ())?.into_data() else { continue };
                if chunk.is_empty() { continue }
                left = left.checked_sub(chunk.len() as u64).ok_or(())?;
                step(chunk.len(), true);
                if chunks.send(chunk).await.is_err() {
                    cancel.cancelled().await; // причину назовёт страж загрузки
                }
                if left > 0 { step(0, false) }
            }
            if left > 0 { return Err(()) } // файл стал короче, пока его читали
            if on_delivered.await.is_err() { cancel.cancelled().await }
            Ok::<_, ()>(())
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Fail::Abort),
            result = receive => match result {
                Ok(()) => { self.finish(&id, Status::Done, None); Ok(()) }
                Err(()) => Err(Fail::Abort),
            },
        }
    }

    pub fn cancel(&self, id: &str, is_receiver: bool, unreadable: bool) {
        let offered = self.lock().transfers.iter().any(|t| t.id == id && t.status == Status::Offered);
        if is_receiver && offered {
            self.finish(id, Status::Rejected, None);
        } else if !is_receiver && unreadable {
            self.finish(id, Status::Failed, Some("Не удалось прочитать или отправить файл"));
        } else {
            self.finish(id, Status::Canceled, Some(if is_receiver { "Отменено получателем" } else { "Отменено отправителем" }));
        }
    }

    pub fn set_preview(&self, id: &str, png: Bytes) -> bool {
        let valid = preview::is_valid(&png);
        let mut state = self.lock();
        let Some(t) = state.transfers.iter_mut().find(|t| t.id == id && valid) else { return false };
        t.preview = Some(png);
        self.push(&mut state);
        true
    }

    pub fn preview(&self, id: &str) -> Option<Bytes> { self.lock().transfers.iter().find(|t| t.id == id)?.preview.clone() }

    /// Убирает законченное из списка одного устройства, у второго оно остаётся.
    /// Идёт или ждёт ответа хоть одна передача, в том числе между чужими устройствами.
    pub fn busy(&self) -> bool { self.lock().transfers.iter().any(|t| !t.status.ended()) }

    pub fn hide(&self, id: &str, device: usize) {
        let mut state = self.lock();
        let Some(t) = state.transfers.iter_mut().find(|t| t.id == id && t.status.ended()) else { return };
        t.hidden.push(device);
        self.push(&mut state);
    }

    // --- HTTP ---

    async fn login(&self, req: Request<Incoming>, ip: IpAddr, known: bool) -> Reply {
        let body = read_json(req, MAX_JSON).await?;
        if known { return Ok(no_content()) }
        let mut state = self.lock();
        let by_token = body.get("token");
        if let Some(token) = by_token {
            if token.as_str() != Some(&state.token) {
                return fail(StatusCode::UNAUTHORIZED, "Этот QR-код уже использован. Отсканируйте новый или введите PIN-код.");
            }
            state.token = random_id();
        } else {
            let now = Instant::now();
            let (count, until) = state.attempts.get(&ip).copied().unwrap_or_default();
            if let Some(left) = until.and_then(|until| until.checked_duration_since(now)).filter(|left| !left.is_zero()) {
                return fail(StatusCode::TOO_MANY_REQUESTS, format!("Слишком много попыток. Подождите, минут: {}.", left.as_secs_f64().div_euclid(60.0) as u64 + 1));
            }
            if body.get("pin").and_then(Value::as_str) != Some(&self.pin) {
                if count + 1 < MAX_ATTEMPTS {
                    state.attempts.insert(ip, (count + 1, None));
                    return fail(StatusCode::UNAUTHORIZED, format!("Неверный PIN-код. Осталось попыток: {}.", MAX_ATTEMPTS - count - 1));
                }
                state.attempts.insert(ip, (0, Some(now + LOCK)));
                return fail(StatusCode::TOO_MANY_REQUESTS, format!("Слишком много попыток. Подождите, минут: {}.", LOCK.as_secs() / 60));
            }
            state.attempts.remove(&ip);
        }
        let secret = random_id();
        let cookie = session(&secret);
        let name = free_name(&state.devices, or(clean(body["name"].as_str().unwrap_or_default(), 40), "Устройство"));
        state.devices.push(Device { secret, id: random_id(), name, tabs: HashMap::new(), seen: Some(unix_now()) });
        self.save(&state);
        drop(state);
        if by_token.is_some() { (self.on_token_used)(self) }
        let mut res = no_content();
        res.headers_mut().insert(header::SET_COOKIE, cookie);
        Ok(res)
    }

    fn events(self: Arc<App>, device: Option<usize>, tab: String) -> Response<Body> {
        const TYPE: &str = "text/event-stream";
        // Ответ 401 браузеры показывают странице как обычный обрыв, поэтому просим войти событием.
        let Some(device) = device else { return reply(StatusCode::OK, TYPE, full("event: login\ndata: 1\n\n")) };
        let (close, closed) = oneshot::channel();
        let mut version = self.version.subscribe();
        version.mark_changed();
        let (connection, cookie) = {
            let mut state = self.lock();
            state.connections += 1;
            let connection = state.connections;
            state.devices[device].seen = Some(unix_now());
            self.save(&state);
            state.devices[device].tabs.insert(tab.clone(), Tab { connection, _close: close });
            self.push(&mut state);
            (connection, session(&state.devices[device].secret))
        };
        let guard = TabGuard { app: self, device, tab, connection };
        // Медленная вкладка ничего не копит: пропущенные состояния ей не нужны, она возьмёт последнее.
        let body = StreamBody::new(stream::unfold((version, closed, guard), |(mut version, mut closed, guard)| async {
            tokio::select! { _ = &mut closed => return None, changed = version.changed() => changed.ok()? }
            let message = format!("data: {}\n\n", serde_json::to_string(&guard.app.view(guard.device)).unwrap());
            Some((Ok(Frame::data(message.into())), (version, closed, guard)))
        }));
        let mut res = reply(StatusCode::OK, TYPE, body.boxed_unsync());
        res.headers_mut().insert(header::SET_COOKIE, cookie); // срок отсчитывается от последнего посещения
        res
    }

    /// Сообщение приходит сразу: согласия не нужно, это только текст на экране.
    pub fn send_text(&self, device: usize, to: &str, text: &str) -> Result<(), Fail> {
        let text = clean_text(text);
        if text.is_empty() { return fail(StatusCode::BAD_REQUEST, "Введите текст") }
        if text.chars().count() > MAX_TEXT { return fail(StatusCode::PAYLOAD_TOO_LARGE, format!("Текст длиннее {MAX_TEXT} знаков. Отправьте его файлом.")) }
        let mut state = self.lock();
        let to = recipient(&state, device, to)?;
        let size = text.len() as u64;
        let done = Transfer { status: Status::Done, text: Some(text), ..Transfer::new(device, to, "", Offer { name: String::new(), size, files: Vec::new() }) };
        state.transfers.push(done);
        self.push(&mut state);
        Ok(())
    }

    /// Предлагает файлы и папки устройству `to`, возвращает номера передач.
    pub fn offer(&self, device: usize, tab: &str, to: &str, mut offers: Vec<Offer>) -> Result<Vec<String>, Fail> {
        for offer in &mut offers {
            if offer.files.len() > MAX_FILES { return fail(StatusCode::PAYLOAD_TOO_LARGE, format!("В папке больше {MAX_FILES} файлов. Упакуйте её в архив.")) }
            for (path, _) in &mut offer.files {
                *path = or(clean_path(path), "file");
                if path.len() > MAX_PATH { return fail(StatusCode::BAD_REQUEST, "Слишком длинный путь к файлу в папке") }
            }
        }
        let mut state = self.lock();
        let to = recipient(&state, device, to)?;
        if !state.devices[device].tabs.contains_key(tab) { return fail(StatusCode::CONFLICT, "Нет связи с сервером, попробуйте ещё раз") }
        let offered: Vec<_> = offers.into_iter().map(|offer| Transfer::new(device, to, tab, offer)).collect();
        let ids = offered.iter().map(|t| t.id.clone()).collect();
        state.transfers.extend(offered);
        self.push(&mut state);
        Ok(ids)
    }

    async fn handle(self: Arc<App>, req: Request<Incoming>, ip: IpAddr, own_ip: IpAddr) -> Reply {
        let path = req.uri().path().to_owned();
        if req.method() == Method::GET {
            let file: Option<(&str, &'static [u8])> = match path.as_str() {
                "/" => Some(("text/html; charset=utf-8", PAGE.as_bytes())),
                "/client.js" => Some(("text/javascript; charset=utf-8", CLIENT)),
                "/style.css" => Some(("text/css; charset=utf-8", STYLE)),
                "/icon.png" => Some(("image/png", ICON)),
                "/icon-home.png" => Some(("image/png", HOME_ICON)),
                _ => None,
            };
            if let Some((content_type, body)) = file {
                let mut res = reply(StatusCode::OK, content_type, full(body));
                // Браузер хранит страницу, чтобы открыть её и при выключенном LanDrop. Устаревшую она заменяет сама, а у файлов с ?v= новое содержимое — новый адрес.
                if path == "/" || req.uri().query().is_some_and(|q| q.starts_with("v=")) {
                    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("max-age=31536000"));
                }
                res.headers_mut().insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_str(&format!("default-src 'self'; img-src 'self' {}; frame-ancestors 'none'", self.address().unwrap_or_default())).unwrap());
                return Ok(res);
            }
        }

        // Чужая страница не должна действовать от имени вошедшего устройства.
        let text = |name| req.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or_default();
        if req.headers().contains_key(header::ORIGIN) && text(header::ORIGIN) != format!("http://{}", text(header::HOST)) {
            return fail(StatusCode::FORBIDDEN, "Запрос с чужой страницы");
        }
        // «landrop» без номера осталась от версий до 1.4.0
        let secrets: Vec<_> = text(header::COOKIE).split(';').filter_map(|c| c.trim().split_once('=')).filter(|(name, _)| name.starts_with("landrop")).map(|(_, secret)| secret).collect();
        let device = self.lock().devices.iter().position(|d| secrets.contains(&d.secret.as_str()));

        let method = req.method().clone();
        match (&method, path.as_str()) {
            (&Method::POST, "/api/login") => return self.login(req, ip, device.is_some()).await,
            // Знакомому устройству адрес не меняем: на новом ему пришлось бы входить заново.
            (&Method::GET, "/api/address") => return Ok(send_json(StatusCode::OK, json!({ "url": self.address().filter(|_| device.is_none()) }))),
            (&Method::GET, "/api/events") => {
                let query = req.uri().query().unwrap_or_default();
                let tab = form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k == "tab").map(|(_, v)| v.into_owned());
                return Ok(self.events(device, tab.unwrap_or_default()));
            }
            _ => {}
        }
        let parts: Vec<_> = path.split('/').collect();
        if let ["", "api", "transfers", id, key, action] = parts[..] {
            let valid = self.lock().transfers.iter().any(|t| t.id == id && t.key.as_deref() == Some(key));
            match (&method, action) {
                // Сначала страница: в пустом окне загрузка у iPhone не начинается.
                (&Method::GET, "open") if valid => return Ok(reply(StatusCode::OK, "text/html; charset=utf-8", full(WINDOW))),
                (&Method::GET, "download") if valid => return self.download(id.to_owned()).await,
                _ => {}
            }
        }
        let Some(device) = device else { return fail(StatusCode::UNAUTHORIZED, "Нужно войти заново") };
        match (&method, path.as_str()) {
            (&Method::POST, "/api/name") => {
                self.rename(device, read_json(req, MAX_JSON).await?["name"].as_str().unwrap_or_default());
                return Ok(no_content());
            }
            (&Method::POST, "/api/text") => {
                let body = read_json(req, MAX_JSON).await?;
                let text = |key: &str| body[key].as_str().unwrap_or_default();
                self.send_text(device, text("to"), text("text"))?;
                return Ok(no_content());
            }
            (&Method::POST, "/api/transfers") => {
                let body = read_json(req, MAX_LIST).await?;
                let text = |key: &str| body[key].as_str().unwrap_or_default();
                let files: Option<Vec<_>> = body["files"].as_array().and_then(|files| files.iter().map(parse_offer).collect());
                let Some(files) = files else { return fail(StatusCode::BAD_REQUEST, "Некорректный список файлов") };
                return Ok(send_json(StatusCode::OK, json!({ "ids": self.offer(device, text("tab"), text("to"), files)? })));
            }
            _ => {}
        }

        let not_found = || fail(StatusCode::NOT_FOUND, "Не найдено");
        let Some((id, action)) = path.strip_prefix("/api/transfers/").and_then(|rest| rest.split_once('/')) else { return not_found() };
        let role = self.lock().transfers.iter().find(|t| t.id == id).map(|t| (t.from == device, t.to == device));
        let id = id.to_owned();
        match (&method, action, role) {
            (&Method::GET, "download", Some((_, true))) => self.download(id).await,
            // Окно с кнопкой закрытия iPhone открывает только для другого адреса: с имени уводим на цифры, с цифр — на имя.
            (&Method::GET, "window", Some((_, true))) => {
                let host = text(header::HOST);
                let (name, port) = host.rsplit_once(':').unwrap_or((host, "80"));
                let numeric = name.parse::<IpAddr>().is_ok();
                let origin = if numeric { self.address().unwrap_or_default() } else { format!("http://{}", SocketAddr::new(own_ip, port.parse().unwrap_or(80))) };
                let key = random_id();
                let location = format!("{origin}/api/transfers/{id}/{key}/open");
                if let Some(t) = self.lock().transfers.iter_mut().find(|t| t.id == id) { t.key = Some(key) }
                let mut res = reply(StatusCode::FOUND, "text/plain", full(""));
                res.headers_mut().insert(header::LOCATION, HeaderValue::try_from(location).unwrap());
                Ok(res)
            }
            (&Method::PUT, "upload", Some((true, _))) => {
                let length = match req.headers().get(header::CONTENT_LENGTH) {
                    _ if req.headers().contains_key(header::TRANSFER_ENCODING) => None,
                    Some(value) => value.to_str().ok().and_then(|v| v.parse().ok()),
                    None => Some(0),
                };
                self.upload(id, length, req.into_body()).await?;
                Ok(no_content())
            }
            (&Method::PUT, "preview", Some((true, _))) => {
                let Ok(png) = Limited::new(req.into_body(), preview::MAX_BYTES).collect().await else { return fail(StatusCode::PAYLOAD_TOO_LARGE, "Слишком большая миниатюра") };
                if !self.set_preview(&id, png.to_bytes()) { return fail(StatusCode::BAD_REQUEST, "Некорректная миниатюра") }
                Ok(no_content())
            }
            (&Method::GET, "preview", Some((true, _) | (_, true))) => match self.preview(&id) {
                Some(png) => Ok(reply(StatusCode::OK, "image/png", full(png))),
                None => not_found(),
            },
            (&Method::POST, "hide", Some((true, _) | (_, true))) => {
                self.hide(&id, device);
                Ok(no_content())
            }
            (&Method::POST, "cancel", Some((is_sender, is_receiver))) if is_sender || is_receiver => {
                let body = read_json(req, MAX_JSON).await?;
                self.cancel(&id, is_receiver, body["unreadable"].as_bool() == Some(true));
                Ok(no_content())
            }
            _ => not_found(),
        }
    }

    async fn respond(self: Arc<App>, req: Request<Incoming>, ip: IpAddr, own_ip: IpAddr) -> Result<Response<Body>, &'static str> {
        let mut res = match self.handle(req, ip, own_ip).await {
            Ok(res) => res,
            Err(Fail::Abort) => return Err("соединение разорвано"),
            Err(Fail::Http(status, message)) => {
                let mut res = send_json(status, json!({ "error": message }));
                // Закрываем соединение, чтобы не дочитывать тело, которое никому не нужно.
                res.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("close"));
                res
            }
        };
        res.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        Ok(res)
    }

    pub async fn serve(self: Arc<App>, listener: TcpListener) {
        let app = self.clone();
        tokio::spawn(async move {
            loop {
                sleep(Duration::from_millis(500)).await;
                app.tick();
                app.forget_ended();
            }
        });
        // Keep-alive замечает устройство, пропавшее из сети без закрытия соединения.
        let keepalive = socket2::TcpKeepalive::new().with_time(Duration::from_secs(10)).with_interval(Duration::from_secs(1)).with_retries(10);
        loop {
            let (socket, address): (_, SocketAddr) = match listener.accept().await {
                Ok(accepted) => accepted,
                // Например, кончились файловые дескрипторы: ждём, пока освободятся.
                Err(_) => { sleep(Duration::from_millis(100)).await; continue }
            };
            let _ = socket2::SockRef::from(&socket).set_tcp_keepalive(&keepalive);
            let _ = socket.set_nodelay(true);
            let own_ip = socket.local_addr().map_or(address.ip(), |a| a.ip().to_canonical());
            let app = self.clone();
            let service = hyper::service::service_fn(move |req| app.clone().respond(req, address.ip(), own_ip));
            tokio::spawn(async move {
                // Ошибка здесь — обрыв соединения, его уже обработали стражи передач и вкладок.
                let _ = hyper::server::conn::http1::Builder::new().timer(TokioTimer::new()).serve_connection(TokioIo::new(socket), service).await;
            });
        }
    }
}
