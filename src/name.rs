//! Постоянный адрес: LanDrop отвечает устройствам в сети, кто здесь landrop.local (mDNS).
//! Имя одно на сеть: если его держит LanDrop на другом компьютере, этот ждёт, пока оно освободится.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use mdns_sd::{DaemonEvent, IfKind, RRType, ServiceDaemon, ServiceEvent, ServiceInfo};

const SERVICE: &str = "_landrop._tcp.local.";
const HOST: &str = "landrop.local.";

/// Пока это значение живо, имя работает.
pub struct Name(ServiceDaemon);

enum Event { Found(ServiceEvent), Own(DaemonEvent) }

/// changed получает наш адрес, когда имя занято нами, и адрес другого LanDrop, когда оно занято им. Первый вызов значит, что поиск закончен.
pub fn announce(port: u16, changed: impl Fn(Option<String>, Option<String>) + Send + 'static) -> mdns_sd::Result<Name> {
    let name = Name(ServiceDaemon::new()?);
    let daemon = name.0.clone();
    daemon.disable_interface(IfKind::IPv6)?; // сервер слушает только IPv4
    let (own, found) = (daemon.monitor()?, daemon.browse(SERVICE)?);
    // Своё имя у каждого запуска, чтобы отличать себя от других.
    let mut service = ServiceInfo::new(SERVICE, &format!("LanDrop {}", crate::server::random_id()), HOST, "", port, None)?.enable_addr_auto();
    service.set_host_ttl(10)?; // секунд; обычные 120 — и две минуты имя вело бы на прежний компьютер, если он пропал не попрощавшись
    let me = service.get_fullname().to_owned();
    let (send, events) = mpsc::channel();
    let also = send.clone();
    let listen = move |found: mdns_sd::Receiver<ServiceEvent>| {
        let send = also.clone();
        thread::spawn(move || for event in found { if send.send(Event::Found(event)).is_err() { return } });
    };
    thread::spawn(move || for event in own { if send.send(Event::Own(event)).is_err() { return } });
    listen(found);
    thread::spawn(move || {
        let mut other: Option<(String, String)> = None; // запись другого LanDrop и его адрес
        let mut ours = false;
        // Полсекунды ищем другой, прежде чем занять имя. Запрос может потеряться, а сама библиотека повторит его только через секунду.
        let mut pause = Duration::from_millis(170);
        let mut repeats = 2;
        loop {
            let event = if ours || other.is_some() { events.recv().map_err(|_| RecvTimeoutError::Disconnected) } else { events.recv_timeout(pause) };
            match event {
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) if repeats > 0 => {
                    repeats -= 1;
                    if let Ok(found) = daemon.browse(SERVICE) { listen(found) }
                }
                Err(RecvTimeoutError::Timeout) => {
                    ours = daemon.register(service.clone()).is_ok();
                    changed(None, None); // других нет, а своё имя появится чуть позже
                }
                Ok(Event::Found(ServiceEvent::ServiceResolved(s))) if s.host.eq_ignore_ascii_case(HOST) && !s.fullname.eq_ignore_ascii_case(&me) => {
                    // По IP, а не по имени: на части компьютеров имена .local не открываются.
                    let Some(ip) = s.get_addresses_v4().into_iter().min_by_key(|ip| (!ip.is_private(), *ip)) else { continue };
                    let new = Some((s.fullname.clone(), format!("http://{ip}:{}", s.port)));
                    if other == new { continue }
                    other = new;
                    repeats = 0; // нашли; когда он закроется, переспрашивать незачем
                    if !ours { changed(None, other.clone().map(|o| o.1)) }
                }
                Ok(Event::Found(ServiceEvent::ServiceRemoved(_, gone))) if other.as_ref().is_some_and(|o| o.0.eq_ignore_ascii_case(&gone)) => {
                    other = None;
                    pause = Duration::from_secs(1);
                    if !ours { changed(None, None) }
                }
                // Имя заняли раньше нас: уступаем, landrop-2.local никто не знает.
                Ok(Event::Own(DaemonEvent::NameChange(change))) if ours && change.rr_type == RRType::A => {
                    let _ = daemon.unregister(&me);
                    ours = false;
                    pause = Duration::from_secs(5);
                    changed(None, other.clone().map(|o| o.1));
                }
                Ok(Event::Own(DaemonEvent::Announce(..))) if ours => changed(Some(format!("http://{}:{port}", HOST.trim_end_matches('.'))), None),
                _ => {}
            }
        }
    });
    Ok(name)
}

impl Drop for Name {
    /// Прощается с сетью: иначе устройства ещё искали бы LanDrop на прежнем месте.
    fn drop(&mut self) {
        if let Ok(done) = self.0.shutdown() { let _ = done.recv_timeout(Duration::from_secs(1)); }
    }
}
