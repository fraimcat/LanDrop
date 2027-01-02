use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cpui::accesskit::Role;
use cpui::{Align, AppControl, Appearance, Attention, Bitmap, Color, Context, CursorIcon, FileDialog, IconName, Key, Motion, Offscreen, Options, Place, Rect, Response, Shortcut, Side, Sizing, Spring, Style, TextScale, Theme, Ui, Waker};
use qrcode::{Color as Module, QrCode};
use tokio::sync::watch;

use crate::host::{self, Batch, Host};
use crate::notify;
use crate::open as opened;
use crate::server::{Fail, MAX_TEXT, Peer, Status, TransferView, View};
use crate::update::{self, State, Update};

const PANEL: f32 = 312.0;
const MARGIN: f32 = 20.0;
const QR: f32 = 216.0;
/// QR-код, в который сворачивается панель подключения, и полоска с PIN-кодом под ним.
const SMALL_QR: f32 = 76.0;
const SMALL_PIN: f32 = 26.0;
const PIN_GAP: f32 = 6.0;
/// Кнопка темы и время, за которое новая тема расходится от неё кругом.
const THEME: f32 = 40.0;
const TURN: f32 = 0.55;
const MAC: bool = cfg!(target_os = "macos");
/// Полоска с кнопками окна там, где её высоту не задаёт система.
const BAR: f32 = 32.0;
const LIME: Color = Color::hex(0xc9f26b);
const INK: Color = Color::hex(0x1b2705);
const WHITE: Color = Color::hex(0xffffff);
const TRACK: Color = Color::hex(0x1d1d22);
const MAX_URLS: usize = 3;
/// Прилив в панели подключения: клетка, высота рассыпающегося края и размах плеска.
const DROP: f32 = 8.0;
const SHORE: f32 = 64.0;
const SWELL: f32 = 15.0;
/// Сколько видно, что устройство подключилось.
const WELCOME: Duration = Duration::from_millis(2100);

struct Window {
    server: Result<Screen, String>,
    /// Через него сервер будит окно при каждом изменении.
    waker: watch::Sender<Option<Waker>>,
}

impl cpui::App for Window {
    fn update(&mut self, app: &mut AppControl<'_>) {
        if app.windows().is_empty() { return app.quit() }
        if self.waker.borrow().is_none() {
            self.waker.send_replace(Some(app.waker()));
            if self.server.is_ok() { opened::listen(app.waker()) }
        }
        if let Ok(screen) = &mut self.server {
            screen.notify();
            // Скачанное обновление ждёт конца передач: перезапуск их оборвал бы.
            if !screen.host.app.busy() && screen.update.install() { return app.quit() }
            let files = opened::take();
            if !files.is_empty() {
                screen.staged.extend(files);
                app.focus_window(cpui::Window::MAIN);
            }
        }
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        match &mut self.server {
            // Окно рисует само себя в другой теме, в память.
            Ok(screen) if screen.drawing => screen.main(ui),
            Ok(screen) => {
                screen.ui(ui);
                if std::mem::take(&mut screen.turn) { self.turn(ui) }
            }
            Err(message) => ui.column().fill().p(24).items_center().justify_center().children(|ui| {
                ui.text(message).w_fill().text_align(Align::Center).selectable();
            }),
        }
    }
}

impl Window {
    /// Меняет тему: готовит окно в новой теме картинкой, а Screen::ui открывает её кругом поверх прежнего.
    fn turn(&mut self, ui: &mut Ui<'_>) {
        let dark = !ui.theme().is_dark();
        let (width, height) = ui.window_size();
        let picture = self.server.as_ref().is_ok_and(|screen| screen.animated).then(|| {
            let mut target = Offscreen::new(width, height, ui.scale_factor()).ok()?;
            let mut context = Context::new(theme(dark));
            context.set_text_scale(TextScale::Fixed(ui.theme().text_scale));
            context.set_title_bar_insets(ui.title_bar_insets());
            if let Ok(screen) = &mut self.server { screen.drawing = true }
            // Первый кадр узнаёт размеры, второй прокручивает список туда же, где он в окне.
            for _ in 0..3 { context.frame(&mut target, self); }
            if let Ok(screen) = &mut self.server { screen.drawing = false }
            let shot = target.snapshot();
            let rgba: Vec<u8> = shot.pixels.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8, 255]).collect();
            Bitmap::from_rgba(shot.width, shot.height, rgba)
        }).flatten();
        let Ok(screen) = &mut self.server else { return };
        if let Some(picture) = picture {
            // Содержимое под кругом до конца остаётся прежним. Система
            // сообщает свою тему с опозданием: смени мы её в конце, мелькнуло бы окно в старых цветах.
            ui.set_themes(still(!dark), still(!dark));
            screen.next = Some((picture, Instant::now()));
        }
        screen.set_dark(ui, dark);
        ui.request_repaint();
    }
}

pub struct Screen {
    host: Arc<Host>,
    update: Arc<Update>,
    urls: Vec<String>,
    name: String,
    text: String,
    /// В поле текста больше одной строки.
    two_rows: bool,
    /// Курсор стоит в поле текста.
    typing: bool,
    selected: Selected,
    /// Файлы из меню Finder или Проводника, которым ещё не выбрали получателя.
    staged: Vec<PathBuf>,
    /// Миниатюры по id передачи и тому, серая ли; None — не прочиталась.
    previews: HashMap<(String, bool), Option<Bitmap>>,
    logo: Bitmap,
    error: String,
    /// Панель подключения свёрнута в маленький QR-код.
    collapsed: bool,
    /// Узор передачи движется. Иначе вместо него ровная заливка.
    animated: bool,
    opened: Instant,
    /// Прилив уже поднялся: он делает это при открытии окна и каждый раз, когда панель разворачивают.
    risen: bool,
    /// Устройства, о подключении которых уже сказано.
    welcomed: HashSet<String>,
    welcome: Option<(String, Instant)>,
    /// Где в развёрнутой панели стоит QR-код: отсюда он улетает в угол и сюда возвращается.
    qr_bottom: f32,
    /// Входящие, о которых уже известно.
    seen: HashSet<String>,
    /// Закончившиеся входящие, о которых уже известно.
    told: HashSet<String>,
    /// Окно на переднем плане.
    focused: bool,
    unnoticed: bool,
    /// Когда последний раз нажимали «Вставить».
    pasted: Option<Instant>,
    /// Картинки из буфера и файлы, принятые сразу в буфер.
    temp: Option<tempfile::TempDir>,
    /// Тёмная ли тема у системы: узнаём при запуске, пока не включили свою.
    system_dark: Option<bool>,
    /// Под какую тему покрашен фон за окном.
    #[cfg(target_os = "macos")]
    behind: Option<bool>,
    /// Нажали кнопку темы.
    turn: bool,
    /// Окно рисуется в память, а не на экран.
    drawing: bool,
    /// Окно в новой теме и когда её круг начал расти.
    next: Option<(Bitmap, Instant)>,
    /// Насколько прокручено содержимое.
    scrolled: f32,
}

/// Кому отправлять: id устройств.
#[derive(Default)]
struct Selected {
    ids: Vec<String>,
    /// Выбрано само, а не человеком.
    auto: Option<String>,
    /// В прошлый раз в сети кто-то был.
    company: bool,
}

impl Selected {
    /// Первое появившееся устройство выбирается само.
    fn update(&mut self, devices: &[Peer]) {
        let had = std::mem::replace(&mut self.company, !devices.is_empty());
        if had || devices.iter().any(|d| self.ids.contains(&d.id)) { return }
        if let Some(first) = devices.first() {
            self.ids = vec![first.id.clone()];
            self.auto = Some(first.id.clone());
        }
    }

