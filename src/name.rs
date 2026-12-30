//! Постоянный адрес: LanDrop отвечает устройствам в сети, кто здесь landrop.local (mDNS).

use std::time::Duration;

use mdns_sd::{DaemonEvent, IfKind, RRType, ServiceDaemon, ServiceInfo};

/// Пока это значение живо, имя работает.
pub struct Name(ServiceDaemon);

/// ready получает адрес, когда имя готово, и ещё раз, если его пришлось сменить: второй LanDrop в сети станет landrop-2.local.
pub fn announce(port: u16, ready: impl Fn(String) + Send + 'static) -> mdns_sd::Result<Name> {
    let name = Name(ServiceDaemon::new()?);
    name.0.disable_interface(IfKind::IPv6)?; // сервер слушает только IPv4
    let events = name.0.monitor()?;
    let mut host = "landrop.local.".to_owned();
    name.0.register(ServiceInfo::new("_landrop._tcp.local.", "LanDrop", &host, "", port, None)?.enable_addr_auto())?;
    std::thread::spawn(move || for event in events {
        match event {
            DaemonEvent::NameChange(change) if change.rr_type == RRType::A => host = change.new_name,
            DaemonEvent::Announce(..) => ready(format!("http://{}:{port}", host.trim_end_matches('.'))),
            _ => {}
        }
    });
    Ok(name)
}

impl Drop for Name {
    /// Прощается с сетью: иначе устройства ещё пару минут искали бы LanDrop на прежнем месте.
    fn drop(&mut self) {
        if let Ok(done) = self.0.shutdown() { let _ = done.recv_timeout(Duration::from_secs(1)); }
    }
}
