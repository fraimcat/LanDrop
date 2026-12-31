//! Постоянный адрес: LanDrop отвечает устройствам в сети, кто здесь landrop.local (mDNS).
//! Имя одно на сеть: если его держит LanDrop на другом компьютере, этот ждёт, пока оно освободится.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use if_addrs::IfAddr;
use mdns_sd::{DaemonEvent, IfKind, RRType, ServiceDaemon, ServiceEvent, ServiceInfo};
use socket2::{Domain, SockRef, Socket, Type};

const SERVICE: &str = "_landrop._tcp.local.";
const HOST: &str = "landrop.local.";

/// Пока это значение живо, имя работает.
pub struct Name(ServiceDaemon, Arc<State>);

#[derive(Default)]
struct State { ours: AtomicBool, closed: AtomicBool }

enum Event { Found(ServiceEvent), Own(DaemonEvent), Freed }

/// changed получает наш адрес, когда имя занято нами, и адрес другого LanDrop, когда оно занято им. Первый вызов значит, что поиск закончен.
pub fn announce(port: u16, changed: impl Fn(Option<String>, Option<String>) + Send + 'static) -> mdns_sd::Result<Name> {
    let name = Name(ServiceDaemon::new()?, Arc::default());
    let daemon = name.0.clone();
    daemon.disable_interface(IfKind::IPv6)?; // сервер слушает только IPv4
    let (own, found) = (daemon.monitor()?, daemon.browse(SERVICE)?);
    // Своё имя у каждого запуска, чтобы отличать себя от других.
    let mut service = ServiceInfo::new(SERVICE, &format!("LanDrop {}", crate::server::random_id()), HOST, "", port, None)?.enable_addr_auto();
    service.set_host_ttl(10)?; // секунд; обычные 120 — и две минуты имя вело бы на прежний компьютер, если он пропал не попрощавшись
    let me = service.get_fullname().to_owned();
    let (send, events) = mpsc::channel();
    let also = send.clone();
    let freed = send.clone();
    let listen = move |found: mdns_sd::Receiver<ServiceEvent>| {
        let send = also.clone();
        thread::spawn(move || for event in found { if send.send(Event::Found(event)).is_err() { return } });
    };
    thread::spawn(move || for event in own { if send.send(Event::Own(event)).is_err() { return } });
    listen(found);
    let state = name.1.clone();
    let shared = state.clone();
    thread::spawn(move || if let Err(e) = answer_directly(&shared, || { let _ = freed.send(Event::Freed); }) { eprintln!("Имя landrop.local отвечает только всей сети сразу: {e}") });
    thread::spawn(move || {
        let mut other: Option<(String, String)> = None; // запись другого LanDrop и его адрес
        let mut ours = false;
        // Полсекунды ищем другой, прежде чем занять имя. Запрос может потеряться, а сама библиотека повторит его только через секунду.
        let mut pause = Duration::from_millis(170);
        let mut repeats = 2;
        loop {
            state.ours.store(ours, Ordering::Relaxed);
            let event = if ours || other.is_some() { events.recv().map_err(|_| RecvTimeoutError::Disconnected) } else { events.recv_timeout(pause) };
            match event {
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) if repeats > 0 => {
                    repeats -= 1;
                    if let Ok(found) = daemon.browse(SERVICE) { listen(found) }
                }
                Err(RecvTimeoutError::Timeout) => {
                    ours = daemon.register(service.clone()).is_ok();
                    pause = Duration::from_secs(5); // не вышло или уступили — следующая попытка позже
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
                    pause = Duration::ZERO;
                    if !ours { changed(None, None) }
                }
                // То же прощание, но услышанное сразу: библиотека сообщает о нём через секунду.
                Ok(Event::Freed) if other.is_some() => {
                    other = None;
                    pause = Duration::ZERO;
                    if !ours { changed(None, None) }
                }
                // Имя заняли раньше нас: уступаем, landrop-2.local никто не знает.
                Ok(Event::Own(DaemonEvent::NameChange(change))) if ours && change.rr_type == RRType::A => {
                    let _ = daemon.unregister(&me);
                    ours = false;
                    changed(None, other.clone().map(|o| o.1));
                }
                Ok(Event::Own(DaemonEvent::Announce(..))) if ours => changed(Some(format!("http://{}:{port}", HOST.trim_end_matches('.'))), None),
                _ => {}
            }
        }
    });
    Ok(name)
}