    fn set(&mut self, id: &str, on: bool, devices: &[Peer]) {
        // Выбранное само уступает место: иначе файл ушёл бы и ему.
        let auto = self.auto.take().filter(|_| on);
        // Ушедшие из сети забываются: вернувшись, они не должны незаметно стать получателями.
        self.ids.retain(|old| old != id && Some(old) != auto.as_ref() && devices.iter().any(|d| d.id == *old));
        if on { self.ids.push(id.into()) }
    }
}

impl Screen {
    pub fn new(host: Arc<Host>, urls: Vec<String>, update: Arc<Update>) -> Screen {
        let name = host.app.view(host.device).me.name;
        // Без сети QR-кода нет, и свёрнутую панель было бы нечем развернуть.
        let collapsed = !urls.is_empty() && host::saved("collapsed");
        Screen { host, update, urls, name, text: String::new(), two_rows: false, typing: false, selected: Selected::default(), staged: Vec::new(), previews: HashMap::new(), logo: logo(), error: String::new(), collapsed, animated: !host::saved("still"), opened: Instant::now(), risen: false, welcomed: HashSet::new(), welcome: None, qr_bottom: 0.0, seen: HashSet::new(), told: HashSet::new(), focused: true, unnoticed: false, pasted: None, temp: None, system_dark: None, #[cfg(target_os = "macos")] behind: None, turn: false, drawing: false, next: None, scrolled: 0.0 }
    }

    /// Сообщает о новых входящих и о том, чем закончились принятые. Работает и тогда, когда окно свёрнуто и не рисуется.
    fn notify(&mut self) {
        let transfers = self.host.app.view(self.host.device).transfers;
        let new: Vec<_> = transfers.iter().filter(|t| t.incoming && !self.seen.contains(&t.id)).collect();
        if let (Some(t), false) = (new.last(), self.focused) {
            let body = match &t.text {
                _ if new.len() > 1 => format!("Новых: {}", new.len()),
                Some(text) => text.chars().take(200).collect(),
                None => format!("{} · {}", t.name, size(t)),
            };
            notify::show("incoming", &t.peer, &body);
            self.unnoticed = true;
        }
        let files = || transfers.iter().filter(|t| t.incoming && t.text.is_none());
        let ended = files().filter(|t| matches!(t.status, Status::Done | Status::Canceled | Status::Failed)).map(|t| t.id.clone()).collect();
        let ended = news(&mut self.told, ended, self.focused);
        for t in files().filter(|t| ended.contains(&t.id)) {
            let title = match t.status {
                Status::Done if self.host.copied(&t.id) == Some(true) => "Скопировано, можно вставить",
                Status::Done => "Загружено",
                _ => "Не загружено",
            };
            let reason = t.reason.map(|reason| format!("\n{reason}")).unwrap_or_default();
            notify::show(&t.id, title, &format!("{} · от: {}{reason}", t.name, t.peer));
            self.unnoticed = true;
        }
        self.seen = transfers.into_iter().filter(|t| t.incoming).map(|t| t.id).collect();
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        self.focused = ui.window_focused();
        if let Some(problem) = self.host.problem.lock().unwrap().take() { self.error = problem }
        #[cfg(target_os = "macos")]
        if self.behind != Some(ui.theme().is_dark()) {
            self.behind = Some(ui.theme().is_dark());
            paint_behind(ui.theme().is_dark());
        }
        if std::mem::take(&mut self.unnoticed) { ui.request_attention(Attention::Informational) }
        if self.system_dark.is_none() {
            self.system_dark = Some(ui.theme().is_dark());
            if let Some(dark) = [true, false].into_iter().find(|&dark| host::saved(theme_name(dark))) { self.set_dark(ui, dark) }
        }
        if self.next.take_if(|(_, since)| since.elapsed().as_secs_f32() >= TURN).is_some() {
            ui.set_themes(still(false), still(true));
            ui.set_themes(theme(false), theme(true));
        }
        let searching = self.host.app.searching();
        let ready = ui.animate("ready", if searching { 0.0 } else { 1.0 });
        // Начатую передачу сообщение не закрывает.
        if let Some(url) = self.host.app.other().filter(|_| !self.host.app.busy()) { self.elsewhere(ui, &url) } else if !searching { self.main(ui) }
        if ready < 1.0 { self.splash(ui, 1.0 - ready) }
        if let Some((picture, since)) = &self.next {
            let (width, height) = ui.window_size();
            let time = (since.elapsed().as_secs_f32() / TURN).min(1.0);
            let (x, y) = (MARGIN + THEME / 2.0, height - MARGIN - THEME / 2.0);
            let radius = (width - x).hypot(y) * time * time * (3.0 - 2.0 * time);
            ui.overlay(Place::Fill).children(|ui| {
                ui.stack().absolute().left(x - radius).top(y - radius).w(radius * 2.0).h(radius * 2.0).rounded(radius).overflow_hidden().children(|ui| {
                    ui.stack().absolute().left(radius - x).top(radius - y).children(|ui| { ui.image(picture).size(width, height); });
                });
            });
            ui.request_repaint();
        }
    }

    /// Тема как у системы не запоминается: окно и дальше меняется вместе с ней.
    fn set_dark(&mut self, ui: &mut Ui<'_>, dark: bool) {
        let own = self.system_dark != Some(dark);
        ui.set_appearance(match dark { _ if !own => Appearance::System, true => Appearance::Dark, false => Appearance::Light });
        for name in [true, false] { host::save(theme_name(name), own && name == dark) }
    }

    /// Солнце зовёт светлую тему, луна — тёмную.
    fn theme_button(&mut self, ui: &mut Ui<'_>) {
        const SUN: [u16; 12] = [0x060, 0x462, 0x204, 0x0f0, 0x1f8, 0xdfb, 0xdfb, 0x1f8, 0x0f0, 0x204, 0x462, 0x060];
        const MOON: [u16; 12] = [0x0e0, 0x380, 0x700, 0x700, 0xf00, 0xf00, 0xf81, 0xfc7, 0x7fe, 0x7fe, 0x3fc, 0x0f0];
        let theme = ui.theme();
        let (art, label) = if theme.is_dark() { (SUN, "Светлая тема") } else { (MOON, "Тёмная тема") };
        ui.stack().absolute().bottom(MARGIN).left(MARGIN).children(|ui| {
            let button = ui.canvas(THEME, THEME).rounded(theme.radius).keys(&[Key::Enter, Key::Space]).aria_role(Role::Button).aria_label(label).paint(|p| {
                p.rounded(Rect::new(0.0, 0.0, THEME, THEME), theme.radius, theme.border);
                p.rounded(Rect::new(1.0, 1.0, THEME - 2.0, THEME - 2.0), theme.radius - 1.0, theme.surface);
                for (y, row) in art.iter().enumerate() {
                    for x in (0..12).filter(|x| row >> (11 - x) & 1 == 1) { p.rect(Rect::new(8.0 + x as f32 * 2.0, 8.0 + y as f32 * 2.0, 2.0, 2.0), theme.foreground) }
                }
            });
            if button.hovered() { ui.set_cursor(CursorIcon::Pointer) }
            if self.next.is_none() && (button.clicked() || ui.key_pressed_on(&button, Key::Enter) || ui.key_pressed_on(&button, Key::Space)) { self.turn = true }
        });
    }

    /// Пока не известно, открыт ли LanDrop на другом компьютере: иначе обычное окно мелькнуло бы перед сообщением об этом.
    fn splash(&self, ui: &mut Ui<'_>, opacity: f32) {
        const COLUMNS: f32 = 40.0;
        const WAVE: f32 = 16.0;
        let background = ui.theme().background;
        if self.animated { ui.request_repaint() }
        let head = (self.opened.elapsed().as_secs_f32() * 1.6 % 1.4) * COLUMNS;
        ui.overlay(Place::Fill).center().bg(background).opacity(opacity).children(|ui| {
            title_bar(ui);
            ui.column().gap(16).items_center().children(|ui| {
                ui.title("LanDrop");
                if !self.animated { return }
                ui.stack().w(COLUMNS * 4.0).h(12).rounded(6).overflow_hidden().bg_surface().children(|ui| {
                    ui.canvas(COLUMNS * 4.0, 12).pointer_events_none().paint(|p| for y in 0..3 {
                        for x in 0..COLUMNS as usize {
                            let (x, y) = (x as f32, y as f32);
                            let behind = head - x;
                            if !(0.0..=WAVE).contains(&behind) || 1.0 - (behind / WAVE * 2.0 - 1.0).abs() < noise(x, y) * 0.8 { continue }
                            p.rect(Rect::new(x * 4.0, y * 4.0, 4.0, 4.0), lime(x, y));
                        }
                    });
                });
            });
        });
    }

    fn main(&mut self, ui: &mut Ui<'_>) {
        let view = self.host.app.view(self.host.device);
        self.previews.retain(|(id, _), _| view.transfers.iter().any(|t| t.id == *id));
        for t in view.transfers.iter().filter(|t| t.preview) {
            self.previews.entry((t.id.clone(), is_gray(t))).or_insert_with(|| {
                let photo = Bitmap::from_png(&self.host.app.preview(&t.id)?).ok()?;
                if !is_gray(t) { return Some(photo) }
                let (width, height) = photo.size();
                let pixels: Vec<u8> = photo.rgba().chunks_exact(4).flat_map(|p| { let v = gray([p[0], p[1], p[2]]); [v, v, v, p[3]] }).collect();
                Bitmap::from_rgba(width, height, pixels)
            });
        }
        self.selected.update(&view.devices);
        for device in &view.devices {
            if self.welcomed.insert(device.id.clone()) { self.welcome = Some((device.name.clone(), Instant::now())) }
        }
        // 0 — панель подключения развёрнута, 1 — свёрнута в маленький QR-код поверх содержимого.
        let k = ui.animate_with("connect", if self.collapsed { 1.0 } else { 0.0 }, Motion::new(0.45).cubic_bezier(0.3, 0.0, 0.0, 1.0));
        let bar = bar_height(ui);
        ui.stack().fill().children(|ui| {
            ui.row().fill().p(MARGIN).pt(MARGIN + bar).pr(4.0 + (PANEL + MARGIN) * (1.0 - k)).children(|ui| {
                // Справа место для полосы прокрутки, чтобы она не ложилась на кнопки, снизу — чтобы конец списка выходил из-под кнопки темы и QR-кода.
                let below = THEME + 16.0 + (SMALL_QR + PIN_GAP + SMALL_PIN - THEME) * k;
                let (_, area) = ui.scroll().w_fill().h_fill().pr(16).pb(below).gap(24).children_with_response(|ui| {
                    self.send(ui, &view);
                    self.feed(ui, &view);
                });
                if self.drawing { ui.set_scroll_offset(&area, self.scrolled) } else if let Some(now) = ui.scroll_metrics(&area) { self.scrolled = now.offset }
            });
            self.connect(ui, k);
            self.theme_button(ui);
            title_bar(ui);
        });
        self.known(ui);
        let shown = ui.animate("drop", if ui.files_hovering() { 1.0 } else { 0.0 });
        if shown > 0.0 {
            ui.overlay(Place::Fill).center().bg(LIME).opacity(shown * 0.96).children(|ui| {
                ui.text("Отпустите файлы").text_size(64).font_bold().text_color(INK);
            });
        }
    }

    fn send(&mut self, ui: &mut Ui<'_>, view: &View) {
        ui.row().w_fill().gap(10).items_center().children(|ui| {
            ui.image(&self.logo).size(40, 40).ml(-4).alt("LanDrop"); // у значка прозрачные поля, сдвиг ставит его вровень с текстом
            self.update(ui, true);
            ui.spacer();
            ui.text("Вы").muted();
            let name = ui.text_input(&mut self.name).w(if matches!(*self.update.state.lock().unwrap(), State::Nothing) { 176 } else { 148 }).max_length(40).aria_label("Имя этого устройства").response();
            if name.submitted() || name.lost_focus() {
                self.host.rename(&self.name);
                self.name = self.host.app.view(self.host.device).me.name;
            }
        });
        ui.column().w_fill().gap(12).children(|ui| {
            ui.heading("Кому");
            if view.devices.is_empty() {
                // Высота как у кнопки устройства: когда появится первое, всё ниже останется на месте.
                ui.row().w_fill().min_h(40).items_center().children(|ui| {
                    ui.text(if self.collapsed { "Пока некому. Откройте LanDrop на телефоне или другом компьютере: нажмите на QR-код справа снизу." } else { "Пока некому. Откройте LanDrop на телефоне или другом компьютере: код и адрес справа." }).w_fill().muted();
                });
            } else { ui.flow().w_fill().gap(8).children(|ui| for device in &view.devices {
                ui.key(&device.id, |ui| {
                    let mut on = self.selected.ids.contains(&device.id);
                    ui.stack().children(|ui| {
                        if ui.toggle(&mut on, &device.name).outline().large().changed() {
                            self.selected.set(&device.id, on, &view.devices);
                            self.error.clear();
                        }
                        // Поверх, а не вокруг: иначе плашка росла бы при выборе и сдвигала соседние.
                        let radius = ui.theme().radius;
                        if on { ui.row().style(Style::row().absolute().inset(0).rounded(radius).border(2, LIME)).children(|_| {}) }
                    });
                });
            }) };
            let to: Vec<String> = view.devices.iter().filter(|d| self.selected.ids.contains(&d.id)).map(|d| d.id.clone()).collect();
            let ready = !to.is_empty();
            if !self.staged.is_empty() { self.staged(ui, &to) } else { ui.row().w_fill().gap(8).children(|ui| {
                if ui.button("Выбрать файлы").when(ready, |b| b.primary()).large().w_fill().disabled(!ready).clicked() {
                    ui.show_file_dialog("files", FileDialog::open_files());
                }
                if ui.button("Папку").large().disabled(!ready).clicked() { ui.show_file_dialog("folder", FileDialog::open_folder()) }
            }) };
            let hovering = ui.files_hovering();
            ui.text(if hovering { "Отпустите, чтобы отправить" } else { if cfg!(target_os = "macos") { "Или перетащите их в окно или вставьте: ⌘V" } else { "Или перетащите их в окно или вставьте: Ctrl+V" } }).text_sm().muted();
            let mut paths: Vec<PathBuf> = ui.dropped_files().to_vec();
            for dialog in ["files", "folder"] { paths.extend_from_slice(ui.file_dialog_result(dialog).unwrap_or_default()) }
            if !paths.is_empty() { self.send_files(&to, &paths) }
            ui.row().w_fill().gap(8).children(|ui| {
                // Рамка своя: в рамке библиотеки текст либо стоит не посередине, либо получает лишнюю полосу прокрутки.
                // Поле внутри всегда на две строки, а рамка его обрезает: вторая строка плавно открывается, и текст не прыгает.
                let rows = ui.animate_with("rows", if self.two_rows { 1.0 } else { 0.0 }, Motion::new(0.16).cubic_bezier(0.2, 0.0, 0.0, 1.0));
                let height = 36.0 + 21.0 * rows;
                // Забираем Enter до поля, чтобы он отправлял; с Shift он достаётся полю и переносит строку.
                let enter = self.typing && !ui.input().shift && ui.take_key(Key::Enter);
                let before = self.text.clone();
                let theme = ui.theme();
                let frame = ui.container(Style::row().w_fill().h(height).px(10).pt(9.5).items_start().overflow_hidden().bg(theme.surface).rounded(theme.radius).border(1, theme.border));
                let (field, frame) = frame.hover(|s| s.border(1, theme.border_strong)).focus_within(|s| s.border(1, theme.accent).ring(3, theme.ring)).children_with_response(|ui| {
                    ui.textarea(&mut self.text).multiline(2).h(42).w_fill().unframed().max_length(MAX_TEXT).placeholder("Текст или ссылка").aria_label("Текст или ссылка").response()
                });
                self.typing = field.focused();
                if frame.hovered() { ui.set_cursor(CursorIcon::Text) }
                if frame.clicked() { ui.focus(&field) }
                if field.pasted() || ui.shortcut_pressed(Shortcut::command('v')) { self.paste(ui, &to, field.pasted().then_some(before)) }
                let two_rows = ui.scroll_metrics(&field).map_or(self.two_rows, |text| text.extent > 30.0);
                if two_rows != self.two_rows {
                    self.two_rows = two_rows;
                    ui.request_repaint();
                }
                let tall = Theme { control_height: height, ..ui.theme() };
                let sendable = ready && !self.text.trim().is_empty();
                let send = ui.with_theme(tall, |ui| ui.button("Отправить").disabled(!sendable).clicked());
                if send || (enter && sendable) {
                    let text = self.text.clone();
                    self.send_text(&to, &text);
                    if self.error.is_empty() { self.text.clear() }
                }
            });
            if !self.error.is_empty() {
                let danger = ui.theme().danger;
                ui.text(&self.error).w_fill().text_color(danger);
            }
        });
    }

    /// Вместо всего окна, когда LanDrop уже открыт на другом компьютере: у двух были бы разные списки устройств.
    fn elsewhere(&self, ui: &mut Ui<'_>, url: &str) {
        ui.column().fill().p(24).gap(14).items_center().justify_center().children(|ui| {
            ui.title("LanDrop уже открыт на другом компьютере");
            ui.text("Откройте его в браузере, чтобы передавать файлы. Это окно закроется.").muted();
            if ui.button("Открыть в браузере").primary().large().clicked() && open::that_detached(url).is_ok() { ui.quit() }
            ui.text(format_args!("http://landrop.local:{}", url.rsplit(':').next().unwrap_or_default())).text_sm().muted().selectable();
            self.update(ui, false);
            title_bar(ui);
        });
    }

    /// Кнопка обновления. Пока новой версии нет, её не видно. primary — выделить цветом.
    fn update(&self, ui: &mut Ui<'_>, primary: bool) {
        let (label, action): (_, Option<fn(&Arc<Update>)>) = match &*self.update.state.lock().unwrap() {
            State::Nothing => return,
            State::Found(_) => ("Обновить приложение".into(), Some(Update::download)),
            State::Loading(percent) => (format!("Скачиваем: {percent}%"), None),
            State::Ready(..) => ("Ждём конца передач".into(), None),
            State::Restarting => ("Перезапускаем…".into(), None),
            State::Failed => ("Скачать с сайта".into(), Some(|_| { let _ = open::that_detached(update::page()); })),
        };
        if ui.button(label).small().when(primary && action.is_some(), |b| b.primary()).disabled(action.is_none()).clicked() && let Some(action) = action { action(&self.update) }
    }

    fn feed(&mut self, ui: &mut Ui<'_>, view: &View) {
        let host = self.host.clone();
        let undecided = |t: &&TransferView| t.incoming && t.status == Status::Offered && !host.is_queued(&t.id);
        if view.transfers.is_empty() {
            ui.text("Здесь появятся файлы и сообщения, которые вы отправите или получите.").w_fill().muted();
        }
        if view.transfers.iter().any(|t| undecided(&t)) {
            ui.column().w_fill().gap(12).children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.heading("Вам отправляют");
                    ui.spacer();
                    let offers = || view.transfers.iter().filter(undecided);
                    if offers().count() < 2 { return }
                    if ui.button("Принять всё").small().primary().clicked() {
                        for t in offers() { self.host.accept(t.id.clone()) }
                    }
                    if ui.button("Скопировать всё").small().clicked() { self.copy(offers().map(|t| t.id.clone()).collect()) }
                });
                for t in view.transfers.iter().filter(undecided) { ui.key(&t.id, |ui| self.offer(ui, t)) }
            });
        }
        if view.transfers.iter().any(|t| !undecided(&t)) {
            ui.column().w_fill().gap(12).children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.heading("Передачи");
                    ui.spacer();
                    let running = view.transfers.iter().any(|t| !t.status.ended() && !undecided(&t));
                    if running && ui.switch(&mut self.animated, "Анимация").changed() { host::save("still", !self.animated) }
                    let ended = || view.transfers.iter().filter(|t| t.status.ended());
                    // Рядом с переключателем в узкой колонке кнопке не хватает места.
                    if !running && ended().next().is_some() && ui.button("Очистить историю").small().clicked() {
                        for t in ended() { self.host.app.hide(&t.id, self.host.device) }
                    }
                    let received = view.transfers.iter().any(|t| t.incoming && t.text.is_none() && t.status == Status::Done && host.copied(&t.id).is_none());
                    if received && ui.button("Открыть папку").small().clicked() {
                        let _ = open::that_detached(&self.host.folder);
                    }
                });
                for t in view.transfers.iter().rev().filter(|t| !undecided(t)) {
                    ui.key(&t.id, |ui| if let Some(text) = &t.text { self.message(ui, t, text) } else if t.status.ended() { self.ended(ui, t, view) } else { self.running(ui, t) });
                }
            });
        }
    }

    /// Принимает файлы сразу в буфер обмена, минуя «Загрузки».
    fn copy(&mut self, ids: Vec<String>) {
        let Ok(folder) = self.temp() else { return self.error = "Не удалось создать временную папку".into() };
        let batch = Batch { folder, ready: Arc::default() };
        for id in ids { self.host.receive(id, Some(batch.clone())) }
    }

    fn offer(&mut self, ui: &mut Ui<'_>, t: &TransferView) {
        ui.column().w_fill().p(16).gap(14).rounded(20).bg_surface().children(|ui| {
            ui.row().w_fill().gap(14).items_center().children(|ui| { self.icon(ui, t, 64.0); about(ui, t, "") });
            ui.row().w_fill().gap(8).children(|ui| {
                if ui.button("Принять").primary().w_fill().clicked() { self.host.accept(t.id.clone()) }
                if ui.button("Скопировать").w_fill().clicked() { self.copy(vec![t.id.clone()]) }
                if ui.button("Отклонить").w_fill().clicked() { self.host.app.cancel(&t.id, true, false) }
            });
        });
    }

    fn ended(&mut self, ui: &mut Ui<'_>, t: &TransferView, view: &View) {
        let opens = t.incoming && t.status == Status::Done;
        let repeats = !t.incoming && matches!(t.status, Status::Canceled | Status::Failed);
        ui.row().w_fill().gap(14).items_center().children(|ui| {
            self.icon(ui, t, 48.0);
            ui.column().w_fill().children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text(&t.name).w_fill().font_semibold().truncate();
                    self.dismiss(ui, t);
                });
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    details(ui, t, match self.host.copied(&t.id) {
                        Some(true) => "Скопировано",
                        Some(false) => "Не скопировано",
                        None => "Получено, лежит в «Загрузках»",
                    });
                    let Some(exists) = self.host.has_file(&t.id).filter(|_| opens || repeats) else { return };
                    let online = opens || view.devices.iter().any(|d| d.id == t.peer_id);
                    let label = if !exists { "Файла уже нет" } else if opens { "Открыть" } else { "Отправить ещё раз" };
                    if exists && self.host.copied(&t.id).is_some() && ui.button("Сохранить").small().disabled(self.host.is_queued(&t.id)).clicked() { self.host.keep(t.id.clone(), &t.name) }
                    if opens && exists && ui.button("Скопировать").small().clicked() { self.error = self.host.copy(&t.id).err().unwrap_or_default() }
                    if ui.button(label).small().disabled(!exists || !online).clicked() {
                        let done = if opens { self.host.open(&t.id) } else { self.host.resend(&t.id, &t.peer_id) };
                        self.error = done.err().unwrap_or_default();
                    }
                });
            });
        });
    }

    /// Крестик убирает законченное из списка, сам файл остаётся.
    fn dismiss(&self, ui: &mut Ui<'_>, t: &TransferView) {
        if ui.button("Убрать").icon(IconName::Close).icon_only().tooltip("Убрать").small().ghost().clicked() { self.host.app.hide(&t.id, self.host.device) }
    }

    fn icon(&self, ui: &mut Ui<'_>, t: &TransferView, size: f32) {
        ui.stack().w(size).h(size).rounded(size * 0.24).overflow_hidden().opacity(if is_gray(t) { 0.3 } else { 1.0 }).children(|ui| match self.previews.get(&(t.id.clone(), is_gray(t))) {
            Some(Some(photo)) => { ui.image(photo).size(size, size); }
            _ => texture(ui, t, size, size, 1.0),
        });
    }

    /// Узор — это прогресс: он заполняет карточку слева направо.
    fn running(&self, ui: &mut Ui<'_>, t: &TransferView) {
        // Помещаются четыре строки: имя, размер, скорость и время. Не меняется, чтобы список не прыгал.
        const HEIGHT: f32 = 112.0;
        let part = match t.status { Status::Active if t.size > 0 => t.sent as f32 / t.size as f32, Status::Active => 1.0, _ => 0.0 };
        // Ход передачи приходит дважды в секунду. Мягкая пружина не успевает остановиться между шагами, и узор течёт, а не дёргается.
        let shown = if self.animated { ui.spring_with("progress", part, Spring::critically_damped().frequency(5.0)) } else { part };
        ui.stack().w_fill().h(HEIGHT).rounded(20).overflow_hidden().bg(TRACK).children(|ui| {
            if self.animated { texture(ui, t, Sizing::FILL, HEIGHT, shown) } else {
                let color = Color::hex(look(t).1[0]);
                ui.canvas(Sizing::FILL, HEIGHT).pointer_events_none().paint(|p| p.rect(Rect::new(0.0, 0.0, p.size().0 * shown, HEIGHT), color));
            }
            ui.row().fill().px(16).gap(12).items_center().text_color(WHITE).children(|ui| {
                about(ui, t, "В очереди: начнётся после текущих");
                ui.column().gap(8).items_end().children(|ui| {
                    if t.status == Status::Active {
                        ui.text(format_args!("{}%", (part * 100.0) as u32)).text_size(28).font_bold().tabular_nums(true);
                    }
                    if ui.button("Отменить").small().clicked() { self.host.app.cancel(&t.id, t.incoming, false) }
                });
            });
        });
    }

    fn collapse(&mut self, collapsed: bool) {
        self.collapsed = collapsed;
        host::save("collapsed", collapsed);
    }

    fn connect(&mut self, ui: &mut Ui<'_>, k: f32) {
        let scale = ui.scale_factor();
        // До целых пикселей: иначе QR-код в движении рябит.
        let mix = |from: f32, to: f32| ((from + (to - from) * k) * scale).round() / scale;
        let height = ui.window_size().1 - 2.0 * MARGIN - bar_height(ui);
        let link = self.urls.first().map(|url| format!("{url}/#t={}", self.host.app.token()));
        let lift = mix(0.0, SMALL_PIN + PIN_GAP); // место под полоску с PIN-кодом
        let left = self.welcome.as_ref().and_then(|(_, at)| WELCOME.checked_sub(at.elapsed()));
        if let Some(left) = left { ui.request_repaint_after(left) }
        let welcoming = left.is_some();
        if k > 0.6 && link.is_some() {
            ui.stack().absolute().bottom(MARGIN).right(MARGIN).w(SMALL_QR).opacity((k - 0.6) * 2.5).children(|ui| pin(ui, &self.host.app.pin, self.welcome.as_ref().map(|(name, _)| name.as_str()), welcoming));
        }
        ui.stack().absolute().bottom(MARGIN + lift).right(MARGIN).w(mix(PANEL, SMALL_QR)).h(mix(height, SMALL_QR)).rounded(mix(24.0, 12.0)).overflow_hidden().bg_surface().children(|ui| {
            if k < 1.0 { self.details(ui, height, k, lift, link.as_deref(), welcoming) } else { self.risen = false }
            if let Some(link) = link.filter(|_| k > 0.0) {
                ui.stack().absolute().bottom(mix(self.qr_bottom, 0.0)).right(mix((PANEL - QR) / 2.0, 0.0)).children(|ui| {
                    let code = qr(ui, &link, k, true);
                    if code.hovered() { ui.set_cursor(CursorIcon::Pointer) }
                    if self.collapsed { ui.tooltip_with(&code, "Показать большой QR-код и адрес").side(Side::Top); }
                    if code.clicked() || ui.key_pressed_on(&code, Key::Enter) || ui.key_pressed_on(&code, Key::Space) { self.collapse(!self.collapsed) }
                });
            }
        });
    }

    /// Развёрнутая панель. Стоит на месте, пока рамка вокруг неё сжимается, и быстро гаснет.
    /// Вверху QR-код для телефона, снизу поднимается прилив из клеток, на нём PIN для остальных.
    fn details(&mut self, ui: &mut Ui<'_>, height: f32, k: f32, lift: f32, link: Option<&str>, welcoming: bool) {
        let app = self.host.app.clone();
        // 0 — прилива ещё нет, 1 — на своём месте, 2 — накрыл панель.
        let goal = if !self.animated { 1.0 } else if !self.risen { 0.0 } else if welcoming { 2.0 } else { 1.0 };
        let tide = ui.animate_with("tide", goal, Motion::new(if self.animated { 0.9 } else { 0.0 }).cubic_bezier(0.2, 0.7, 0.2, 1.0));
        // Пока панель прозрачна, подниматься рано: этого никто не увидит.
        if !self.risen && k < 0.4 {
            self.risen = true;
            ui.request_repaint();
        }
        let rest = height - (height * 0.4).max(275.0);
        let level = if tide < 1.0 { height + SWELL + (rest - height - SWELL) * tide } else { rest - (rest + SHORE + SWELL) * (tide - 1.0) };
        // Клетки переключаются скачком, поэтому десяти кадров в секунду плеску хватает.
        if self.animated && self.focused && k == 0.0 { ui.request_repaint_after(Duration::from_millis(100)) }
        let time = if self.animated { self.opened.elapsed().as_secs_f32() } else { 0.0 };
        ui.stack().absolute().bottom(-lift).right(0).w(PANEL).h(height).opacity((1.0 - k * 2.5).max(0.0)).children(|ui| {
            ui.column().absolute().top(0).left(0).w(PANEL).h(rest).p(20).gap(14).items_center().justify_center().children(|ui| {
                let Some(link) = link else {
                    ui.text("Локальная сеть не найдена. Подключитесь к Wi-Fi или кабелю и откройте LanDrop заново.").w_fill().text_align(Align::Center);
                    return;
                };
                // В движении сам QR-код летит поверх панели, а здесь — его пустое место.
                let place = if k > 0.0 { ui.canvas(QR, QR).pointer_events_none().paint(|_| {}) } else { qr(ui, link, 0.0, false) }.rect();
                if place.h > 0.0 { self.qr_bottom = ui.window_size().1 - MARGIN - place.y - place.h }
                match &self.welcome {
                    Some((name, _)) if welcoming && !self.animated => ui.text(format_args!("Подключён: {name}")).font_semibold().truncate(),
                    _ => ui.text("Наведите камеру телефона").font_semibold(),
                };
            });
            ui.stack().absolute().top(0).left(0).children(|ui| shore(ui, height, level, time));
            ui.column().absolute().bottom(0).left(0).w(PANEL).p(20).gap(2).items_center().opacity((1.0 - (tide - 1.0).abs() * 2.5).max(0.0)).children(|ui| {
                let own = app.address();
                let mut urls = own.iter().chain(&self.urls).take(MAX_URLS);
                if let Some(url) = urls.next() {
                    ui.text("или откройте и введите PIN").text_color(INK);
                    ui.text(url).font_semibold().text_color(INK).selectable();
                }
                ui.text(&app.pin).text_size(50).font_bold().tabular_nums(true).letter_spacing(6).text_color(INK).selectable();
                for url in urls { ui.text(format_args!("или {url}")).text_sm().text_color(INK).selectable(); }
                if !app.known().is_empty() {
                    let dark = Theme { accent_foreground: LIME, ..ui.theme().with_accent(INK) };
                    ui.column().pt(10).children(|ui| if ui.with_theme(dark, |ui| ui.button("Знакомые устройства").small().primary().clicked()) { ui.open_dialog("known") });
                }
            });
            if let Some((name, _)) = self.welcome.as_ref().filter(|_| tide > 1.6) {
                ui.column().absolute().top(0).left(0).w(PANEL).h(height).p(20).gap(12).items_center().justify_center().opacity((tide - 1.6) * 2.5).children(|ui| {
                    ui.text(name).text_size(26).font_bold().text_color(INK).truncate();
                    ui.text("Подключён").text_color(INK);
                });
            }
            if link.is_some() {
                ui.stack().absolute().top(12).right(12).children(|ui| {
                    if ui.button("Свернуть").icon(IconName::Shrink).icon_only().tooltip("Свернуть").small().ghost().clicked() { self.collapse(true) }
                });
            }
        });
    }

    /// Вместо кнопок выбора, пока файлы из меню ждут получателя.
    fn staged(&mut self, ui: &mut Ui<'_>, to: &[String]) {
        let name = self.staged[0].file_name().unwrap_or_default().to_string_lossy().into_owned();
        let rest = self.staged.len() - 1;
        ui.text(if rest > 0 { format!("{name} и ещё {rest}") } else { name }).w_fill().font_semibold().truncate();
        ui.row().w_fill().gap(8).children(|ui| {
            let label = if to.is_empty() { "Выберите, кому отправить" } else { "Отправить" };
            if ui.button(label).when(!to.is_empty(), |b| b.primary()).large().w_fill().disabled(to.is_empty()).clicked() {
                let files = std::mem::take(&mut self.staged);
                self.send_files(to, &files);
            }
            if ui.button("Отменить").large().clicked() { self.staged.clear() }
        });
    }

    fn send_files(&mut self, to: &[String], paths: &[PathBuf]) {
        let sent = if to.is_empty() { Err("Сначала выберите устройство".into()) } else { self.host.send(to, paths) };
        self.error = sent.err().unwrap_or_default();
    }

    fn send_text(&mut self, to: &[String], text: &str) {
        self.error = if to.is_empty() { "Сначала выберите устройство".into() } else { String::new() };
        for to in to {
            if let Err(Fail::Http(_, message)) = self.host.app.send_text(self.host.device, to, text) { self.error = message }
        }
    }

    /// Отправляет то, что лежит в буфере обмена: файлы, текст или картинку.
    /// `before`: курсор стоит в поле, и это его прежний текст. Тогда текст уже вставился туда и не отправляется.
    fn paste(&mut self, ui: &Ui<'_>, to: &[String], before: Option<String>) {
        // Пока клавиши держат, нажатие повторяется.
        let again = self.pasted.replace(Instant::now()).is_some_and(|last| last.elapsed() < Duration::from_millis(700));
        let files = arboard::Clipboard::new().and_then(|mut board| board.get().file_list()).unwrap_or_default();
        if !files.is_empty() {
            // Вместе с файлами в буфере лежат их имена текстом.
            if let Some(before) = before { self.text = before }
            if !again { self.send_files(to, &files) }
        } else if let Some(text) = ui.clipboard_text().filter(|text| !text.trim().is_empty()) {
            if before.is_none() && !again { self.send_text(to, &text) }
        } else if !again && let Some(image) = ui.clipboard_image() {
            match self.picture(image.png()) {
                Ok(path) => self.send_files(to, &[path]),
                Err(_) => self.error = "Не удалось сохранить картинку из буфера".into(),
            }
        }
    }

    /// Папка, которая удаляется вместе с окном.
    fn temp(&mut self) -> std::io::Result<PathBuf> {
        if self.temp.is_none() { self.temp = Some(tempfile::tempdir()?) }
        Ok(self.temp.as_ref().expect("только что создана").path().to_owned())
    }

    fn picture(&mut self, png: &[u8]) -> std::io::Result<PathBuf> {
        let folder = self.temp()?;
        let path = (1..).map(|n| folder.join(format!("Картинка {n}.png"))).find(|path| !path.exists()).expect("номера не кончаются");
        std::fs::write(&path, png)?;
        Ok(path)
    }

    fn message(&self, ui: &mut Ui<'_>, t: &TransferView, text: &str) {
        ui.column().w_fill().p(16).gap(10).rounded(20).bg_surface().children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text(format_args!("{}: {}", if t.incoming { "От" } else { "Для" }, t.peer)).w_fill().text_sm().muted().truncate();
                self.dismiss(ui, t);
            });
            ui.text(text).w_fill().selectable().line_clamp(12);
            if !t.incoming { return }
            ui.row().gap(8).children(|ui| {
                if ui.button("Скопировать").small().primary().clicked() { ui.copy_text(text) }
                if let Some(link) = link(text) && ui.button("Открыть").small().clicked() { let _ = open::that_detached(link); }
            });
        });
    }

    fn known(&self, ui: &mut Ui<'_>) {
        let known = self.host.app.known();
        if known.is_empty() { ui.close_dialog("known") }
        ui.dialog("known").title("Знакомые устройства").children(|ui| {
            ui.text("Они входят без PIN и QR-кода, пока заходят хотя бы раз в 30 дней.").w_fill().text_sm().muted();
            // Место для полосы прокрутки берётся из поля окошка: справа отступ такой же, как слева.
            ui.scroll().w_fill().max_h(320).mr(-16).pr(16).gap(10).children(|ui| for (device, online) in &known {
                ui.key(&device.id, |ui| ui.row().w_fill().gap(12).items_center().children(|ui| {
                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.text(&device.name).w_fill().font_semibold().truncate();
                        ui.text(if *online { "Сейчас в сети" } else { "Не в сети" }).text_sm().muted();
                    });
                    if ui.button("Забыть").small().aria_label(format_args!("Забыть {}", device.name)).clicked() { self.host.app.forget(&device.id) }
                }));
            });
        });
    }
}

