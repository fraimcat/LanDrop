//! Этот компьютер как устройство: читает и сохраняет файлы сам, без браузера.

use std::collections::HashMap;
use std::fs;
use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use http_body_util::StreamBody;
use hyper::body::Frame;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::runtime::Handle;
use tokio_util::io::ReaderStream;

use crate::server::{App, Download, Fail, HOST_TAB, Status};

pub struct Host {
    pub app: Arc<App>,
    pub device: usize,
    /// Куда сохраняются полученные файлы.
    pub folder: PathBuf,
    /// id передачи -> файл, пока получатель не принял.
    files: Mutex<HashMap<String, PathBuf>>,
    runtime: Handle,
}

fn name_file() -> Option<PathBuf> { Some(dirs::config_dir()?.join("LanDrop").join("name")) }

fn saved_name() -> String {
    let default = if cfg!(target_os = "macos") { "Mac" } else if cfg!(windows) { "Windows" } else { "Linux" };
    name_file().and_then(|path| fs::read_to_string(path).ok()).filter(|name| !name.is_empty()).unwrap_or_else(|| default.into())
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

/// Недокачанный файл. Удаляется, если его не переименовали в готовый.
struct Part(PathBuf);

impl Drop for Part {
    fn drop(&mut self) { let _ = fs::remove_file(&self.0); }
}

impl Host {
    pub fn new(app: Arc<App>, folder: PathBuf, runtime: Handle) -> Arc<Host> {
        let device = app.add_host(&saved_name());
        Arc::new(Host { app, device, folder, files: Mutex::default(), runtime })
    }

    /// Начинает отправку, когда получатель принял файл, и сообщает окну о каждом изменении.
    pub async fn run(self: Arc<Host>, changed: impl Fn()) {
        let mut version = self.app.changes();
        loop {
            {
                let mut files = self.files.lock().unwrap();
                for t in self.app.view(self.device).transfers {
                    if t.incoming || t.status == Status::Offered { continue }
                    let Some(path) = files.remove(&t.id) else { continue };
                    if t.status == Status::Waiting { tokio::spawn(self.clone().upload(t.id, path)); }
                }
            }
            changed();
            if version.changed().await.is_err() { return }
        }
    }

    pub fn rename(&self, name: &str) {
        self.app.rename(self.device, name);
        let Some(path) = name_file() else { return };
        // Не сохранилось — имя просто не запомнится до следующего запуска.
        let _ = path.parent().map(fs::create_dir_all);
        let _ = fs::write(path, self.app.view(self.device).me.name);
    }

    pub fn send(&self, to: &str, paths: &[PathBuf]) -> std::result::Result<(), String> {
        let mut problem = Ok(());
        let mut chosen = Vec::new();
        for path in paths {
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            match fs::metadata(path) {
                Ok(info) if info.is_file() => chosen.push((path.clone(), (name, info.len()))),
                Ok(_) => problem = Err("Папки не передаются, только файлы".into()),
                Err(_) => problem = Err(format!("Не удалось прочитать файл «{name}»")),
            }
        }
        if chosen.is_empty() { return problem }
        let (paths, files): (Vec<_>, Vec<_>) = chosen.into_iter().unzip();
        let mut waiting = self.files.lock().unwrap(); // до offer: получатель может принять сразу
        match self.app.offer(self.device, HOST_TAB, to, files) {
            Ok(ids) => waiting.extend(ids.into_iter().zip(paths)),
            Err(Fail::Http(_, message)) => return Err(message),
            Err(Fail::Abort) => {}
        }
        problem
    }

    async fn upload(self: Arc<Host>, id: String, path: PathBuf) {
        let opened = async {
            let file = tokio::fs::File::open(path).await?;
            let size = file.metadata().await?.len();
            Ok::<_, Error>((file, size))
        };
        let Ok((file, size)) = opened.await else { return self.app.cancel(&id, false, true) };
        let (app, failed) = (self.app.clone(), id.clone());
        let body = StreamBody::new(ReaderStream::with_capacity(file.take(size), 256 * 1024).map(move |chunk| {
            if chunk.is_err() { app.cancel(&failed, false, true) }
            chunk.map(Frame::data)
        }));
        // Ошибку увидят обе стороны в списке передач.
        let _ = self.app.clone().upload(id, Some(size), body).await;
    }

    pub fn accept(self: &Arc<Host>, id: String) {
        let host = self.clone();
        self.runtime.spawn(async move {
            let Ok(mut download) = host.app.clone().accept(id.clone()).await else { return };
            // Если передачу уже отменили, прежняя причина останется.
            if host.save(&id, &mut download).await.is_err() {
                host.app.finish(&id, Status::Failed, Some("Не удалось сохранить файл"));
            }
        });
    }

    async fn save(&self, id: &str, download: &mut Download) -> Result<()> {
        fs::create_dir_all(&self.folder)?;
        let part = Part(self.folder.join(format!(".landrop-{id}")));
        let mut file = tokio::fs::File::create_new(&part.0).await?;
        let mut left = download.size;
        while left > 0 {
            let chunk = download.next().await.ok_or(ErrorKind::UnexpectedEof)??;
            file.write_all(&chunk).await?;
            left -= chunk.len() as u64;
        }
        file.flush().await?;
        drop(file);
        let path = reserve(&self.folder, &safe_name(&download.name))?;
        fs::rename(&part.0, &path).inspect_err(|_| { let _ = fs::remove_file(&path); })?;
        // Как браузер: Windows предупредит перед запуском программы, пришедшей по сети. На Mac это делает Info.plist.
        #[cfg(windows)]
        let _ = fs::write(format!("{}:Zone.Identifier", path.display()), "[ZoneTransfer]\r\nZoneId=3\r\n");
        Ok(())
    }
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
        let app = App::new(Options { grace: long, answer: long, stall: long }, |_| {});
        let [a, b] = ["a", "b"].map(|name| Host::new(app.clone(), root.join(name), Handle::current()));
        for host in [&a, &b] { tokio::spawn(host.clone().run(|| {})); }
        let to = app.view(b.device).me.id;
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

        assert!(a.send(&to, std::slice::from_ref(&root)).unwrap_err().contains("Папки"));
        fs::remove_dir_all(&root).unwrap();
    }
}