/// Отвечает лично тому, кто об этом просит, как iPhone. Библиотека отвечает только всей сети сразу, а такие ответы Wi-Fi теряет,
/// и телефон находил LanDrop не с первого раза. По той же причине повторяет, что LanDrop здесь: библиотека говорит это дважды,
/// а кто пропустил или спал, спросит снова не скоро: паузы между вопросами растут до минуты.
/// freed вызывается, когда LanDrop на другом компьютере прощается.
fn answer_directly(state: &State, freed: impl Fn()) -> std::io::Result<()> {
    const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, 5353)).into())?;
    let socket = UdpSocket::from(socket);
    socket.set_ttl(255)?; // с другим ответ не примут
    socket.set_multicast_ttl_v4(255)?;
    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
    let (mut packet, mut networks, mut checked) = ([0; 9000], Vec::new(), None::<Instant>);
    let (mut told, mut last) = (0, None::<Instant>);
    while !state.closed.load(Ordering::Relaxed) {
        // Wi-Fi могли сменить; повторный вход в ту же группу просто вернёт ошибку.
        if checked.is_none_or(|at| at.elapsed() > Duration::from_secs(5)) {
            checked = Some(Instant::now());
            networks = if_addrs::get_if_addrs().unwrap_or_default().into_iter()
                .filter_map(|i| match i.addr { IfAddr::V4(a) if !a.is_loopback() => Some((a.ip, a.netmask)), _ => None }).collect();
            for (ip, _) in &networks { let _ = socket.join_multicast_v4(&GROUP, ip); }
        }
        // Первые 10 секунд чаще: тогда его и ждут.
        let every = Duration::from_millis(if told < 20 { 500 } else { 2000 });
        if !state.ours.load(Ordering::Relaxed) {
            (told, last) = (0, None);
        } else if last.is_none_or(|at| at.elapsed() >= every) {
            (told, last) = (told + 1, Some(Instant::now()));
            for (ip, _) in &networks {
                if SockRef::from(&socket).set_multicast_if_v4(ip).is_ok() { let _ = socket.send_to(&answer(*ip), (GROUP, 5353)); }
            }
        }
        let Ok((len, SocketAddr::V4(from))) = socket.recv_from(&mut packet) else {
            thread::sleep(Duration::from_millis(10)); // ошибка сети может повторяться без ожидания
            continue;
        };
        if says_goodbye(&packet[..len]) { freed() }
        if state.closed.load(Ordering::Relaxed) || !state.ours.load(Ordering::Relaxed) || from.port() != 5353 || !asks_directly(&packet[..len]) { continue }
        // Адрес той сети, из которой спросили.
        let near = networks.iter().find(|(ip, mask)| ip != from.ip() && ip.to_bits() & mask.to_bits() == from.ip().to_bits() & mask.to_bits());
        if let Some((ip, _)) = near { let _ = socket.send_to(&answer(*ip), from); }
    }
    Ok(())
}

fn short(packet: &[u8], at: usize) -> Option<u16> { Some(u16::from_be_bytes([*packet.get(at)?, *packet.get(at + 1)?])) }

/// Имя и место после него. Повтор имени записывают ссылкой на первое.
fn read_name(packet: &[u8], start: usize) -> Option<(String, usize)> {
    let (mut at, mut end, mut text) = (start, None, String::new());
    for _ in 0..64 {
        match *packet.get(at)? as usize {
            0 => return Some((text, end.unwrap_or(at + 1))),
            len @ 1..64 => {
                text.push_str(&String::from_utf8_lossy(packet.get(at + 1..at + 1 + len)?));
                text.push('.');
                at += 1 + len;
            }
            192.. => { end = end.or(Some(at + 2)); at = (short(packet, at)? & 0x3fff) as usize; }
            _ => return None,
        }
    }
    None
}

/// Просят ли в вопросе о нашем имени ответить лично (RFC 6762, раздел 5.4).
fn asks_directly(packet: &[u8]) -> bool {
    let find = || {
        if short(packet, 2)? & 0x8000 != 0 { return None } // это ответ, а не вопрос
        let mut at = 12;
        for _ in 0..short(packet, 4)? {
            let (text, end) = read_name(packet, at)?;
            if text.eq_ignore_ascii_case(HOST) && short(packet, end + 2)? & 0x8000 != 0 { return Some(()) }
            at = end + 4;
        }
        None
    };
    find().is_some()
}

