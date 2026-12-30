//! Обновление с GitHub: узнаёт о новом релизе, скачивает его, сверяет контрольную сумму и заменяет программу.

use std::error::Error;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tempfile::TempDir;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// Другой адрес задаётся только при сборке, для проверки обновления без GitHub.
const RELEASES: &str = match option_env!("LANDROP_RELEASES") { Some(url) => url, None => "https://github.com/fraimcat/LanDrop/releases" };
const FILE: &str = if cfg!(target_os = "macos") { "LanDrop-mac.dmg" } else if cfg!(windows) { "LanDrop-windows.exe" } else { "LanDrop-linux.tar.gz" };
/// Список контрольных сумм в релизе, его создаёт .github/workflows.
const SUMS: &str = "SHA256SUMS";
const MAX_SIZE: u64 = 500 << 20;

pub enum State {
    /// Новой версии нет, или узнать не удалось: нет интернета.
    Nothing,
    Found(String),
    /// Скачано процентов.
    Loading(u64),
    /// Новая версия лежит рядом с программой и ждёт, пока закончатся передачи.
    Ready(TempDir, PathBuf),
    Restarting,
    Failed,
}

pub struct Update { pub state: Mutex<State>, changed: Box<dyn Fn() + Send + Sync> }

impl Update {
    /// Проверяет в фоне, есть ли новая версия.
    pub fn check(changed: impl Fn() + Send + Sync + 'static) -> Arc<Update> {
        let update = Arc::new(Update { state: Mutex::new(State::Nothing), changed: Box::new(changed) });
        let this = update.clone();
        #[allow(deprecated)] // предупреждает лишь о том, что ring не защищает от квантовых компьютеров; здесь секретов нет
        let _ = rustls::crypto::ring::default_provider().install_default();
        std::thread::spawn(move || {
            if let Ok(Some(tag)) = latest(RELEASES) && is_newer(&tag, env!("CARGO_PKG_VERSION")) { this.set(State::Found(tag)) }
            // Прежнюю версию Windows даёт удалить, только когда она уже закрылась.
            if cfg!(windows) && let Some(target) = target() { let _ = fs::remove_file(old(&target)); }
        });
        update
    }

    fn set(&self, state: State) {
        *self.state.lock().unwrap() = state;
        (self.changed)();
    }

    /// Скачивает найденную версию в фоне.
    pub fn download(self: &Arc<Update>) {
        let tag = {
            let mut state = self.state.lock().unwrap();
            let State::Found(tag) = &*state else { return };
            let tag = tag.clone();
            *state = State::Loading(0);
            tag
        };
        let this = self.clone();
        std::thread::spawn(move || this.set(this.prepare(&tag).unwrap_or_else(|e| { eprintln!("Не удалось обновить: {e}"); State::Failed })));
    }

    fn prepare(&self, tag: &str) -> Result<State> {
        let target = target().ok_or("программа запущена не из приложения")?;
        let folder = target.parent().ok_or("у программы нет папки")?;
        let beside = || tempfile::Builder::new().prefix(".landrop-update-").tempdir_in(folder);
        beside()?; // если заменить программу нельзя, незачем и скачивать
        let loaded = tempfile::tempdir()?;
        let file = loaded.path().join(FILE);
        let mut shown = 0;
        load(&format!("{RELEASES}/download/{tag}"), &file, |percent| if percent != shown { shown = percent; self.set(State::Loading(percent)) })?;
        // Рядом с программой: на том же диске замена — это просто переименование.
        let fresh = beside()?;
        let new = unpack(&file, fresh.path())?;
        Ok(State::Ready(fresh, new))
    }

    /// Ставит скачанную версию на место этой. true — пора перезапускаться.
    pub fn install(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        let State::Ready(folder, new) = &*state else { return false };
        let done = target().ok_or_else(|| "программа пропала".into()).and_then(|target| {
            let old = if cfg!(windows) { old(&target) } else { folder.path().join("old") };
            replace(&target, new, &old, std::env::home_dir())
        });
        if let Err(e) = &done { eprintln!("Не удалось обновить: {e}") }
        *state = if done.is_ok() { State::Restarting } else { State::Failed };
        done.is_ok()
    }

    /// Запускает новую версию. Вызывать, когда порт уже свободен.
    pub fn restart(&self, target: Option<PathBuf>) {
        let (State::Restarting, Some(target)) = (&*self.state.lock().unwrap(), target) else { return };
        let mut command = Command::new(if cfg!(target_os = "macos") { "open".as_ref() } else { target.as_os_str() });
        if cfg!(target_os = "macos") {
            command.arg("-n").arg(target);
            if let Ok(port) = std::env::var("PORT") { command.arg("--env").arg(format!("PORT={port}")); }
        }
        if let Err(e) = command.spawn() { eprintln!("Не удалось открыть новую версию: {e}") }
    }
}

/// Страница последнего релиза: её откроет кнопка, если обновиться самому не вышло.
pub fn page() -> String { format!("{RELEASES}/latest") }

