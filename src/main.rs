// На Windows программа не открывает лишнее окно консоли.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod host;
mod name;
mod notify;
mod open;
mod preview;
mod server;
#[cfg(test)]
mod tests;
mod update;
mod window;
mod zip;

use std::io::ErrorKind;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use qrcode::{QrCode, render::unicode::Dense1x2};
use host::Host;
use server::{App, Options};
use tokio::sync::watch;
use update::Update;
use window::Screen;

/// Адреса этого компьютера: (имя адаптера, IPv4).
fn addresses() -> Vec<(String, IpAddr)> {
    // Виртуальные адаптеры и VPN — в конец: по их адресам телефон обычно не достучится.
    const VIRTUAL: [&str; 17] = ["utun", "tun", "tap", "wg", "ppp", "docker", "br-", "veth", "virbr", "vmnet", "vboxnet", "bridge", "vethernet", "vmware", "virtualbox", "tailscale", "zt"];
    let mut list: Vec<_> = if_addrs::get_if_addrs().unwrap_or_default().into_iter()
        // 240.0.0.0 и выше в сетях не бывает: такие адреса раздают себе программы-прокси.
        .filter(|a| matches!(a.ip(), IpAddr::V4(ip) if ip.octets()[0] < 240) && !a.is_loopback()).map(|a| { let ip = a.ip(); (a.name, ip) }).collect();
    list.sort_by_key(|(name, ip)| {
        let (name, ip) = (name.to_lowercase(), ip.to_string());
        let far = VIRTUAL.iter().any(|v| name.starts_with(v)) || ip.starts_with("169.254.");
        far as u8 * 2 + !ip.starts_with("192.168.") as u8
    });
    list
}

/// Без постоянного имени LanDrop работает как раньше, по адресу с цифрами.
fn announce(app: &Arc<App>, port: u16) -> Option<name::Name> {
    let found = app.clone();
    let name = name::announce(port, move |ours, other| {
        if let Some(url) = &other { println!("LanDrop уже открыт на другом компьютере: {url}") }
        found.set_address(ours, other);
    }).inspect_err(|e| eprintln!("Имя landrop.local недоступно: {e}")).ok();
    if name.is_none() { app.set_address(None, None) }
    name
}

fn main() {
    // В Wayland библиотека окон не принимает перетаскивание файлов, а в X11 (XWayland) принимает.
    // shortcut: при дробном масштабе экрана XWayland бывает чуть размытым; убрать, когда winit научится перетаскиванию в Wayland.
    #[cfg(target_os = "linux")]
    if std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty()) {
        // SAFETY: другие потоки ещё не запущены.
        unsafe { std::env::remove_var("WAYLAND_DISPLAY"); std::env::remove_var("WAYLAND_SOCKET") }
    }
    let port: u16 = std::env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(8000);
    let (flags, files): (Vec<_>, Vec<_>) = std::env::args_os().skip(1).partition(|a| a == "--console");
    let console = !flags.is_empty();
    // Файлы из меню Проводника или файлового менеджера.
    let files: Vec<PathBuf> = files.into_iter().filter_map(|file| std::path::absolute(file).ok()).filter(|file| file.exists()).collect();
    let runtime = tokio::runtime::Runtime::new().expect("не удалось запустить потоки");

    let listener = runtime.block_on(tokio::net::TcpListener::bind(("0.0.0.0", port))).map_err(|e| match e.kind() {
        ErrorKind::AddrInUse if console => format!("Порт {port} занят. Укажите другой, например: PORT=8080"),
        ErrorKind::AddrInUse => format!("Порт {port} занят. Возможно, LanDrop уже запущен."),
        _ => format!("Не удалось запустить сервер: {e}"),
    });
    let port = listener.as_ref().ok().and_then(|l| l.local_addr().ok()).map_or(port, |a| a.port());
    let addresses = addresses();
    let urls: Vec<String> = addresses.iter().map(|(_, ip)| format!("http://{ip}:{port}")).collect();
    let options = Options {
        grace: Duration::from_secs(10),
        answer: Duration::from_secs(30),
        stall: Duration::from_secs(120),
        devices: host::config("devices.json"),
    };

    if !console {
        if listener.is_err() && !files.is_empty() && open::hand_over(&files) { return }
        open::add(files);
        let (waker, wake) = watch::channel(None::<cpui::Waker>);
        let target = update::target();
        let update = Update::check({
            let wake = wake.clone();
            move || if let Some(waker) = &*wake.borrow() { waker.wake() }
        });
        let mut name = None;
        let server = listener.map(|listener| {
            let app = App::new(options, |_| {});
            runtime.spawn(app.clone().serve(listener));
            name = announce(&app, port);
            if urls.is_empty() { app.set_address(None, None) } // без сети искать негде
            let host = Host::new(app, dirs::download_dir().unwrap_or_else(std::env::temp_dir), runtime.handle().clone());
            runtime.spawn(host.clone().run(move || if let Some(waker) = &*wake.borrow() { waker.wake() }));
            Screen::new(host, urls, update.clone())
        });
        if let Err(e) = window::run(server, waker) {
            eprintln!("Не удалось открыть окно: {e}\nБез окна: landrop --console");
            std::process::exit(1);
        }
        drop(name); // до перезапуска: новой версии нужно то же имя
        runtime.shutdown_timeout(Duration::from_secs(1)); // недокачанные файлы удаляются
        update.restart(target);
        return;
    }

    let listener = listener.unwrap_or_else(|message| {
        eprintln!("{message}");
        std::process::exit(1);
    });
    let show_code = move |app: &App| {
        if let Some(url) = urls.first() {
            // Токен идёт после #, поэтому не попадает в запросы и предпросмотры ссылок.
            let url = format!("{url}/#t={}", app.token());
            // Цвета наоборот: в консоли символы светлые, а фон обычно тёмный.
            let code = QrCode::new(&url).unwrap().render::<Dense1x2>().dark_color(Dense1x2::Light).light_color(Dense1x2::Dark).build();
            println!("\n{code}\n\n{url}\n");
        }
    };
    let app = App::new(options, {
        let show_code = show_code.clone();
        move |app| {
            println!("\nПо QR-коду вошло устройство. Новый код для следующего:");
            show_code(app);
        }
    });
    println!("\nLanDrop запущен\n\nНа этом компьютере:  http://localhost:{port}");
    if addresses.is_empty() {
        println!("Локальная сеть не найдена: подключитесь к Wi-Fi или кабелю и перезапустите LanDrop.");
    } else {
        println!("С других устройств:  http://landrop.local:{port}, а если не открывается:");
        for (name, ip) in &addresses { println!("  http://{ip}:{port}  ({name})") }
    }
    println!("\nPIN-код: {}", app.pin);
    show_code(&app);
    let _name = announce(&app, port);
    runtime.block_on(app.serve(listener));
}