fn logo() -> Bitmap { Bitmap::from_png(include_bytes!("../assets/icon-256.png")).expect("иконка вшита в программу") }

/// О каких закончившихся файлах сообщить. Когда окно на виду, человек видит их и так.
fn news(told: &mut HashSet<String>, ended: HashSet<String>, focused: bool) -> HashSet<String> {
    let new = if focused { HashSet::new() } else { ended.difference(told).cloned().collect() };
    *told = ended;
    new
}

/// Адрес, который можно открыть: сообщение целиком — одна ссылка.
fn link(text: &str) -> Option<&str> {
    let web = text.starts_with("https://") || text.starts_with("http://");
    (web && !text.contains(|c: char| c.is_whitespace() || c == '"')).then_some(text)
}

fn size(t: &TransferView) -> String {
    if t.files > 0 { format!("папка, файлов: {} · {}", t.files, format_size(t.size)) } else { format_size(t.size) }
}

/// offered — что написать о файле, который ещё не начали принимать.
/// `note` — что сказать о входящей, которая ещё не началась или уже получена.
fn about(ui: &mut Ui<'_>, t: &TransferView, note: &str) {
    ui.column().w_fill().gap(3).children(|ui| {
        ui.text(&t.name).w_fill().font_semibold().truncate();
        details(ui, t, note);
    });
}

