//! «Отправить через LanDrop» в меню файла. Файлы только попадают в окно: кому их слать, выбирает человек.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use std::{fs, thread};

static FILES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

pub fn add(paths: Vec<PathBuf>) { FILES.lock().unwrap().extend(paths) }

pub fn take() -> Vec<PathBuf> { std::mem::take(&mut FILES.lock().unwrap()) }

/// Папка внутри настроек пользователя: ни по сети, ни с чужой страницы сюда ничего не положить.
fn inbox() -> Option<PathBuf> { crate::host::config("open") }

/// Начинает принимать файлы из меню.
pub fn listen(waker: cpui::Waker) {
    #[cfg(target_os = "macos")]
    mac::register(waker.clone());
    #[cfg(windows)]
    let _ = register();
    let Some(inbox) = inbox() else { return };
    thread::spawn(move || loop {
        let paths = receive(&inbox);
        if !paths.is_empty() { add(paths); waker.wake() }
        thread::sleep(Duration::from_millis(500));
    });
}

/// Передаёт файлы уже запущенному LanDrop. false — их никто не забрал.
pub fn hand_over(paths: &[PathBuf]) -> bool { inbox().is_some_and(|inbox| give(&inbox, paths, Duration::from_secs(5))) }

fn give(inbox: &Path, paths: &[PathBuf], wait: Duration) -> bool {
    let part = inbox.join(format!("{}.part", std::process::id()));
    let ready = part.with_extension("json");
    let write = || {
        fs::create_dir_all(inbox)?;
        fs::write(&part, serde_json::to_vec(paths)?)?;
        fs::rename(&part, &ready)
    };
    let written: std::io::Result<()> = write();
    if written.is_err() { return false }
    for _ in 0..wait.as_millis() / 50 {
        if !ready.exists() { return true }
        thread::sleep(Duration::from_millis(50));
    }
    fs::remove_file(&ready).is_err() // не удалился — значит, забрали в последний миг
}

fn receive(inbox: &Path) -> Vec<PathBuf> {
    let ready = fs::read_dir(inbox).into_iter().flatten().flatten().map(|entry| entry.path()).filter(|path| path.extension().is_some_and(|e| e == "json"));
    ready.filter_map(|path| {
        let content = fs::read(&path).ok()?;
        fs::remove_file(&path).ok()?;
        serde_json::from_slice::<Vec<PathBuf>>(&content).ok()
    }).flatten().collect()
}

/// Программа без установщика, поэтому записывает себя в меню Проводника при каждом запуске: её могли перенести.
#[cfg(windows)]
fn register() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let exe = std::env::current_exe()?.display().to_string();
    for kind in ["*", "Directory"] {
        let key = windows_registry::CURRENT_USER.create(format!(r"Software\Classes\{kind}\shell\LanDrop"))?;
        key.set_string("", "Отправить через LanDrop")?;
        key.set_string("Icon", &exe)?;
        key.create("command")?.set_string("", format!("\"{exe}\" \"%1\""))?;
    }
    Ok(())
}

/// Служба из Info.plist: Finder сам запускает программу и передаёт ей файлы.
#[cfg(target_os = "macos")]
mod mac {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject};
    use objc2::{AnyThread, ClassType, DefinedClass, MainThreadMarker, define_class, msg_send};
    use objc2_app_kit::{NSApplication, NSPasteboard, NSPasteboardURLReadingFileURLsOnlyKey};
    use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSURL};

    define_class!(
        // SAFETY: у NSObject нет требований к наследникам, Drop у класса нет.
        #[unsafe(super(NSObject))]
        #[ivars = cpui::Waker]
        struct Service;

        impl Service {
            #[unsafe(method(sendFiles:userData:error:))]
            fn send_files(&self, board: &NSPasteboard, _data: Option<&NSString>, _error: *mut *mut NSString) {
                let only_files = NSNumber::new_bool(true);
                // SAFETY: ключ и значение того вида, который описан в AppKit.
                let urls = unsafe {
                    let options = NSDictionary::from_slices(&[NSPasteboardURLReadingFileURLsOnlyKey], &[only_files.as_ref()]);
                    board.readObjectsForClasses_options(&NSArray::from_slice(&[NSURL::class()]), Some(&options))
                };
                super::add(urls.iter().flatten().filter_map(|url| url.downcast::<NSURL>().ok()?.to_file_path()).collect());
                self.ivars().wake();
            }
        }
    );

    pub fn register(waker: cpui::Waker) {
        let Some(main) = MainThreadMarker::new() else { return };
        let service = Service::alloc().set_ivars(waker);
        // SAFETY: обычная инициализация NSObject.
        let service: Retained<Service> = unsafe { msg_send![super(service), init] };
        let object: &AnyObject = service.as_ref();
        // SAFETY: у объекта есть метод, названный в Info.plist.
        unsafe { NSApplication::sharedApplication(main).setServicesProvider(Some(object)) };
        std::mem::forget(service); // нужен до конца работы программы
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_reach_the_running_copy() {
        let inbox = std::env::temp_dir().join(format!("landrop-open-{}", std::process::id()));
        let paths = [PathBuf::from("/a/отчёт 1.pdf"), PathBuf::from("/b")];
        assert!(!give(&inbox, &paths, Duration::from_millis(100)));
        assert!(receive(&inbox).is_empty(), "незабранное не должно всплыть позже");
        let giver = { let (inbox, paths) = (inbox.clone(), paths.clone()); thread::spawn(move || give(&inbox, &paths, Duration::from_secs(5))) };
        let mut got = Vec::new();
        while got.is_empty() { got = receive(&inbox) }
        assert_eq!(got, paths);
        assert!(giver.join().unwrap());
        fs::remove_dir_all(&inbox).unwrap();
    }
}
