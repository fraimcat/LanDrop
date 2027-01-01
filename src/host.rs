//! Этот компьютер как устройство: читает и сохраняет файлы сам, без браузера.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures_util::stream;
use http_body_util::StreamBody;
use hyper::body::{Bytes, Frame};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::runtime::Handle;
use tokio::sync::Semaphore;

use crate::preview;
use crate::server::{App, Download, Fail, HOST_TAB, MAX_FILES, Offer, Status};

/// Сколько принимать сразу. Отправитель-браузер держит до 6 соединений с сервером, и часть из них занята.
const AT_ONCE: usize = 2;

pub struct Host {
    pub app: Arc<App>,
    pub device: usize,
    /// Куда сохраняются полученные файлы.
    pub folder: PathBuf,
    /// id передачи -> файл, пока получатель не принял.
    files: Mutex<HashMap<String, Files>>,
    /// Принятые, до которых не дошла очередь, и скопированные, которые сейчас сохраняются в «Загрузки».
    queue: Mutex<HashSet<String>>,
    /// id передачи -> отправленный или полученный файл либо папка; None — на диске его уже нет.
    paths: Mutex<HashMap<String, Option<PathBuf>>>,
    /// id передачи, принятой сразу в буфер обмена -> получилось ли скопировать.
    copies: Mutex<HashMap<String, bool>>,
    /// Ошибка, которую ещё не показало окно.
    pub problem: Mutex<Option<String>>,
    /// Живёт вместе с программой: на Linux скопированное пропадает, как только его закрыть.
    clipboard: Mutex<Option<arboard::Clipboard>>,
    turns: Semaphore,
    runtime: Handle,
}

/// Файлы, которые принимают сразу в буфер обмена: все, что нажали вместе, окажутся в нём вместе.
#[derive(Clone)]
pub struct Batch { pub folder: PathBuf, pub ready: Arc<Mutex<Vec<PathBuf>>> }

/// Файлы одной отправки с размерами на момент выбора: один файл или вся папка.
type Files = VecDeque<(PathBuf, u64)>;

pub fn config(name: &str) -> Option<PathBuf> { Some(dirs::config_dir()?.join("LanDrop").join(name)) }

fn saved_name() -> String {
    let default = if cfg!(target_os = "macos") { "Mac" } else if cfg!(windows) { "Windows" } else { "Linux" };
    config("name").and_then(|path| fs::read_to_string(path).ok()).filter(|name| !name.is_empty()).unwrap_or_else(|| default.into())
}

/// Свёрнута ли панель подключения: файл-отметка есть, если да.
/// Настройка окна «да или нет»: да — пустой файл с её именем лежит рядом с остальными.
pub fn saved(name: &str) -> bool { config(name).is_some_and(|path| path.exists()) }

pub fn save(name: &str, on: bool) {
    let Some(path) = config(name) else { return };
    // Не сохранилось — окно просто откроется как в прошлый раз.
    let _ = path.parent().map(fs::create_dir_all);
    let _ = if on { fs::write(path, "") } else { fs::remove_file(path) };
}

/// Имя присылает другое устройство: оно не должно увести файл из папки или оказаться недопустимым в системе.
fn safe_name(name: &str) -> String {
    let name: String = name.chars().map(|c| if c.is_control() || r#"/\:*?"<>|"#.contains(c) { '_' } else { c }).collect();
    let name = name.trim_start_matches(['.', ' ']).trim_end_matches(['.', ' ']);
    let (stem, extension) = split(name);
    // 255 байт — предел имени в Linux; оставляем место для « (1)».
    let mut end = stem.len().min(240 - extension.len());
    while !stem.is_char_boundary(end) { end -= 1 }
    let stem = &stem[..end];
    let device = stem.split('.').next().unwrap_or_default().trim_end().to_uppercase();
    let reserved = matches!(device.as_str(), "CON" | "PRN" | "AUX" | "NUL") || (device.chars().count() == 4 && (device.starts_with("COM") || device.starts_with("LPT")));
    match stem {
        "" => format!("file{extension}"),
        _ if reserved => format!("_{stem}{extension}"),
        _ => format!("{stem}{extension}"),
    }
}

/// «архив.zip» -> («архив», «.zip»). Слишком длинное расширение — просто часть имени.
fn split(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 && name.len() - dot <= 32 => name.split_at(dot),
        _ => (name, ""),
    }
}