/// Размер, собеседник и чем занята передача.
fn details(ui: &mut Ui<'_>, t: &TransferView, note: &str) {
    let status = match t.status {
        Status::Offered | Status::Done if t.incoming => note.into(),
        Status::Offered => "Ждём, пока получатель примет".into(),
        Status::Waiting => "Начинаем…".into(),
        Status::Active if let Some(paused) = t.paused => paused.into(),
        Status::Active if t.speed > 0 => format!("{}/с\nосталось {}", format_size(t.speed), format_time((t.size - t.sent).div_ceil(t.speed))),
        Status::Active => "Начинаем…".into(),
        Status::Done => "Отправлено".into(),
        Status::Rejected if t.incoming => "Вы отклонили файл".into(),
        Status::Rejected => "Получатель отклонил файл".into(),
        Status::Canceled | Status::Failed => t.reason.unwrap_or_default().into(),
    };
    ui.column().w_fill().gap(3).children(|ui| {
        ui.text(format_args!("{} · {}: {}", size(t), if t.incoming { "от" } else { "для" }, t.peer)).w_fill().text_sm().truncate();
        if !status.is_empty() { ui.text(status).w_fill().text_sm(); }
    });
}

fn format_size(bytes: u64) -> String {
    let (mut value, mut unit) = (bytes as f64, 0);
    while value >= 1024.0 && unit < 4 { value /= 1024.0; unit += 1 }
    let number = format!("{value:.1}").replace('.', ",");
    format!("{} {}", number.strip_suffix(",0").unwrap_or(&number), ["Б", "КБ", "МБ", "ГБ", "ТБ"][unit])
}

