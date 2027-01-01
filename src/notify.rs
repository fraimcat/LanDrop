//! Системные уведомления о входящих и загруженных файлах, пока окно LanDrop не на виду.

#[cfg(target_os = "macos")]
pub fn show(id: &str, title: &str, body: &str) {
    use objc2_foundation::{NSBundle, NSString};
    use objc2_user_notifications::{UNAuthorizationOptions, UNMutableNotificationContent, UNNotificationRequest, UNNotificationSound, UNUserNotificationCenter};

    // Уведомления бывают только у приложений: запущенную из консоли программу система здесь завершила бы.
    if NSBundle::mainBundle().bundleIdentifier().is_none() { return }
    let [id, title, body] = [id, title, body].map(NSString::from_str);
    // Разрешение система спрашивает один раз, при первом входящем.
    let allowed = block2::RcBlock::new(move |allowed: objc2::runtime::Bool, _| {
        if !allowed.as_bool() { return }
        let content = UNMutableNotificationContent::new();
        content.setTitle(&title);
        content.setBody(&body);
        content.setSound(Some(&UNNotificationSound::defaultSound()));
        // Одинаковый номер: новое уведомление заменяет прежнее, а не копится.
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(&id, &content, None);
        UNUserNotificationCenter::currentNotificationCenter().addNotificationRequest_withCompletionHandler(&request, None);
    });
    UNUserNotificationCenter::currentNotificationCenter()
        .requestAuthorizationWithOptions_completionHandler(UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound, &allowed);
}

#[cfg(not(target_os = "macos"))]
pub fn show(_id: &str, title: &str, body: &str) {
    let mut notification = notify_rust::Notification::new();
    // В Linux текст уведомления может быть разметкой, а имя файла приходит от другого устройства.
    #[cfg(target_os = "linux")]
    let body = &body.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    #[cfg(target_os = "linux")]
    notification.appname("LanDrop").icon("landrop");
    #[cfg(windows)]
    {
        const ID: &str = "LanDrop";
        // Без этой записи Windows не показывает уведомления программ, у которых нет установщика.
        let _ = windows_registry::CURRENT_USER.create(format!(r"Software\Classes\AppUserModelId\{ID}")).and_then(|key| key.set_string("DisplayName", "LanDrop"));
        notification.app_id(ID);
    }
    notification.summary(title).body(body);
    // Служба уведомлений может отвечать долго, окно её не ждёт.
    std::thread::spawn(move || { let _ = notification.show(); });
}