/// Занимает свободное имя: «файл.txt», затем «файл (1).txt». Чужие файлы не перезаписываются.
fn reserve(folder: &Path, name: &str) -> Result<PathBuf> {
    let (stem, extension) = split(name);
    for i in 0.. {
        let path = folder.join(if i == 0 { name.to_owned() } else { format!("{stem} ({i}){extension}") });
        match fs::File::create_new(&path) {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// Ставит готовую папку на свободное имя: «Отпуск», затем «Отпуск (1)».
fn place(part: &Path, folder: &Path, name: &str) -> Result<PathBuf> {
    let path = (0..).map(|i| folder.join(if i == 0 { name.to_owned() } else { format!("{name} ({i})") }))
        .find(|path| path.symlink_metadata().is_err()).unwrap();
    fs::rename(part, &path)?;
    Ok(path)
}

/// Даёт готовому файлу или папке свободное имя.
fn settle(part: &Path, folder: &Path, name: &str) -> Result<PathBuf> {
    if part.is_dir() { return place(part, folder, name) }
    let path = reserve(folder, name)?;
    fs::rename(part, &path).inspect_err(|_| { let _ = fs::remove_file(&path); })?;
    Ok(path)
}

/// Все файлы папки: путь внутри неё, размер и где лежит. Ссылки пропускаются: они могут вести по кругу.
fn walk(folder: &Path) -> Result<Vec<(String, u64, PathBuf)>> {
    let (mut found, mut rest) = (Vec::new(), vec![(String::new(), folder.to_owned())]);
    while let Some((prefix, folder)) = rest.pop() {
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let (kind, name) = (entry.file_type()?, format!("{prefix}{}", entry.file_name().to_string_lossy()));
            if kind.is_dir() { rest.push((format!("{name}/"), entry.path())) }
            if kind.is_file() { found.push((name, entry.metadata()?.len(), entry.path())) }
        }
        if found.len() > MAX_FILES { break } // дальше считать незачем: сервер откажет
    }
    Ok(found)
}

/// Недокачанный файл или папка. Удаляется, если не переименован в готовый.
struct Part(PathBuf);

impl Drop for Part {
    fn drop(&mut self) { let _ = fs::remove_file(&self.0).or_else(|_| fs::remove_dir_all(&self.0)); }
}

impl Host {
    pub fn new(app: Arc<App>, folder: PathBuf, runtime: Handle) -> Arc<Host> {
        let device = app.add_host(&saved_name());
        // Тесты не трогают настоящий буфер обмена.
        let clipboard = Mutex::new(if cfg!(test) { None } else { arboard::Clipboard::new().ok() });
        Arc::new(Host { app, device, folder, files: Mutex::default(), queue: Mutex::default(), paths: Mutex::default(), copies: Mutex::default(), problem: Mutex::default(), clipboard, turns: Semaphore::new(AT_ONCE), runtime })
    }

    /// Начинает отправку, когда получатель принял файл, и сообщает окну о каждом изменении.
    pub async fn run(self: Arc<Host>, changed: impl Fn()) {
        let mut version = self.app.changes();
        loop {
            {
                let mut files = self.files.lock().unwrap();
                for t in self.app.view(self.device).transfers {
                    if t.incoming || t.status == Status::Offered { continue }
                    let Some(paths) = files.remove(&t.id) else { continue };
                    if t.status == Status::Waiting { tokio::spawn(self.clone().upload(t.id, paths)); }
                }
            }
            changed();
            if version.changed().await.is_err() { return }
        }
    }

    pub fn rename(&self, name: &str) {
        self.app.rename(self.device, name);
        let Some(path) = config("name") else { return };
        // Не сохранилось — имя просто не запомнится до следующего запуска.
        let _ = path.parent().map(fs::create_dir_all);
        let _ = fs::write(path, self.app.view(self.device).me.name);
    }

    pub fn send(&self, to: &[String], paths: &[PathBuf]) -> std::result::Result<(), String> {
        let mut problem = Ok(());
        let (mut chosen, mut sources) = (Vec::new(), Vec::new());
        for path in paths {
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            match fs::metadata(path) {
                Ok(info) if info.is_dir() => match walk(path) {
                    Ok(found) if found.is_empty() => problem = Err(format!("В папке «{name}» нет файлов")),
                    Ok(found) => {
                        let paths: Files = found.iter().map(|(_, size, path)| (path.clone(), *size)).collect();
                        let files: Vec<_> = found.into_iter().map(|(name, size, _)| (name, size)).collect();
                        chosen.push((paths, Offer { name, size: files.iter().map(|f| f.1).sum(), files }));
                        sources.push(path);
                    }
                    Err(_) => problem = Err(format!("Не удалось прочитать папку «{name}»")),
                },
                Ok(info) => {
                    chosen.push(([(path.clone(), info.len())].into(), Offer { name, size: info.len(), files: Vec::new() }));
                    sources.push(path);
                }
                Err(_) => problem = Err(format!("Не удалось прочитать файл «{name}»")),
            }
        }
        if chosen.is_empty() { return problem }
        let (paths, offers): (Vec<_>, Vec<_>) = chosen.into_iter().unzip();
        let mut sent = vec![Vec::new(); paths.len()]; // для каждого файла — номера его передач
        let mut waiting = self.files.lock().unwrap(); // до offer: получатель может принять сразу
        for to in to {
            match self.app.offer(self.device, HOST_TAB, to, offers.clone()) {
                Ok(ids) => for (i, id) in ids.into_iter().enumerate() {
                    sent[i].push(id.clone());
                    self.paths.lock().unwrap().insert(id.clone(), Some(sources[i].clone()));
                    waiting.insert(id, paths[i].clone());
                },
                Err(Fail::Http(_, message)) => problem = Err(message),
                Err(Fail::Abort) => {}
            }
        }
        drop(waiting);
        // Большое фото читается заметное время, окно этого не ждёт.
        let app = self.app.clone();
        self.runtime.spawn_blocking(move || for (i, ids) in sent.iter().enumerate() {
            if !offers[i].files.is_empty() || ids.is_empty() { continue }
            let Some(png) = preview::make(&paths[i][0].0) else { continue };
            for id in ids { app.set_preview(id, png.clone()); }
        });
        problem
    }

    /// Есть ли файл этой передачи: None — о нём ничего не известно, false — его удалили или перенесли.
    pub fn has_file(&self, id: &str) -> Option<bool> { self.paths.lock().unwrap().get(id).map(Option::is_some) }

    /// Проверяет диск, только когда файл понадобился.
    fn file(&self, id: &str) -> Option<PathBuf> {
        let mut paths = self.paths.lock().unwrap();
        let path = paths.get_mut(id)?;
        if path.as_ref().is_some_and(|path| !path.exists()) { *path = None }
        path.clone()
    }

    pub fn open(&self, id: &str) -> std::result::Result<(), String> {
        let Some(path) = self.file(id) else { return Ok(()) }; // об этом скажет сама кнопка
        open::that_detached(path).map_err(|_| "Не удалось открыть файл: для него нет программы".into())
    }

    /// Кладёт в буфер обмена сам файл, а не его содержимое.
    pub fn copy(&self, id: &str) -> std::result::Result<(), String> {
        let Some(path) = self.file(id) else { return Ok(()) };
        if self.put(id, &[path]) { Ok(()) } else { Err("Не удалось скопировать файл".into()) }
    }

    fn put(&self, id: &str, files: &[PathBuf]) -> bool {
        let copied = self.clipboard.lock().unwrap().as_mut().is_some_and(|board| board.set().file_list(files).is_ok());
        if let Some(copy) = self.copies.lock().unwrap().get_mut(id) { *copy = copied }
        copied
    }

    /// Получилось ли скопировать: None — передачу приняли как обычно, в «Загрузки».
    pub fn copied(&self, id: &str) -> Option<bool> { self.copies.lock().unwrap().get(id).copied() }

    /// Сохраняет скопированное в «Загрузки». Временный файл остаётся: на него ссылается буфер обмена.
    pub fn keep(self: &Arc<Host>, id: String, name: &str) {
        let Some(path) = self.file(&id) else { return };
        if !self.queue.lock().unwrap().insert(id.clone()) { return }
        let (host, name) = (self.clone(), safe_name(name));
        self.runtime.spawn_blocking(move || {
            match host.duplicate(&id, &path, &name) {
                Ok(kept) => {
                    host.paths.lock().unwrap().insert(id.clone(), Some(kept));
                    host.copies.lock().unwrap().remove(&id);
                }
                Err(_) => *host.problem.lock().unwrap() = Some("Не удалось сохранить файл в «Загрузки»".into()),
            }
            host.queue.lock().unwrap().remove(&id);
            host.app.refresh();
        });
    }

    fn duplicate(&self, id: &str, path: &Path, name: &str) -> Result<PathBuf> {
        fs::create_dir_all(&self.folder)?;
        let part = Part(self.folder.join(format!(".landrop-{id}")));
        if path.is_dir() {
            for (inner, _, from) in walk(path)? {
                let to = part.0.join(inner);
                to.parent().map_or(Ok(()), fs::create_dir_all)?;
                fs::copy(from, to)?;
            }
        } else { fs::copy(path, &part.0)?; }
        settle(&part.0, &self.folder, name)
    }

    /// Отправляет тот же файл тому же устройству новой передачей, а прежнюю убирает из списка.
    pub fn resend(&self, id: &str, to: &str) -> std::result::Result<(), String> {
        let Some(path) = self.file(id) else { return Ok(()) };
        self.send(&[to.into()], &[path])?;
        self.paths.lock().unwrap().remove(id);
        self.app.hide(id, self.device);
        Ok(())
    }

    async fn upload(self: Arc<Host>, id: String, files: Files) {
        let mut size = Some(0);
        for (path, expected) in &files {
            let Ok(info) = tokio::fs::metadata(path).await else { return self.app.cancel(&id, false, true) };
            // Файлы папки идут подряд: если изменился один, сдвинулись бы все.
            size = size.filter(|_| info.len() == *expected).map(|sum| sum + expected);
        }
        let (app, failed) = (self.app.clone(), id.clone());
        let body = StreamBody::new(stream::unfold((files, None), move |(mut files, mut current)| {
            let (app, failed) = (app.clone(), failed.clone());
            async move {
                let chunk = read(&mut files, &mut current).await.transpose()?;
                if chunk.is_err() { app.cancel(&failed, false, true) }
                Some((chunk.map(Frame::data), (files, current)))
            }
        }));
        // Ошибку увидят обе стороны в списке передач.
        let _ = self.app.clone().upload(id, size, Box::pin(body)).await;
    }

    /// Принят, но ждёт, пока закончатся другие.
    pub fn is_queued(&self, id: &str) -> bool { self.queue.lock().unwrap().contains(id) }

    pub fn accept(self: &Arc<Host>, id: String) { self.receive(id, None) }

    /// С `batch` файл сохраняется в её папку и сразу попадает в буфер обмена к уже готовым.
    pub fn receive(self: &Arc<Host>, id: String, batch: Option<Batch>) {
        if !self.queue.lock().unwrap().insert(id.clone()) { return }
        if batch.is_some() { self.copies.lock().unwrap().insert(id.clone(), true); }
        let host = self.clone();
        self.runtime.spawn(async move {
            let _turn = host.turns.acquire().await;
            host.queue.lock().unwrap().remove(&id);
            let Ok(mut download) = host.app.clone().accept(id.clone()).await else { return };
            // Если передачу уже отменили, прежняя причина останется.
            if host.save(&id, &mut download, batch.as_ref().map_or(&host.folder, |b| &b.folder)).await.is_err() {
                host.app.finish(&id, Status::Failed, Some("Не удалось сохранить файл"));
            } else if let (Some(batch), Some(path)) = (batch, host.file(&id)) {
                let mut ready = batch.ready.lock().unwrap();
                ready.push(path);
                host.put(&id, &ready); // не вышло — об этом скажет строка передачи
            }
        });
    }

    async fn save(&self, id: &str, download: &mut Download, folder: &Path) -> Result<()> {
        fs::create_dir_all(folder)?;
        let part = Part(folder.join(format!(".landrop-{id}")));
        let name = safe_name(&download.name);
        if download.files.is_empty() {
            write(download, &part.0, download.size).await?;
            let path = settle(&part.0, folder, &name)?;
            self.paths.lock().unwrap().insert(id.into(), Some(path));
            return Ok(());
        }
        for (path, size) in std::mem::take(&mut download.files) {
            let (folders, name) = path.rsplit_once('/').unwrap_or(("", &path));
            let inner = folders.split('/').filter(|f| !f.is_empty()).fold(part.0.clone(), |folder, name| folder.join(safe_name(name)));
            fs::create_dir_all(&inner)?;
            write(download, &reserve(&inner, &safe_name(name))?, size).await?;
        }
        let path = settle(&part.0, folder, &name)?;
        self.paths.lock().unwrap().insert(id.into(), Some(path));
        Ok(())
    }
}

/// Следующий кусок файлов, идущих подряд.
async fn read(files: &mut Files, current: &mut Option<(tokio::fs::File, u64)>) -> Result<Option<Bytes>> {
    loop {
        if let Some((file, left)) = current && *left > 0 {
            let mut chunk = Vec::with_capacity(256 * 1024);
            let n = file.take(*left).read_buf(&mut chunk).await? as u64;
            if n == 0 { return Err(ErrorKind::UnexpectedEof.into()) } // файл стал короче, пока его читали
            *left -= n;
            return Ok(Some(chunk.into()));
        }
        let Some((path, size)) = files.pop_front() else { return Ok(None) };
        *current = Some((tokio::fs::File::open(path).await?, size));
    }
}

async fn write(download: &mut Download, path: &Path, size: u64) -> Result<()> {
    let mut file = tokio::fs::File::create(path).await?;
    let mut left = size;
    while left > 0 {
        let chunk = download.read(left).await?;
        file.write_all(&chunk).await?;
        left -= chunk.len() as u64;
    }
    file.flush().await?;
    drop(file);
    // Как браузер: Windows предупредит перед запуском программы, пришедшей по сети. На Mac это делает Info.plist.
    #[cfg(windows)]
    let _ = fs::write(format!("{}:Zone.Identifier", path.display()), "[ZoneTransfer]\r\nZoneId=3\r\n");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Options;
    use std::time::Duration;

    #[test]
    fn names_stay_inside_the_folder() {
        for (name, expected) in [
            ("../../.ssh/authorized_keys", "_.._.ssh_authorized_keys"), ("/etc/passwd", "_etc_passwd"), (r"C:\a.exe", "C__a.exe"),
            ("..", "file"), (".zshrc", "zshrc"), ("отчёт.pdf", "отчёт.pdf"), ("nul.txt", "_nul.txt"), ("COM1", "_COM1"), ("command.txt", "command.txt"), ("a.txt. ", "a.txt"),
        ] { assert_eq!(safe_name(name), expected) }
        let long = safe_name(&format!("{}.pdf", "я".repeat(251)));
        assert!(long.len() <= 244 && long.ends_with("я.pdf"));
        assert!(safe_name(&format!("a.{}", "я".repeat(253))).len() <= 244);
    }

    async fn wait(host: &Host, done: impl Fn(&crate::server::TransferView) -> bool) {
        for _ in 0..500 {
            if host.app.view(host.device).transfers.last().is_some_and(&done) { return }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("не дождались");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn files_go_both_ways_and_leave_no_parts() {
        let root = std::env::temp_dir().join(format!("landrop-test-{}", std::process::id()));
        let long = Duration::from_secs(60);
        let app = App::new(Options { grace: long, answer: long, stall: long, devices: None }, |_| {});
        let [a, b] = ["a", "b"].map(|name| Host::new(app.clone(), root.join(name), Handle::current()));
        for host in [&a, &b] { tokio::spawn(host.clone().run(|| {})); }
        let to = [app.view(b.device).me.id];
        let last = |host: &Host| app.view(host.device).transfers.pop().unwrap();
        let files = |host: &Host| { let mut names: Vec<_> = fs::read_dir(&host.folder).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).collect(); names.sort(); names };

        fs::create_dir_all(&root).unwrap();
        let source = root.join("фото.bin");
        for (content, saved) in [((0..5_000_000u32).map(|i| (i * 7 % 251) as u8).collect::<Vec<_>>(), "фото.bin"), (Vec::new(), "фото (1).bin")] {
            fs::write(&source, &content).unwrap();
            a.send(&to, std::slice::from_ref(&source)).unwrap();
            b.accept(last(&b).id);
            wait(&a, |t| t.status == Status::Done).await;
            assert!(fs::read(b.folder.join(saved)).unwrap() == content);
        }

        // Файл изменился между выбором и согласием получателя.
        a.send(&to, std::slice::from_ref(&source)).unwrap();
        fs::write(&source, "новое").unwrap();
        b.accept(last(&b).id);
        wait(&b, |t| t.status == Status::Failed).await;
        assert_eq!(last(&a).reason, Some("Файл изменился после выбора"));

        // Отмена на середине: 2 ГБ не успеют пройти.
        fs::File::create(&source).unwrap().set_len(2 << 30).unwrap();
        a.send(&to, std::slice::from_ref(&source)).unwrap();
        b.accept(last(&b).id);
        wait(&b, |t| t.sent > 0).await;
        app.cancel(&last(&b).id, true, false);
        assert_eq!(last(&a).reason, Some("Отменено получателем"));
        for _ in 0..200 { if files(&b).len() == 2 { break } tokio::time::sleep(Duration::from_millis(10)).await }
        assert_eq!(files(&b), ["фото (1).bin", "фото.bin"]);

        // Повтор: прежняя передача уходит из списка отправителя, новая ждёт согласия. Без файла ничего не отправляется.
        let (old, count) = (last(&a).id, app.view(a.device).transfers.len());
        a.resend(&old, &to[0]).unwrap();
        let again = last(&a);
        assert!(again.id != old && again.status == Status::Offered && again.peer_id == to[0]);
        assert_eq!((app.view(a.device).transfers.len(), a.has_file(&old)), (count, None));
        app.cancel(&again.id, false, false);
        fs::rename(&source, root.join("унесли")).unwrap();
        a.resend(&again.id, &to[0]).unwrap();
        assert_eq!((last(&a).id, a.has_file(&again.id)), (again.id.clone(), Some(false)));
        fs::rename(root.join("унесли"), &source).unwrap();

        // Папка приходит с тем же содержимым, второй раз — под новым именем.
        let trip = root.join("Отпуск");
        fs::create_dir_all(trip.join("день 1/море")).unwrap();
        fs::create_dir_all(trip.join("пустая")).unwrap();
        for (name, content) in [("план.txt", &b"plan"[..]), ("день 1/a.bin", &[7; 700_000]), ("день 1/море/пусто", b""), ("день 1/море/b.bin", &[9; 300_000])] { fs::write(trip.join(name), content).unwrap() }
        for saved in ["Отпуск", "Отпуск (1)"] {
            a.send(&to, std::slice::from_ref(&trip)).unwrap();
            assert_eq!((last(&b).files, last(&b).size), (4, 1_000_004));
            b.accept(last(&b).id);
            wait(&a, |t| t.status == Status::Done).await;
            assert_eq!(b.file(&last(&b).id), Some(b.folder.join(saved)));
            let (mut sent, mut got) = (walk(&trip).unwrap(), walk(&b.folder.join(saved)).unwrap());
            for list in [&mut sent, &mut got] { list.sort() }
            assert_eq!(sent.len(), got.len());
            for (sent, got) in sent.iter().zip(&got) { assert!(sent.0 == got.0 && fs::read(&sent.2).unwrap() == fs::read(&got.2).unwrap()) }
        }

        // Два файла поменялись размерами: сумма та же, но границы сдвинулись.
        a.send(&to, std::slice::from_ref(&trip)).unwrap();
        fs::write(trip.join("план.txt"), "plan!").unwrap();
        fs::write(trip.join("день 1/a.bin"), [7; 699_999]).unwrap();
        b.accept(last(&b).id);
        wait(&b, |t| t.status == Status::Failed).await;
        assert_eq!(last(&a).reason, Some("Файл изменился после выбора"));

        // Одновременно идут два, остальные ждут, и в конце приходят все.
        fs::write(&source, [1; 1000]).unwrap();
        let before = files(&b).len();
        a.send(&to, &vec![source.clone(); 6]).unwrap();
        let offered: Vec<_> = app.view(b.device).transfers.into_iter().filter(|t| t.status == Status::Offered).map(|t| t.id).collect();
        assert_eq!(offered.len(), 6);
        for id in offered { b.accept(id) }
        // Недокачанные «.landrop-…» не в счёт: на медленном диске они есть почти всегда.
        let ready = || { let names = files(&b); names.len() == before + 6 && names.iter().all(|name| !name.starts_with('.')) };
        for _ in 0..500 { if ready() { break } tokio::time::sleep(Duration::from_millis(10)).await }
        assert!(ready(), "{:?}", files(&b));

        // «Скопировать всё»: файлы ложатся во временную папку и собираются вместе, а в обычной ничего не появляется.
        let (before, batch) = (files(&b), Batch { folder: root.join("temp"), ready: Arc::default() });
        a.send(&to, &[source.clone(), source.clone(), trip.clone()]).unwrap();
        let offered: Vec<_> = app.view(b.device).transfers.into_iter().filter(|t| t.status == Status::Offered).map(|t| t.id).collect();
        for id in &offered { b.receive(id.clone(), Some(batch.clone())) }
        for _ in 0..500 { if batch.ready.lock().unwrap().len() == 3 { break } tokio::time::sleep(Duration::from_millis(10)).await }
        let mut ready = batch.ready.lock().unwrap().clone();
        ready.sort();
        assert_eq!(ready, ["Отпуск", "фото (1).bin", "фото.bin"].map(|name| batch.folder.join(name)));
        assert_eq!((fs::read(&ready[2]).unwrap(), files(&b)), (vec![1; 1000], before.clone()));

        // «Сохранить»: в «Загрузках» появляются копии под исходным именем, а временные остаются для буфера обмена.
        for id in &offered { b.keep(id.clone(), &app.view(b.device).transfers.iter().find(|t| t.id == *id).unwrap().name) }
        for _ in 0..500 { if offered.iter().all(|id| b.copied(id).is_none()) { break } tokio::time::sleep(Duration::from_millis(10)).await }
        assert_eq!((files(&b).len(), b.problem.lock().unwrap().take()), (before.len() + 3, None));
        assert!(files(&b).iter().all(|name| !name.starts_with('.')) && ready.iter().all(|path| path.exists()));
        for id in &offered { assert!(b.file(id).unwrap().starts_with(&b.folder)) }
        let kept = b.file(&offered[2]).unwrap();
        assert_eq!(fs::read(kept.join("день 1/море/b.bin")).unwrap(), fs::read(trip.join("день 1/море/b.bin")).unwrap());

        // Одна отправка двоим: каждому своя передача, оба файла целы.
        let c = Host::new(app.clone(), root.join("c"), Handle::current());
        a.send(&[to[0].clone(), app.view(c.device).me.id], std::slice::from_ref(&source)).unwrap();
        for host in [&b, &c] { host.accept(last(host).id) }
        for host in [&b, &c] { wait(host, |t| t.status == Status::Done).await }
        assert_eq!(fs::read(c.folder.join("фото.bin")).unwrap(), [1; 1000]);

        assert!(a.send(&to, &[trip.join("пустая")]).unwrap_err().contains("нет файлов"));
        fs::remove_dir_all(&root).unwrap();
    }
}