fn format_time(seconds: u64) -> String {
    let minutes = seconds.div_ceil(60);
    match seconds {
        0..60 => format!("{seconds} с"),
        60..3600 => format!("{minutes} мин"),
        _ => format!("{} ч {} мин", minutes / 60, minutes % 60),
    }
}

/// Узор: размер клетки, цвета, на которых читается белый текст, номер цвета клетки и рассыпается ли край целыми строками.
type Texture = ((f32, f32), &'static [u32], fn(f32, f32) -> usize, bool);

/// Те же, что TEXTURES в client.js: рисунок файла у обеих сторон одинаковый.
const TEXTURES: [Texture; 5] = [
    ((4.0, 4.0), &[0x24439f, 0x3159c9, 0x3f68dc], |_, y| if y % 2.0 == 1.0 { 0 } else { 1 + usize::from(noise(9.0, y) > 0.5) }, true),
    ((8.0, 8.0), &[0x8a3411, 0xbf4a17], |x, y| ((x + y) % 2.0) as usize, false),
    ((4.0, 4.0), &[0x33560f, 0x436e17, 0x4d7c1c], |x, y| (noise(x, y) * 3.0) as usize, false),
    ((3.0, 2.0), &[0x6f2350, 0x8f3269, 0xb04583], |_, y| (noise(3.0, y) * 3.0) as usize, true),
    ((2.0, 2.0), &[0x523d9f, 0x6049b6, 0x6f57c8], |x, y| (noise(x, y) * 3.0) as usize, false),
];

fn noise(x: f32, y: f32) -> f32 { ((x as f64 * 127.1 + y as f64 * 311.7).sin() * 43758.5453).rem_euclid(1.0) as f32 }

fn lime(x: f32, y: f32) -> Color { Color::hex([0xb5dd57, 0xc9f26b, 0xd6f98a][(noise(x, y) * 3.0) as usize % 3]) }

/// Отменённое, отклонённое и сорвавшееся — серое и бледное, как на странице.
fn is_gray(t: &TransferView) -> bool { t.status.ended() && t.status != Status::Done }

/// Яркость цвета, как у grayscale(1) в CSS.
fn gray([r, g, b]: [u8; 3]) -> u8 { (0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b)).round() as u8 }