/// Прощается ли LanDrop: у записи о нём (PTR) срок стал нулевым (RFC 6762, раздел 10.1).
fn says_goodbye(packet: &[u8]) -> bool {
    let find = || {
        if short(packet, 2)? & 0x8000 == 0 { return None }
        let mut at = 12;
        for _ in 0..short(packet, 4)? { at = read_name(packet, at)?.1 + 4 }
        for _ in 0..short(packet, 6)? {
            let (text, end) = read_name(packet, at)?;
            let ttl = (short(packet, end + 4)?, short(packet, end + 6)?);
            if text.eq_ignore_ascii_case(SERVICE) && short(packet, end)? == 12 && ttl == (0, 0) { return Some(()) }
            at = end + 10 + short(packet, end + 8)? as usize;
        }
        None
    };
    find().is_some()
}

/// Наш адрес и запись NSEC: других адресов, вроде IPv6, у имени нет, ждать их незачем.
fn answer(ip: Ipv4Addr) -> Vec<u8> {
    let mut name: Vec<u8> = HOST.trim_end_matches('.').split('.').flat_map(|part| [&[part.len() as u8], part.as_bytes()].concat()).collect();
    name.push(0);
    let record = |kind: u8, data: &[u8]| [&name[..], &[0, kind, 0x80, 1, 0, 0, 0, 10, 0, data.len() as u8], data].concat();
    [vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 1], record(1, &ip.octets()), record(47, &[&name[..], &[0, 1, 0x40]].concat())].concat()
}

impl Drop for Name {
    /// Прощается с сетью: иначе устройства ещё искали бы LanDrop на прежнем месте.
    fn drop(&mut self) {
        self.1.closed.store(true, Ordering::Relaxed); // иначе после прощания он ещё успел бы сказать, что здесь
        if let Ok(done) = self.0.shutdown() { let _ = done.recv_timeout(Duration::from_secs(1)); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_question_about_our_name_gets_a_direct_answer() {
        // Как спрашивает iPhone: HTTPS, AAAA и A, имя целиком только в первом вопросе.
        let ask = |name: &str, unicast: u8, flags: u8| {
            let mut p = vec![0, 0, flags, 0, 0, 3, 0, 0, 0, 0, 0, 0];
            for part in name.trim_end_matches('.').split('.') { p.push(part.len() as u8); p.extend(part.as_bytes()) }
            p.extend([0, 0, 65, 0, 1, 192, 12, 0, 28, 0, 1, 192, 12, 0, 1, unicast, 1]);
            p
        };
        assert!(asks_directly(&ask(HOST, 0x80, 0)));
        assert!(asks_directly(&ask(&HOST.to_uppercase(), 0x80, 0)));
        assert!(!asks_directly(&ask(HOST, 0, 0)), "ответ всей сети");
        assert!(!asks_directly(&ask(HOST, 0x80, 0x84)), "чужой ответ");
        assert!(!asks_directly(&ask("other.local.", 0x80, 0)));
        // Обрезанный или зацикленный пакет не должен ронять поток.
        let whole = ask(HOST, 0x80, 0);
        for len in 0..whole.len() { assert!(!asks_directly(&whole[..len])) }
        assert!(!asks_directly(&[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 192, 12, 0, 1, 0x80, 1]));
    }

    #[test]
    fn a_goodbye_is_a_landrop_record_with_no_time_left() {
        let record = |service: &str, ttl: u8, flags: u8| {
            let mut p = vec![0, 0, flags, 0, 0, 0, 0, 1, 0, 0, 0, 0];
            for part in service.trim_end_matches('.').split('.') { p.push(part.len() as u8); p.extend(part.as_bytes()) }
            p.extend([0, 0, 12, 0, 1, 0, 0, 0, ttl, 0, 4, 1, b'x', 192, 12]);
            p
        };
        assert!(says_goodbye(&record(SERVICE, 0, 0x84)));
        assert!(!says_goodbye(&record(SERVICE, 120, 0x84)), "объявление");
        assert!(!says_goodbye(&record(SERVICE, 0, 0)), "вопрос");
        assert!(!says_goodbye(&record("_other._tcp.local.", 0, 0x84)));
        let whole = record(SERVICE, 0, 0x84);
        for len in 0..30 { assert!(!says_goodbye(&whole[..len])) }
    }
}