/// Что заменять: на Mac — всё приложение, в других системах — файл программы.
/// Узнавать до замены: потом Linux называет запущенный файл удалённым.
pub fn target() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    if cfg!(target_os = "macos") { exe.ancestors().find(|path| path.extension().is_some_and(|e| e == "app")).map(Path::to_owned) } else { Some(exe) }
}

fn old(target: &Path) -> PathBuf { target.with_extension("old") }

/// Прокси из переменных среды может быть выключен, а переменные остаться: тогда идём напрямую.
fn get(url: &str, redirects: u32) -> Result<ureq::http::Response<ureq::Body>> { get_via(ureq::Proxy::try_from_env(), url, redirects) }

fn get_via(proxy: Option<ureq::Proxy>, url: &str, redirects: u32) -> Result<ureq::http::Response<ureq::Body>> {
    let direct = proxy.is_none();
    let response = ureq::get(url).config().proxy(proxy).max_redirects(redirects).user_agent("LanDrop")
        .timeout_connect(Some(Duration::from_secs(15))).timeout_recv_response(Some(Duration::from_secs(30))).timeout_recv_body(Some(Duration::from_secs(3600)))
        .build().call();
    if response.is_err() && !direct { return get_via(None, url, redirects) }
    Ok(response?)
}

/// Версия последнего релиза. Не через API: он отвечает только на 60 запросов в час с одного адреса.
fn latest(releases: &str) -> Result<Option<String>> {
    let response = get(&format!("{releases}/latest"), 0)?;
    let page = response.headers().get("location").ok_or("нет адреса релиза")?.to_str()?;
    Ok(page.rsplit_once("/tag/").map(|(_, tag)| tag.to_owned()))
}

/// «v1.10.0» новее, чем «1.9.2». Непонятная версия новее не бывает.
fn is_newer(tag: &str, current: &str) -> bool {
    let parse = |version: &str| version.split('.').map(|part| part.parse().ok()).collect::<Option<Vec<u32>>>();
    tag.strip_prefix('v').and_then(parse).is_some_and(|new| Some(new) > parse(current))
}

/// Скачивает файл релиза и сверяет его с контрольной суммой.
fn load(release: &str, path: &Path, mut progress: impl FnMut(u64)) -> Result<()> {
    let name = path.file_name().and_then(|name| name.to_str()).ok_or("нет имени файла")?;
    let sums = get(&format!("{release}/{SUMS}"), 5)?.into_body().read_to_string()?;
    let expected = sums.lines().filter_map(|line| line.split_once(char::is_whitespace)).find(|(_, file)| file.trim_start_matches([' ', '*']) == name).ok_or("в релизе нет контрольной суммы")?.0;
    let body = get(&format!("{release}/{name}"), 5)?.into_body();
    let size = body.content_length().unwrap_or(0);
    let mut body = body.into_with_config().limit(MAX_SIZE).reader();
    let (mut file, mut sum, mut done, mut buffer) = (File::create(path)?, Sha256::new(), 0, vec![0; 64 << 10]);
    loop {
        let read = body.read(&mut buffer)?;
        if read == 0 { break }
        file.write_all(&buffer[..read])?;
        sum.update(&buffer[..read]);
        done += read as u64;
        if let Some(percent) = (done * 100).checked_div(size) { progress(percent.min(100)) }
    }
    let actual: String = sum.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
    if actual.eq_ignore_ascii_case(expected) { Ok(()) } else { Err("контрольная сумма не совпала".into()) }
}

fn run(command: &mut Command) -> Result<()> {
    let output = command.output()?;
    if output.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&output.stderr).into_owned().into()) }
}

/// Достаёт программу из скачанного файла в папку рядом с нынешней.
#[cfg(target_os = "macos")]
fn unpack(file: &Path, folder: &Path) -> Result<PathBuf> {
    let (disk, app) = (file.with_extension("disk"), folder.join("LanDrop.app"));
    fs::create_dir(&disk)?;
    run(Command::new("hdiutil").args(["attach", "-nobrowse", "-readonly", "-noautoopen", "-mountpoint"]).arg(&disk).arg(file))?;
    let copied = run(Command::new("ditto").arg(disk.join("LanDrop.app")).arg(&app));
    let _ = run(Command::new("hdiutil").args(["detach", "-force"]).arg(&disk));
    copied?;
    run(Command::new("codesign").args(["--verify", "--strict"]).arg(&app))?;
    // Info.plist велит помечать карантином всё, что пишет LanDrop: это для чужих файлов. Своё обновление уже сверено с релизом,
    // а с меткой macOS не дала бы его открыть.
    run(Command::new("xattr").args(["-dr", "com.apple.quarantine"]).arg(&app))?;
    Ok(app)
}

#[cfg(windows)]
fn unpack(file: &Path, folder: &Path) -> Result<PathBuf> {
    let new = folder.join("landrop.exe");
    fs::copy(file, &new)?;
    Ok(new)
}