fn look(t: &TransferView) -> Texture { TEXTURES[t.id.bytes().map(usize::from).sum::<usize>() % TEXTURES.len()] }

fn texture(ui: &mut Ui<'_>, t: &TransferView, width: impl Into<Sizing>, height: f32, shown: f32) {
    let ((w, h), colors, tone, by_row) = look(t);
    ui.canvas(width, height).pointer_events_none().paint(|p| {
        let columns = (p.size().0 / w).ceil();
        let edge = (columns * 0.12).max(4.0); // ширина края, который рассыпается
        let front = shown * (columns + edge);
        for y in 0..(height / h).ceil() as usize {
            for x in 0..columns.min(front) as usize {
                let (cx, cy) = (x as f32, y as f32);
                if (front - cx) / edge <= noise(if by_row { 1.0 } else { cx }, cy) { continue }
                let color = colors[tone(cx, cy) % colors.len()];
                let [_, r, g, b] = color.to_be_bytes();
                let color = if is_gray(t) { u32::from(gray([r, g, b])) * 0x010101 } else { color };
                p.rect(Rect::new(cx * w, cy * h, w, h), Color::hex(color));
            }
        }
    });
}

/// Прилив: от level и ниже всё залито клетками, а край рассыпается и плещется.
fn shore(ui: &mut Ui<'_>, height: f32, level: f32, time: f32) {
    // Спокойнее, чем в lime(): поверх лежит мелкий текст.
    const COLORS: [u32; 3] = [0xc1e964, 0xc9f26b, 0xd0f67a];
    ui.canvas(PANEL, height).pointer_events_none().paint(|p| for x in 0..(PANEL / DROP).ceil() as usize {
        let x = x as f32;
        let top = level + (x * 0.21 + time * 0.9).sin() * 9.0 + (x * 0.47 - time * 0.6).sin() * 6.0;
        for y in (top / DROP).max(0.0) as usize..(height / DROP).ceil() as usize {
            let y = y as f32;
            let depth = ((y * DROP - top) / SHORE).clamp(0.0, 1.0);
            if depth < 1.0 && noise(x + 5.0, y) >= depth * depth * (3.0 - 2.0 * depth) { continue }
            p.rect(Rect::new(x * DROP, y * DROP, DROP, DROP), Color::hex(COLORS[(noise(x, y + 9.0) * 3.0) as usize % 3]));
        }
    });
}

