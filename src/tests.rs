//! Настоящий сервер и устройства, которые ведут себя как страница в браузере: всё идёт по HTTP.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{Stream, StreamExt, stream};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::{HeaderMap, Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use unicode_normalization::UnicodeNormalization;

use crate::server::{App, Options};

const MB: u64 = 1024 * 1024;
const MAX_SAFE: u64 = (1 << 53) - 1;
type Body = UnsyncBoxBody<Bytes, std::io::Error>;

/// Задача, которая прекращается вместе со своим владельцем: так обрывается соединение.
struct Task<T>(JoinHandle<T>);
impl<T> Drop for Task<T> {
    fn drop(&mut self) { self.0.abort() }
}

#[derive(Clone)]
struct Server { app: Arc<App>, port: u16 }

async fn start(change: impl FnOnce(&mut Options)) -> Server {
    let mut options = Options { grace: Duration::from_secs(10), answer: Duration::from_secs(30), stall: Duration::from_secs(120), devices: None };
    change(&mut options);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = App::new(options, |_| {});
    tokio::spawn(app.clone().serve(listener));
    Server { app, port }
}

fn full(body: impl Into<Bytes>) -> Body { Full::new(body.into()).map_err(|e| match e {}).boxed_unsync() }

fn streamed(chunks: impl Stream<Item = Bytes> + Send + 'static) -> Body { StreamBody::new(chunks.map(|chunk| Ok(Frame::data(chunk)))).boxed_unsync() }

struct Reply { status: u16, headers: HeaderMap, body: Bytes }

impl Server {
    /// None — соединение оборвалось до ответа.
    async fn open(&self, method: &str, path: &str, headers: &[(&str, &str)], body: Body) -> Option<(Response<Incoming>, Task<()>)> {
        let stream = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.unwrap();
        let connection = Task(tokio::spawn(async { let _ = connection.await; }));
        let mut request = Request::builder().method(method).uri(path).header("Host", format!("127.0.0.1:{}", self.port));
        for (name, value) in headers { request = request.header(*name, *value) }
        let response = sender.send_request(request.body(body).unwrap()).await.ok()?;
        Some((response, connection))
    }

    async fn call(&self, method: &str, path: &str, headers: &[(&str, &str)], body: impl Into<Bytes>) -> Reply {
        let (response, _connection) = self.open(method, path, headers, full(body)).await.expect("нет ответа");
        let (parts, body) = response.into_parts();
        Reply { status: parts.status.as_u16(), headers: parts.headers, body: body.collect().await.unwrap().to_bytes() }
    }

    async fn login(&self, body: Value) -> Reply { self.call("POST", "/api/login", &[], body.to_string()).await }

    async fn join(&self, name: &str) -> Device {
        let reply = self.login(json!({ "pin": self.app.pin, "name": name })).await;
        assert_eq!(reply.status, 204);
        let cookie = reply.headers["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
        let mut device = Device { server: self.clone(), cookie, state: watch::Sender::new(Value::Null), events: None };
        device.open_tab().await;
        device
    }
}

/// Устройство с одной открытой вкладкой.
struct Device { server: Server, cookie: String, state: watch::Sender<Value>, events: Option<Task<()>> }

impl Device {
    async fn open_tab(&mut self) {
        self.state = watch::Sender::new(Value::Null); // новый канал: прежняя вкладка ещё может дописать своё в старый
        let (server, cookie, state) = (self.server.clone(), self.cookie.clone(), self.state.clone());
        self.events = Some(Task(tokio::spawn(async move {
            let (mut response, _connection) = server.open("GET", "/api/events?tab=t", &[("Cookie", &cookie)], full("")).await.unwrap();
            let mut buffer = Vec::new();
            while let Some(Ok(frame)) = response.frame().await {
                buffer.extend_from_slice(&frame.into_data().unwrap_or_default());
                while let Some(end) = buffer.windows(2).position(|w| w == b"\n\n") {
                    let message: Vec<u8> = buffer.drain(..end + 2).collect();
                    state.send_replace(serde_json::from_slice(&message["data: ".len()..]).unwrap());
                }
            }
        })));
        self.until(|s| !s.is_null()).await;
    }

    fn close_tab(&mut self) { self.events = None }

    async fn until(&self, done: impl Fn(&Value) -> bool) -> Value {
        let mut state = self.state.subscribe();
        let found = timeout(Duration::from_secs(15), state.wait_for(|s| done(s))).await.map(|s| s.unwrap().clone());
        found.unwrap_or_else(|_| panic!("не дождались: {}", *self.state.borrow()))
    }

    async fn status(&self, id: &str, status: &str) -> Value {
        let find = |s: &Value| s["transfers"].as_array().and_then(|list| list.iter().find(|t| t["id"] == id && t["status"] == status).cloned());
        find(&self.until(|s| find(s).is_some()).await).unwrap()
    }

    async fn post(&self, path: &str, body: Value) -> Reply { self.server.call("POST", path, &[("Cookie", &self.cookie)], body.to_string()).await }

    async fn offer(&self, to: &Device, name: &str, size: u64) -> String {
        let to = to.state.borrow()["me"]["id"].clone();
        let reply = self.post("/api/transfers", json!({ "to": to, "tab": "t", "files": [{ "name": name, "size": size }] })).await;
        assert_eq!(reply.status, 200);
        serde_json::from_slice::<Value>(&reply.body).unwrap()["ids"][0].as_str().unwrap().into()
    }

    fn accept(&self, id: &str) -> Task<Option<(Response<Incoming>, Task<()>)>> {
        let (server, cookie, path) = (self.server.clone(), self.cookie.clone(), format!("/api/transfers/{id}/download"));
        Task(tokio::spawn(async move { server.open("GET", &path, &[("Cookie", &cookie)], full("")).await }))
    }

    /// Возвращает код ответа или None, если соединение оборвалось.
    fn upload(&self, id: &str, body: Body, size: u64) -> Task<Option<u16>> {
        let (server, cookie, path) = (self.server.clone(), self.cookie.clone(), format!("/api/transfers/{id}/upload"));
        Task(tokio::spawn(async move {
            let (response, _connection) = server.open("PUT", &path, &[("Cookie", &cookie), ("Content-Length", &size.to_string())], body).await?;
            Some(response.status().as_u16())
        }))
    }

    async fn cancel(&self, id: &str) -> u16 { self.post(&format!("/api/transfers/{id}/cancel"), json!({})).await.status }
}

async fn finish<T>(task: &mut Task<T>) -> T { timeout(Duration::from_secs(60), &mut task.0).await.expect("не дождались").unwrap() }

async fn pair(change: impl FnOnce(&mut Options)) -> (Server, Device, Device) {
    let server = start(change).await;
    let (sender, receiver) = (server.join("Ноутбук").await, server.join("Телефон").await);
    (server, sender, receiver)
}

/// Передача, которая сама не закончится. Последнее значение завершается с true, если загрузка оборвалась ошибкой.
async fn start_endless(sender: &Device, receiver: &Device) -> (String, Task<Option<u16>>, Task<bool>) {
    let size = 10_000 * MB;
    let id = sender.offer(receiver, "big.bin", size).await;
    receiver.status(&id, "offered").await;
    let mut download = receiver.accept(&id);
    sender.status(&id, "waiting").await;
    let upload = sender.upload(&id, streamed(stream::repeat(Bytes::from(vec![0; 64 * 1024]))), size);
    let (mut response, connection) = finish(&mut download).await.unwrap();
    let broken = Task(tokio::spawn(async move {
        let _connection = connection;
        while let Some(frame) = response.frame().await { if frame.is_err() { return true } }
        false
    }));
    receiver.until(|s| s["transfers"].as_array().unwrap().iter().any(|t| t["id"] == id && t["sent"].as_u64() > Some(MB) && t["speed"].as_u64() > Some(0))).await;
    (id, upload, broken)
}

#[tokio::test(flavor = "multi_thread")]
async fn file_arrives_intact_with_its_name_and_progress() {
    let (_, sender, receiver) = pair(|_| {}).await;
    let data: Vec<u8> = (0..5 * MB as u32 + 123).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    let (size, name) = (data.len() as u64, "Отчёт \"2026\" 100% (it's) #1;ё🙂.pdf");
    let id = sender.offer(&receiver, &name.nfd().collect::<String>(), size).await; // так имена присылает iOS
    let offered = receiver.status(&id, "offered").await;
    assert_eq!((&offered["name"], &offered["size"], &offered["peer"]), (&json!(name), &json!(size), &json!("Ноутбук")));

    let mut download = receiver.accept(&id);
    sender.status(&id, "waiting").await;
    let mut upload = sender.upload(&id, full(data.clone()), size);
    let (response, _connection) = finish(&mut download).await.unwrap();
    assert_eq!(response.headers()["content-length"], size.to_string().as_str());
    let disposition = response.headers()["content-disposition"].to_str().unwrap().to_owned(); // to_str пропускает только ASCII
    let (ascii, utf8) = disposition.strip_prefix("attachment; filename=\"").unwrap().split_once("\"; filename*=UTF-8''").unwrap();
    assert!(!ascii.is_empty() && !ascii.contains(['"', '\\']));
    assert!(utf8.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.%~!-".contains(&b)));
    assert_eq!(form_urlencoded::parse(utf8.as_bytes()).next().unwrap().0, name);
    assert!(response.into_body().collect().await.unwrap().to_bytes() == data);
    assert_eq!(finish(&mut upload).await, Some(204));
    for device in [&sender, &receiver] { assert_eq!(device.status(&id, "done").await["sent"], size) }
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_file() {
    let (_, sender, receiver) = pair(|_| {}).await;
    let id = sender.offer(&receiver, "пусто.txt", 0).await;
    let mut download = receiver.accept(&id);
    sender.status(&id, "waiting").await;
    let _upload = sender.upload(&id, full(""), 0);
    let (response, _connection) = finish(&mut download).await.unwrap();
    assert_eq!(response.headers()["content-length"], "0");
    assert!(response.into_body().collect().await.unwrap().to_bytes().is_empty());
    sender.status(&id, "done").await;
}

/// Память этого процесса, МБ. На Windows не измеряется: там остаётся проверка, что отправитель ждёт.
fn memory() -> u64 {
    let ps = std::process::Command::new("ps").args(["-o", "rss=", "-p", &std::process::id().to_string()]).output();
    ps.ok().and_then(|out| String::from_utf8(out.stdout).ok()?.trim().parse::<u64>().ok()).unwrap_or(0) / 1024
}

#[tokio::test(flavor = "multi_thread")]
async fn folder_reaches_a_browser_as_a_zip() {
    let (_, sender, receiver) = pair(|_| {}).await;
    let files = [("фото/1.jpg", vec![1u8; 300_000]), ("../../побег.txt", b"x".to_vec()), ("пусто", Vec::new()), ("фото/2.jpg", vec![2; 200_000])];
    let list: Vec<_> = files.iter().map(|(name, data)| json!({ "name": name, "size": data.len() })).collect();
    let to = receiver.state.borrow()["me"]["id"].clone();
    let reply = sender.post("/api/transfers", json!({ "to": to, "tab": "t", "files": [{ "name": "Отпуск", "files": list }] })).await;
    let id = serde_json::from_slice::<Value>(&reply.body).unwrap()["ids"][0].as_str().unwrap().to_owned();
    let body: Vec<u8> = files.iter().flat_map(|f| f.1.clone()).collect();
    assert_eq!(receiver.status(&id, "offered").await["files"], 4);
    let mut download = receiver.accept(&id);
    sender.status(&id, "waiting").await;
    let size = body.len() as u64;
    // Границы кусков не совпадают с границами файлов.
    let mut upload = sender.upload(&id, streamed(stream::iter(body.chunks(77_777).map(Bytes::copy_from_slice).collect::<Vec<_>>())), size);
    let (response, _connection) = finish(&mut download).await.unwrap();
    assert!(response.headers()["content-disposition"].to_str().unwrap().contains(".zip"));
    let length: usize = response.headers()["content-length"].to_str().unwrap().parse().unwrap();
    let archive = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!((archive.len(), finish(&mut upload).await), (length, Some(204)));
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(archive)).unwrap();
    for (i, name) in ["фото/1.jpg", "_/_/побег.txt", "пусто", "фото/2.jpg"].iter().enumerate() {
        let mut file = archive.by_index(i).unwrap();
        assert_eq!(file.name().unwrap(), *name);
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut data).unwrap(); // заодно сверяет контрольную сумму
        assert!(data == files[i].1);
    }
    receiver.status(&id, "done").await;

    // Пустой список и размеры, которые не складываются, не принимаются.
    for bad in [json!([]), json!([{ "name": "a", "size": MAX_SAFE }, { "name": "b", "size": MAX_SAFE }])] {
        assert_eq!(sender.post("/api/transfers", json!({ "to": to, "tab": "t", "files": [{ "name": "x", "files": bad }] })).await.status, 400);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn text_arrives_at_once_and_only_to_its_recipient() {
    let (server, sender, receiver) = pair(|_| {}).await;
    let other = server.join("Третий").await;
    let to = receiver.state.borrow()["me"]["id"].clone();
    let send = |text: String| sender.post("/api/text", json!({ "to": to, "text": text }));
    assert_eq!(send("  Код: 42\r\n\tдва\u{202e}  ".into()).await.status, 204);
    let state = receiver.until(|s| s["transfers"][0]["text"].is_string()).await;
    assert_eq!(state["transfers"][0]["text"], "Код: 42\n\tдва");
    assert_eq!((&state["transfers"][0]["status"], &state["transfers"][0]["incoming"]), (&json!("done"), &json!(true)));
    assert_eq!(other.state.borrow()["transfers"], json!([]));
    // Убрал один — у второго осталось. Чужой не может.
    let hide = format!("/api/transfers/{}/hide", state["transfers"][0]["id"].as_str().unwrap());
    assert_eq!(other.post(&hide, json!({})).await.status, 404);
    assert_eq!(receiver.post(&hide, json!({})).await.status, 204);
    receiver.until(|s| s["transfers"] == json!([])).await;
    assert_eq!(sender.state.borrow()["transfers"].as_array().unwrap().len(), 1);
    assert_eq!(send(" \n ".into()).await.status, 400);
    assert_eq!(send("я".repeat(10_000)).await.status, 204);
    assert_eq!(send("я".repeat(10_001)).await.status, 413);
}

#[tokio::test(flavor = "multi_thread")]
async fn known_device_survives_a_restart_until_forgotten() {
    let folder = std::env::temp_dir().join(format!("landrop-devices-{}", std::process::id()));
    let path = folder.join("devices.json");
    let options = |path: &std::path::Path| { let path = path.to_owned(); move |o: &mut Options| o.devices = Some(path) };
    let first = start(options(&path)).await;
    let mut device = first.join("Телефон").await;
    assert_eq!(device.post("/api/name", json!({ "name": "Телефон Алисы" })).await.status, 204);
    #[cfg(unix)]
    assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&path).unwrap().permissions()) & 0o777, 0o600);

    // Новый сервер с тем же файлом: входить не нужно.
    let second = start(options(&path)).await;
    device.server = second.clone();
    device.open_tab().await;
    let me = device.until(|s| s["me"]["name"] == "Телефон Алисы").await["me"]["id"].as_str().unwrap().to_owned();
    assert_eq!(second.app.known().iter().map(|(d, online)| (d.name.as_str(), *online)).collect::<Vec<_>>(), [("Телефон Алисы", true)]);

    let sender = second.join("Ноутбук").await;
    let id = sender.offer(&device, "a.bin", 10).await;
    second.app.forget(&me);
    assert_eq!(sender.status(&id, "failed").await["reason"], "Устройство отключено");
    assert_eq!(device.post("/api/name", json!({ "name": "x" })).await.status, 401);
    let third = start(options(&path)).await;
    assert_eq!(third.app.known().iter().map(|(d, _)| d.name.as_str()).collect::<Vec<_>>(), ["Ноутбук"]);

    // Давно не заходило — забывается само.
    std::fs::write(&path, r#"[{"secret":"s","name":"старый","seen":1}]"#).unwrap();
    assert!(start(options(&path)).await.app.known().is_empty());
    std::fs::remove_dir_all(folder).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn big_file_streams_without_filling_memory() {
    const BLOCKS: u64 = 1200;
    let (_, sender, receiver) = pair(|_| {}).await;
    // Блоки различаются номером в начале, поэтому перестановка или потеря заметна.
    let block = |i: u64| { let mut block: Vec<u8> = (0..MB as u32).map(|n| (n * 31 % 251) as u8).collect(); block[..8].copy_from_slice(&i.to_le_bytes()); block };
    let pattern = block(0);
    let source = { let pattern = pattern.clone(); stream::iter((0..BLOCKS).map(move |i| { let mut block = pattern.clone(); block[..8].copy_from_slice(&i.to_le_bytes()); block.into() })) };

    let id = sender.offer(&receiver, "big.iso", BLOCKS * MB).await;
    let mut download = receiver.accept(&id);
    sender.status(&id, "waiting").await;
    let before = memory();
    let _upload = sender.upload(&id, streamed(source), BLOCKS * MB);
    let (mut response, _connection) = finish(&mut download).await.unwrap();

    sleep(Duration::from_millis(2500)).await; // получатель не читает: сервер должен остановить отправителя
    let paused = sender.status(&id, "active").await["sent"].as_u64().unwrap();
    assert!(paused < 32 * MB, "без чтения получателем принято {} МБ", paused / MB);

    let (mut received, mut peak) = (0u64, before);
    while let Some(frame) = response.frame().await {
        let mut chunk = &frame.unwrap().into_data().unwrap()[..];
        while !chunk.is_empty() {
            let (number, at) = (received / MB, (received % MB) as usize);
            let (part, rest) = chunk.split_at(chunk.len().min(MB as usize - at));
            let head = part.len().min(8usize.saturating_sub(at));
            assert!(part[..head] == number.to_le_bytes()[at.min(8)..at.min(8) + head] && part[head..] == pattern[at + head..at + part.len()], "блок {number} испорчен");
            received += part.len() as u64;
            if received % (50 * MB) == 0 { peak = peak.max(memory()) }
            chunk = rest;
        }
    }
    assert_eq!(received, BLOCKS * MB);
    println!("память: {before} МБ до, {peak} МБ в пике; на паузе принято {} МБ", paused / MB);
    assert!(peak - before < 150, "память выросла на {} МБ", peak - before);
    sender.status(&id, "done").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn receiver_declines() {
    let (_, sender, receiver) = pair(|_| {}).await;
    let id = sender.offer(&receiver, "a.txt", 3).await;
    assert_eq!(receiver.cancel(&id).await, 204);
    sender.status(&id, "rejected").await;
    assert_eq!(finish(&mut receiver.accept(&id)).await.unwrap().0.status(), 409);
}

#[tokio::test(flavor = "multi_thread")]
async fn either_side_cancels_midway() {
    for (by_sender, reason) in [(true, "Отменено отправителем"), (false, "Отменено получателем")] {
        let (_, sender, receiver) = pair(|_| {}).await;
        let (id, _upload, mut broken) = start_endless(&sender, &receiver).await;
        (if by_sender { &sender } else { &receiver }).cancel(&id).await;
        assert_eq!(sender.status(&id, "canceled").await["reason"], reason);
        receiver.status(&id, "canceled").await;
        assert!(finish(&mut broken).await, "недокачанный файл не должен выглядеть целым");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sender_disconnects() {
    let (_, sender, receiver) = pair(|_| {}).await;
    let (id, upload, mut broken) = start_endless(&sender, &receiver).await;
    drop(upload);
    assert_eq!(receiver.status(&id, "failed").await["reason"], "Связь с отправителем прервалась");
    assert!(finish(&mut broken).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn receiver_disconnects() {
    let (_, sender, receiver) = pair(|_| {}).await;
    let (id, mut upload, download) = start_endless(&sender, &receiver).await;
    drop(download);
    assert_eq!(sender.status(&id, "failed").await["reason"], "Загрузка прервана на стороне получателя");
    assert_ne!(finish(&mut upload).await, Some(204));
}

#[tokio::test(flavor = "multi_thread")]
async fn connection_hangs_without_closing() {
    let (_, sender, receiver) = pair(|o| o.stall = Duration::from_millis(1500)).await;
    let id = sender.offer(&receiver, "a.bin", MB).await;
    let _download = receiver.accept(&id);
    sender.status(&id, "waiting").await;
    let _upload = sender.upload(&id, streamed(stream::iter([Bytes::from("x")]).chain(stream::pending())), MB);
    assert_eq!(receiver.status(&id, "failed").await["reason"], "Передача остановилась: нет связи");
}

#[tokio::test(flavor = "multi_thread")]
async fn paused_transfer_names_who_it_waits_for() {
    let (_, sender, receiver) = pair(|_| {}).await;
    let mut parts = Vec::new();
    for name in ["молчит отправитель", "не читает получатель"] {
        let size = 1000 * MB;
        let id = sender.offer(&receiver, name, size).await;
        let mut download = receiver.accept(&id);
        sender.status(&id, "waiting").await;
        // Первый присылает 1 МБ и замолкает, второй шлёт без остановки.
        let limit = if parts.is_empty() { 16 } else { usize::MAX };
        let chunks = stream::repeat(Bytes::from(vec![0; 64 * 1024])).take(limit).chain(stream::pending());
        let upload = sender.upload(&id, streamed(chunks), size);
        parts.push((id, finish(&mut download).await.unwrap(), upload));
    }
    let (first, second) = (parts[0].0.clone(), parts[1].0.clone());
    // Первого получателя читаем, второго нет.
    let (_, (mut response, _connection), _upload) = parts.remove(0);
    let _reading = Task(tokio::spawn(async move { while let Some(Ok(_)) = response.frame().await {} }));
    let paused = |id: String, text: &'static str| move |s: &Value| s["transfers"].as_array().unwrap().iter().any(|t| t["id"] == id && t["paused"] == text && t["speed"] == 0);
    sender.until(paused(first, "Передача стоит: ждём отправителя")).await;
    receiver.until(paused(second.clone(), "Передача стоит: ждём получателя")).await;

    // Получатель ожил: снова скорость.
    let (_, (mut response, _connection), _upload) = parts.remove(0);
    let _reading = Task(tokio::spawn(async move { while let Some(Ok(_)) = response.frame().await { sleep(Duration::from_millis(5)).await } }));
    receiver.until(|s| s["transfers"].as_array().unwrap().iter().any(|t| t["id"] == second && t["paused"].is_null() && t["speed"].as_u64() > Some(0))).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sender_never_starts() {
    let (_, sender, receiver) = pair(|o| o.answer = Duration::from_millis(300)).await;
    let id = sender.offer(&receiver, "a.bin", MB).await;
    let _download = receiver.accept(&id);
    assert_eq!(receiver.status(&id, "failed").await["reason"], "Отправитель не ответил");
}

#[tokio::test(flavor = "multi_thread")]
async fn closed_tab_removes_device_and_its_offers() {
    let (server, mut sender, mut receiver) = pair(|o| o.grace = Duration::from_millis(300)).await;
    let third = server.join("Планшет").await;
    let id = sender.offer(&receiver, "a.txt", 3).await;
    sender.close_tab();
    assert_eq!(receiver.status(&id, "failed").await["reason"], "Отправитель отключился");
    let devices = receiver.state.borrow()["devices"].clone();
    assert_eq!((devices.as_array().unwrap().len(), &devices[0]["name"]), (1, &json!("Планшет")));

    let id = third.offer(&receiver, "b.txt", 3).await;
    receiver.close_tab();
    assert_eq!(third.status(&id, "failed").await["reason"], "Получатель отключился");
}

#[tokio::test(flavor = "multi_thread")]
async fn tab_returns_after_a_short_break() {
    let (_, mut sender, receiver) = pair(|o| o.grace = Duration::from_secs(1)).await;
    let id = sender.offer(&receiver, "a.txt", 3).await;
    sender.close_tab();
    receiver.until(|s| s["devices"] == json!([])).await;
    sender.open_tab().await;
    sleep(Duration::from_millis(1300)).await;
    let mut download = receiver.accept(&id);
    sender.status(&id, "waiting").await;
    let _upload = sender.upload(&id, full("abc"), 3);
    let (response, _connection) = finish(&mut download).await.unwrap();
    assert_eq!(response.into_body().collect().await.unwrap().to_bytes(), "abc");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_receiver_downloads_and_only_once() {
    let (server, sender, receiver) = pair(|_| {}).await;
    let stranger = server.join("Чужой").await;
    let id = sender.offer(&receiver, "secret.txt", 3).await;
    assert!(id.len() >= 22);
    let path = format!("/api/transfers/{id}/download");
    assert_eq!(server.call("GET", &path, &[], "").await.status, 401);
    for device in [&stranger, &sender] { assert_eq!(server.call("GET", &path, &[("Cookie", &device.cookie)], "").await.status, 404) }
    assert_eq!(stranger.cancel(&id).await, 404);
    assert_eq!(stranger.state.borrow()["transfers"], json!([]));
    let _download = receiver.accept(&id);
    sender.status(&id, "waiting").await;
    assert_eq!(server.call("GET", &path, &[("Cookie", &receiver.cookie)], "").await.status, 409);
    assert_eq!(server.call("PUT", &format!("/api/transfers/{id}/upload"), &[("Cookie", &stranger.cookie)], "").await.status, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn size_differs_from_declared() {
    let (_, sender, receiver) = pair(|_| {}).await;
    let id = sender.offer(&receiver, "a.txt", 3).await;
    let _download = receiver.accept(&id);
    sender.status(&id, "waiting").await;
    let _upload = sender.upload(&id, full("abcd"), 4);
    assert_eq!(receiver.status(&id, "failed").await["reason"], "Файл изменился после выбора");
}

#[tokio::test(flavor = "multi_thread")]
async fn rename_reaches_everyone_without_control_characters() {
    let (_, sender, receiver) = pair(|_| {}).await;
    sender.post("/api/name", json!({ "name": " Мой\u{202e}\n <b>ноут</b> " })).await;
    receiver.until(|s| s["devices"][0]["name"] == "Мой <b>ноут</b>").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn same_names_get_numbers() {
    let server = start(|_| {}).await;
    server.app.add_host("Linux");
    let mut names = Vec::new();
    for name in ["Linux", "iPhone", "iPhone", "iPhone"] {
        let device = server.join(name).await;
        device.until(|s| s["me"]["name"].is_string()).await;
        names.push(device.state.borrow()["me"]["name"].as_str().unwrap().to_owned());
    }
    assert_eq!(names, ["Linux 2", "iPhone", "iPhone 2", "iPhone 3"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_pin_locks_even_the_right_one() {
    let server = start(|_| {}).await;
    let wrong = if server.app.pin == "000000" { "000001" } else { "000000" };
    for expected in [401, 401, 401, 401, 429] { assert_eq!(server.login(json!({ "pin": wrong })).await.status, expected) }
    let locked = server.login(json!({ "pin": server.app.pin })).await;
    assert_eq!(locked.status, 429);
    assert!(!locked.headers.contains_key("set-cookie"));
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_works_without_login_or_from_another_site() {
    let (server, sender, _receiver) = pair(|_| {}).await;
    assert_eq!(server.call("POST", "/api/transfers", &[], "{}").await.status, 401);
    assert_eq!(server.call("GET", "/api/events", &[], "").await.body, "event: login\ndata: 1\n\n");
    let foreign = server.call("POST", "/api/name", &[("Cookie", &sender.cookie), ("Origin", "http://evil.test")], r#"{"name":"x"}"#).await;
    assert_eq!(foreign.status, 403);
}

#[tokio::test(flavor = "multi_thread")]
async fn qr_token_works_once() {
    let server = start(|_| {}).await;
    let token = server.app.token();
    for expected in [204, 401] { assert_eq!(server.login(json!({ "token": token })).await.status, expected) }
    assert_eq!(server.login(json!({ "token": server.app.token() })).await.status, 204);
}

/// PNG: настоящая сигнатура и размеры, остальное сервер не разбирает.
fn png(width: u32, height: u32) -> Vec<u8> { [b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR", &width.to_be_bytes()[..], &height.to_be_bytes(), &[0; 100]].concat() }

#[tokio::test(flavor = "multi_thread")]
async fn preview_is_seen_by_the_two_sides_only() {
    let (server, sender, receiver) = pair(|_| {}).await;
    let stranger = server.join("Чужой").await;
    let id = sender.offer(&receiver, "a.jpg", 5).await;
    let path = format!("/api/transfers/{id}/preview");
    let put = |device: &Device, body: Vec<u8>| { let (server, cookie, path) = (server.clone(), device.cookie.clone(), path.clone()); async move { server.call("PUT", &path, &[("Cookie", &cookie)], body).await.status } };
    let get = |device: &Device| { let (server, cookie, path) = (server.clone(), device.cookie.clone(), path.clone()); async move { server.call("GET", &path, &[("Cookie", &cookie)], "").await } };
    assert_eq!(get(&receiver).await.status, 404);
    assert_eq!(put(&receiver, png(128, 128)).await, 404);
    for bad in [png(60_000, 60_000), png(0, 5), b"<svg onload=alert(1)>".to_vec(), png(128, 128)[..20].to_vec()] { assert_eq!(put(&sender, bad).await, 400) }
    assert_eq!(put(&sender, vec![0; 200_000]).await, 413);
    assert_eq!(put(&sender, png(128, 128)).await, 204);
    receiver.until(|s| s["transfers"][0]["preview"] == true).await;
    let got = get(&receiver).await;
    assert_eq!((got.status, got.headers["content-type"].to_str().unwrap(), got.body.to_vec()), (200, "image/png", png(128, 128)));
    assert_eq!(get(&stranger).await.status, 404);
}

/// Страница с экрана «Домой» на iPhone: окно открывается по другому адресу, где устройство не вошло.
#[tokio::test(flavor = "multi_thread")]
async fn download_window_works_without_login_but_only_with_its_key() {
    let (server, sender, mut receiver) = pair(|o| o.grace = Duration::from_millis(100)).await;
    let id = sender.offer(&receiver, "a.txt", 2).await;
    let next = sender.offer(&receiver, "b.txt", 2).await;
    receiver.status(&id, "offered").await;
    let window = format!("/api/transfers/{id}/window");
    assert_eq!(server.call("GET", &window, &[], "").await.status, 401);
    assert_eq!(server.call("GET", &window, &[("Cookie", &sender.cookie)], "").await.status, 404);
    assert_eq!(server.call("GET", &format!("/api/transfers/{id}/x/download"), &[], "").await.status, 401);

    server.app.set_address(Some("http://landrop.local:8000".into()), None);
    let reply = server.call("GET", &window, &[("Cookie", &receiver.cookie)], "").await;
    let page = reply.headers["location"].to_str().unwrap().strip_prefix("http://landrop.local:8000").unwrap().to_owned();
    assert_eq!((reply.status, server.call("GET", &page, &[], "").await.status), (302, 200));

    let path = page.replace("/open", "/download");
    let mut download = { let (server, path) = (server.clone(), path.clone()); Task(tokio::spawn(async move { server.call("GET", &path, &[], "").await })) };
    sender.status(&id, "waiting").await;
    let _upload = sender.upload(&id, full("ok"), 2);
    assert_eq!(finish(&mut download).await.body, "ok");
    receiver.status(&id, "done").await;
    assert_eq!(server.call("GET", &path, &[], "").await.status, 409);

    // Пока iPhone показывает файл, страница под ним спит. Остальные файлы должны её дождаться.
    receiver.close_tab();
    sleep(Duration::from_millis(500)).await;
    receiver.open_tab().await;
    receiver.status(&next, "offered").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn accepted_file_waits_while_the_sender_is_busy_with_another() {
    let (_server, sender, receiver) = pair(|o| o.answer = Duration::from_millis(300)).await;
    let (busy, _upload, _reading) = start_endless(&sender, &receiver).await;
    let id = sender.offer(&receiver, "b.txt", 5).await;
    let mut download = receiver.accept(&id);
    sleep(Duration::from_millis(1000)).await;
    receiver.status(&id, "waiting").await;
    assert_eq!(sender.cancel(&busy).await, 204);
    let mut upload = sender.upload(&id, full("hello"), 5);
    let (response, _connection) = finish(&mut download).await.unwrap();
    assert_eq!(response.into_body().collect().await.unwrap().to_bytes(), "hello");
    assert_eq!(finish(&mut upload).await, Some(204));
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_new_device_moves_to_the_stable_address() {
    let server = start(|_| {}).await;
    let phone = server.join("Телефон").await;
    let ask = async |cookie: &str| serde_json::from_slice::<Value>(&server.call("GET", "/api/address", &[("Cookie", cookie)], "").await.body).unwrap()["url"].clone();
    assert_eq!(ask("").await, Value::Null);
    server.app.set_address(Some("http://landrop.local:8000".into()), None);
    assert_eq!((ask("").await, ask(&phone.cookie).await), (json!("http://landrop.local:8000"), Value::Null));
    // Странице можно проверить, открывается ли имя, и больше никаких чужих адресов.
    let page = server.call("GET", "/", &[], "").await;
    assert_eq!(page.headers["content-security-policy"], "default-src 'self'; img-src 'self' http://landrop.local:8000; frame-ancestors 'none'");
}

#[tokio::test(flavor = "multi_thread")]
async fn two_computers_behind_one_address_both_remember_the_device() {
    let (mac, linux) = (start(|_| {}).await, start(|_| {}).await);
    let (on_mac, on_linux) = (mac.join("Телефон").await.cookie, linux.join("Телефон").await.cookie);
    let name = |cookie: &str| cookie.split_once('=').unwrap().0.to_owned();
    assert_ne!(name(&on_mac), name(&on_linux)); // иначе браузер заменил бы одну другой
    let old = format!("landrop={}", on_mac.split_once('=').unwrap().1);
    let both = format!("{on_mac}; {on_linux}");
    for (server, cookie, status) in [(&mac, &both, 204), (&linux, &both, 204), (&mac, &old, 204), (&mac, &on_linux, 401)] {
        assert_eq!(server.call("POST", "/api/name", &[("Cookie", cookie)], r#"{"name":"Телефон"}"#).await.status, status);
    }
}

/// Страница открывается и при выключенном LanDrop, но ответы сервера браузер хранить не должен.
#[tokio::test(flavor = "multi_thread")]
async fn browser_keeps_the_page_but_not_the_answers() {
    let server = start(|_| {}).await;
    let get = async |path: &str| server.call("GET", path, &[], "").await;
    let page = get("/").await;
    let html = String::from_utf8(page.body.to_vec()).unwrap();
    let version = html.split_once("/client.js").unwrap().1.split_once('"').unwrap().0;
    assert!(version.starts_with("?v=") && version.len() > 10 && !html.contains("{version}"));
    assert_eq!(page.headers["cache-control"], "max-age=31536000");
    for file in ["/client.js", "/style.css", "/icon.png", "/icon-home.png"] {
        assert!(html.contains(&format!("{file}{version}")));
        assert_eq!(get(&format!("{file}{version}")).await.headers["cache-control"], "max-age=31536000");
        assert_eq!(get(file).await.headers["cache-control"], "no-store");
    }
    assert_eq!(get("/api/address").await.headers["cache-control"], "no-store");
}