#[cfg(not(any(target_os = "macos", windows)))]
fn unpack(file: &Path, folder: &Path) -> Result<PathBuf> {
    run(Command::new("tar").arg("-xzf").arg(file).arg("-C").arg(folder))?;
    let new = folder.join("LanDrop/landrop");
    if new.is_file() { Ok(new) } else { Err("в архиве нет программы".into()) }
}

/// Если LanDrop поставлен через linux/install.sh, новую версию ставит он же: вместе с программой меняются иконка и меню.
fn replace(target: &Path, new: &Path, old: &Path, home: Option<PathBuf>) -> Result<()> {
    let (installer, place) = (new.with_file_name("install.sh"), home.and_then(|home| home.join(".local/bin/landrop").canonicalize().ok()));
    if installer.is_file() && place.is_some() && place == target.canonicalize().ok() { return run(Command::new("sh").arg(installer)) }
    swap(target, new, old)
}

/// Запущенную программу нельзя перезаписать, но можно переименовать. Не вышло — прежняя возвращается на место.
fn swap(target: &Path, new: &Path, old: &Path) -> Result<()> {
    fs::rename(target, old)?;
    fs::rename(new, target).inspect_err(|_| { let _ = fs::rename(old, target); })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    #[test]
    fn only_a_higher_version_is_newer() {
        for tag in ["v1.1.2", "v1.10.0", "v2.0.0"] { assert!(is_newer(tag, "1.1.1"), "{tag}") }
        for tag in ["v1.1.1", "v1.0.9", "v0.9.9", "1.2.0", "v1.2.0-beta", "latest", ""] { assert!(!is_newer(tag, "1.1.1"), "{tag}") }
    }

    /// Релиз, в котором файл содержит «program».
    fn release(sums: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines().map_while(std::io::Result::ok);
            let first = lines.next().unwrap();
            lines.find(|line| line.is_empty());
            let (head, body) = match first.split(' ').nth(1).unwrap() {
                "/latest" => ("302 Found\r\nLocation: https://example.com/releases/tag/v9.8.7", ""),
                "/SHA256SUMS" => ("200 OK", sums),
                _ => ("200 OK", "program"),
            };
            write!(stream, "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        });
        address
    }

    #[test]
    fn latest_version_comes_from_the_redirect() {
        assert_eq!(latest(&release("")).unwrap().as_deref(), Some("v9.8.7"));
    }

    #[test]
    fn dead_proxy_is_bypassed() {
        let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap(); // порт сразу освобождается
        let proxy = ureq::Proxy::new(&format!("http://{closed}")).unwrap();
        assert!(get_via(Some(proxy), &format!("{}/latest", release("")), 0).unwrap().headers().contains_key("location"));
    }

    #[test]
    fn file_must_match_its_checksum() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("LanDrop.bin");
        let mut last = 0;
        load(&release("00  other\n9c7b0f2ad8ac7a5b2e0b5b2d2b8d7c40  LanDrop.bin\n"), &path, |_| {}).expect_err("чужая сумма");
        load(&release("SUM  other\n"), &path, |_| {}).expect_err("суммы нет");
        load(&release(concat!("00  other\n", "1310ca2c8932dbd118668bd97442558a3e1f546b5e15c69699dfbd6024f548d8", "  LanDrop.bin\n")), &path, |percent| last = percent).unwrap();
        assert_eq!((last, fs::read(&path).unwrap().as_slice()), (100, &b"program"[..]));
    }

    #[cfg(unix)]
    #[test]
    fn installed_program_is_updated_by_its_installer() {
        let folder = tempfile::tempdir().unwrap();
        let path = |name: &str| folder.path().join(name);
        let target = path(".local/bin/landrop");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        for (file, text) in [(&target, "1"), (&path("landrop"), "2"), (&path("install.sh"), "touch \"$(dirname \"$0\")/ran\"")] { fs::write(file, text).unwrap() }
        replace(&target, &path("landrop"), &path("old"), Some(folder.path().into())).unwrap();
        assert!(path("ran").exists() && !path("old").exists());
        // Запущен не установленный LanDrop, а просто из папки: меняется только он.
        replace(&target, &path("landrop"), &path("old"), Some(path("другой"))).unwrap();
        assert_eq!((fs::read(&target).unwrap(), fs::read(path("old")).unwrap()), (b"2".to_vec(), b"1".to_vec()));
    }

    #[test]
    fn failed_swap_keeps_the_old_program() {
        let folder = tempfile::tempdir().unwrap();
        let [target, new, old] = ["app", "new", "old"].map(|name| folder.path().join(name));
        fs::write(&target, "1").unwrap();
        swap(&target, &new, &old).expect_err("новой версии нет");
        assert_eq!(fs::read(&target).unwrap(), b"1");
        fs::write(&new, "2").unwrap();
        swap(&target, &new, &old).unwrap();
        assert_eq!((fs::read(&target).unwrap(), fs::read(&old).unwrap()), (b"2".to_vec(), b"1".to_vec()));
    }
}