/// k: 0 — большой, 1 — маленький, между ними — в полёте.
fn qr(ui: &mut Ui<'_>, url: &str, k: f32, button: bool) -> Response {
    let code = QrCode::new(url).unwrap();
    let modules = code.width();
    let scale = ui.scale_factor();
    let round = |value: f32| (value * scale).round() / scale;
    let mix = |from: f32, to: f32| from + (to - from) * k;
    // У неподвижного кода модуль — целое число пикселей экрана, поэтому все квадраты одинаковые.
    let whole = |size: f32| (size * scale / modules as f32).floor() / scale;
    let size = round(mix(QR, SMALL_QR));
    let cell = mix(whole(QR - 28.0), whole(SMALL_QR - 10.0));
    let edge = |i: usize| round((size - cell * modules as f32) / 2.0 + i as f32 * cell);
    let radius = mix(22.0, 12.0);
    let canvas = ui.canvas(size, size).rounded(radius);
    let canvas = if button { canvas.keys(&[Key::Enter, Key::Space]).aria_role(Role::Button).aria_label("Показать большой QR-код и адрес") } else { canvas.aria_label("QR-код для входа") };
    canvas.paint(|p| {
        p.rounded(Rect::new(0.0, 0.0, size, size), radius, WHITE);
        for (i, module) in code.to_colors().into_iter().enumerate() {
            if module == Module::Dark {
                let (x, y) = (i % modules, i / modules);
                p.rect(Rect::new(edge(x), edge(y), edge(x + 1) - edge(x), edge(y + 1) - edge(y)), Color::hex(0x000000));
            }
        }
    })
}

/// Полоска под маленьким QR-кодом. Когда устройство подключилось, вместо PIN в ней ненадолго его имя.
fn pin(ui: &mut Ui<'_>, pin: &str, name: Option<&str>, welcoming: bool) {
    const CELL: f32 = 4.0;
    // До половины гаснет PIN, после неё появляется имя.
    let shown = ui.animate_with("name", if welcoming { 1.0 } else { 0.0 }, Motion::new(0.4));
    ui.stack().w_fill().h(SMALL_PIN).rounded(9).overflow_hidden().children(|ui| {
        ui.canvas(Sizing::FILL, SMALL_PIN).pointer_events_none().paint(|p| {
            for y in 0..(SMALL_PIN / CELL).ceil() as usize {
                for x in 0..(p.size().0 / CELL).ceil() as usize {
                    p.rect(Rect::new(x as f32 * CELL, y as f32 * CELL, CELL, CELL), lime(x as f32, y as f32));
                }
            }
        });
        ui.row().fill().px(6).items_center().justify_center().opacity((shown * 2.0 - 1.0).abs()).children(|ui| match name.filter(|_| shown > 0.5) {
            Some(name) => { ui.text(name).text_size(13).font_semibold().text_color(INK).truncate(); }
            None => { ui.text(pin).text_size(15).font_bold().tabular_nums(true).letter_spacing(0.5).text_color(INK).selectable(); }
        });
    });
}

/// Пока macOS растягивает окно, на новом месте виден его собственный фон. Без этого он серый.
#[cfg(target_os = "macos")]
fn paint_behind(dark: bool) {
    let Some(main) = objc2::MainThreadMarker::new() else { return };
    let [r, g, b] = if dark { [11.0, 11.0, 13.0] } else { [236.0, 236.0, 239.0] };
    let color = objc2_app_kit::NSColor::colorWithSRGBRed_green_blue_alpha(r / 255.0, g / 255.0, b / 255.0, 1.0);
    for window in objc2_app_kit::NSApplication::sharedApplication(main).windows() { window.setBackgroundColor(Some(&color)) }
}

/// Высота полоски с кнопками окна. Окно рисует её само, поэтому она всегда одного цвета с ним.
fn bar_height(ui: &Ui<'_>) -> f32 { if MAC { ui.title_bar_insets().height } else { BAR } }

/// На Mac кнопки рисует система поверх полоски, в Windows и Linux — мы.
fn title_bar(ui: &mut Ui<'_>) {
    let (left, height) = (if MAC { ui.title_bar_insets().left } else { MARGIN }, bar_height(ui));
    if height == 0.0 { return } // на весь экран
    ui.row().absolute().top(0).left(0).w_fill().h(height).pl(left).pr(4).gap(2).items_center().drag_window().children(|ui| {
        ui.text("LanDrop").text_sm().font_semibold().muted();
        if MAC { return }
        ui.spacer();
        let large = ui.window_maximized();
        let mut button = |label, icon| ui.button(label).icon(icon).icon_only().tooltip(label).small().ghost().clicked();
        let minimize = button("Свернуть", IconName::Minus);
        let resize = if large { button("Восстановить", IconName::WindowRestore) } else { button("Развернуть", IconName::WindowMaximize) };
        let close = button("Закрыть", IconName::Close);
        if minimize { ui.minimize_window() }
        if resize { ui.set_window_maximized(!large) }
        if close { ui.request_close() }
    });
}

fn theme_name(dark: bool) -> &'static str { if dark { "dark" } else { "light" } }

fn theme(dark: bool) -> Theme {
    let (theme, background, surface) = if dark { (Theme::dark(), 0x0b0b0d, 0x1d1d22) } else { (Theme::light(), 0xececef, 0xffffff) };
    let mut theme = theme.with_accent(LIME).with_radius(14.0);
    theme.background = Color::hex(background);
    theme.surface = Color::hex(surface);
    theme.accent_foreground = INK;
    theme
}

/// Тема без движения: круг уже всё показал, а библиотека при смене темы ещё раз плавно сменила бы цвета.
fn still(dark: bool) -> Theme { Theme { motion: 0.0, ..theme(dark) } }

pub fn run(server: Result<Screen, String>, waker: watch::Sender<Option<Waker>>) -> Result<(), cpui::Error> {
    let options = Options::new("LanDrop").centered().app_id("landrop")
        .themes(theme(false), theme(true))
        .icon(logo());
    let options = if server.is_ok() { options.decorations(MAC).integrated_title_bar(true).size(820, 692).min_size(700, 652) } else { options.size(330, 200).resizable(false) };
    cpui::run(options, Window { server, waker })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Кнопки окна есть только в Windows и Linux: там этот тест и нужен, на Mac их ошибок не видно.
    #[test]
    fn title_bar_is_drawn() {
        struct Bar;
        impl cpui::App for Bar {
            fn ui(&mut self, ui: &mut Ui<'_>) { title_bar(ui) }
        }
        let mut target = Offscreen::new(700.0, 100.0, 1.0).unwrap();
        Context::new(theme(true)).frame(&mut target, &mut Bar);
        let pixels = &target.snapshot().pixels;
        let drawn = pixels.iter().any(|p| *p != pixels[pixels.len() - 1]);
        assert_eq!(drawn, !MAC);
    }

    #[test]
    fn ended_files_are_announced_once() {
        let ids = |ids: &[&str]| -> HashSet<String> { ids.iter().map(|id| id.to_string()).collect() };
        let mut told = HashSet::new();
        assert_eq!(news(&mut told, ids(&["a"]), false), ids(&["a"]));
        assert_eq!(news(&mut told, ids(&["a", "b"]), false), ids(&["b"]));
        // Загрузилось на глазах: когда окно уберут, сообщать уже не о чем.
        assert_eq!(news(&mut told, ids(&["a", "b", "c"]), true), ids(&[]));
        assert_eq!(news(&mut told, ids(&["a", "b", "c", "d"]), false), ids(&["d"]));
    }

    #[test]
    fn first_device_is_selected_and_gives_way() {
        let peers = |ids: &[&str]| -> Vec<Peer> { ids.iter().map(|id| Peer { id: id.to_string(), name: String::new() }).collect() };
        let (phone, both) = (peers(&["phone"]), peers(&["phone", "linux"]));
        let mut selected = Selected::default();
        selected.update(&[]);
        assert!(selected.ids.is_empty());
        selected.update(&phone);
        selected.update(&both);
        assert_eq!(selected.ids, ["phone"]);
        selected.set("linux", true, &both);
        assert_eq!(selected.ids, ["linux"]);
        // Выбранные человеком складываются.
        selected.set("phone", true, &both);
        assert_eq!(selected.ids, ["linux", "phone"]);

        // Снятый выбор сам не возвращается, пока кто-то в сети.
        let mut selected = Selected::default();
        selected.update(&phone);
        selected.set("phone", false, &phone);
        selected.update(&phone);
        selected.update(&both);
        assert!(selected.ids.is_empty());
    }
}
