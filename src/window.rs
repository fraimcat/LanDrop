use std::path::PathBuf;
use std::sync::Arc;

use cpui::{Align, AppControl, Bitmap, Color, FileDialog, IconName, Options, Rect, Sizing, Theme, Ui, Waker};
use qrcode::{Color as Module, QrCode};
use tokio::sync::watch;

use crate::host::Host;
use crate::server::{Status, TransferView, View};

const PANEL: f32 = 312.0;
const LIME: Color = Color::hex(0xc9f26b);
const INK: Color = Color::hex(0x1b2705);
const WHITE: Color = Color::hex(0xffffff);
const TRACK: Color = Color::hex(0x1d1d22);
const MAX_URLS: usize = 3;

struct Window {
    server: Result<Screen, String>,
    /// Через него сервер будит окно при каждом изменении.
    waker: watch::Sender<Option<Waker>>,
}

impl cpui::App for Window {
    fn update(&mut self, app: &mut AppControl<'_>) {
        if app.windows().is_empty() { return app.quit() }
        if self.waker.borrow().is_none() { self.waker.send_replace(Some(app.waker())); }
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        match &mut self.server {
            Ok(screen) => screen.ui(ui),
            Err(message) => ui.column().fill().p(24).items_center().justify_center().children(|ui| {
                ui.text(message).w_fill().text_align(Align::Center).selectable();
            }),
        }
    }
}

pub struct Screen { host: Arc<Host>, urls: Vec<String>, name: String, selected: Option<String>, error: String }

impl Screen {
    pub fn new(host: Arc<Host>, urls: Vec<String>) -> Screen {
        let name = host.app.view(host.device).me.name;
        Screen { host, urls, name, selected: None, error: String::new() }
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        let view = self.host.app.view(self.host.device);
        ui.row().fill().p(20).gap(20).children(|ui| {
            ui.scroll().w_fill().h_fill().gap(24).children(|ui| {
                self.send(ui, &view);
                self.feed(ui, &view);
            });
            self.connect(ui);
        });
    }

    fn send(&mut self, ui: &mut Ui<'_>, view: &View) {
        ui.row().w_fill().gap(10).items_center().children(|ui| {
            ui.title("LanDrop");
            ui.spacer();
            ui.text("Вы").muted();
            let name = ui.text_input(&mut self.name).w(176).max_length(40).aria_label("Имя этого устройства").response();
            if name.submitted() || name.lost_focus() {
                self.host.rename(&self.name);
                self.name = self.host.app.view(self.host.device).me.name;
            }
        });
        ui.column().w_fill().gap(12).children(|ui| {
            ui.heading("Кому");
            if view.devices.is_empty() {
                ui.text("Пока некому. Откройте LanDrop на телефоне или другом компьютере: код и адрес справа.").w_fill().muted();
            }
            ui.flow().w_fill().gap(8).children(|ui| for device in &view.devices {
                ui.key(&device.id, |ui| {
                    let mut on = self.selected.as_ref() == Some(&device.id);
                    let chosen = on;
                    if ui.toggle(&mut on, &device.name).outline().large().when(chosen, |chip| chip.icon(IconName::Check)).changed() {
                        self.selected = Some(device.id.clone());
                        self.error.clear();
                    }
                });
            });
            let ready = view.devices.iter().any(|d| Some(&d.id) == self.selected.as_ref());
            if ui.button("Выбрать файлы").when(ready, |b| b.primary()).large().w_fill().disabled(!ready).clicked() {
                ui.show_file_dialog("files", FileDialog::open_files());
            }
            let hovering = ui.files_hovering();
            ui.text(if hovering { "Отпустите, чтобы отправить" } else { "Или перетащите их в окно" }).text_sm().muted();
            let mut paths: Vec<PathBuf> = ui.dropped_files().to_vec();
            paths.extend_from_slice(ui.file_dialog_result("files").unwrap_or_default());
            if !paths.is_empty() {
                let sent = match &self.selected {
                    Some(to) if ready => self.host.send(to, &paths),
                    _ => Err("Сначала выберите устройство".into()),
                };
                self.error = sent.err().unwrap_or_default();
            }
            if !self.error.is_empty() {
                let danger = ui.theme().danger;
                ui.text(&self.error).w_fill().text_color(danger);
            }
        });
    }

    fn feed(&self, ui: &mut Ui<'_>, view: &View) {
        let undecided = |t: &&TransferView| t.incoming && t.status == Status::Offered;
        if view.transfers.is_empty() {
            ui.text("Здесь появятся файлы, которые вы отправите или получите.").w_fill().muted();
        }
        if view.transfers.iter().any(|t| undecided(&t)) {
            ui.column().w_fill().gap(12).children(|ui| {
                ui.heading("Вам отправляют");
                for t in view.transfers.iter().filter(undecided) { ui.key(&t.id, |ui| self.offer(ui, t)) }
            });
        }
        if view.transfers.iter().any(|t| !undecided(&t)) {
            ui.column().w_fill().gap(12).children(|ui| {
                ui.row().w_fill().items_center().children(|ui| {
                    ui.heading("Передачи");
                    ui.spacer();
                    let received = view.transfers.iter().any(|t| t.incoming && t.status == Status::Done);
                    if received && ui.button("Открыть папку").small().clicked() {
                        let _ = open::that_detached(&self.host.folder);
                    }
                });
                for t in view.transfers.iter().rev().filter(|t| !undecided(t)) {
                    ui.key(&t.id, |ui| if t.status.ended() { ended(ui, t) } else { self.running(ui, t) });
                }
            });
        }
    }

    fn offer(&self, ui: &mut Ui<'_>, t: &TransferView) {
        ui.column().w_fill().p(16).gap(14).rounded(20).bg_surface().children(|ui| {
            ui.row().w_fill().gap(14).items_center().children(|ui| { icon(ui, t, 64.0); about(ui, t) });
            ui.row().w_fill().gap(8).children(|ui| {
                if ui.button("Принять").primary().w_fill().clicked() { self.host.accept(t.id.clone()) }
                if ui.button("Отклонить").w_fill().clicked() { self.host.app.cancel(&t.id, true, false) }
            });
        });
    }

    /// Узор — это прогресс: он заполняет карточку слева направо.
    fn running(&self, ui: &mut Ui<'_>, t: &TransferView) {
        const HEIGHT: f32 = 136.0;
        let part = match t.status { Status::Active if t.size > 0 => t.sent as f32 / t.size as f32, Status::Active => 1.0, _ => 0.0 };
        let shown = ui.animate("progress", part);
        ui.stack().w_fill().h(HEIGHT).rounded(20).overflow_hidden().bg(TRACK).children(|ui| {
            texture(ui, t, Sizing::FILL, HEIGHT, shown);
            ui.column().fill().p(16).text_color(WHITE).children(|ui| {
                ui.row().w_fill().gap(12).children(|ui| {
                    about(ui, t);
                    if t.status == Status::Active {
                        ui.text(format_args!("{}%", (part * 100.0) as u32)).text_size(28).font_bold().tabular_nums(true);
                    }
                });
                ui.spacer();
                if ui.button("Отменить").small().clicked() { self.host.app.cancel(&t.id, t.incoming, false) }
            });
        });
    }

    fn connect(&self, ui: &mut Ui<'_>) {
        let app = &self.host.app;
        ui.column().w(PANEL).h_fill().p(20).gap(14).rounded(24).bg_surface().items_center().justify_center().children(|ui| {
            if let Some(url) = self.urls.first() {
                ui.text("Отсканируйте телефоном").font_semibold();
                qr(ui, &format!("{url}/#t={}", app.token()));
                ui.column().w_fill().gap(3).items_center().children(|ui| {
                    ui.text("Или откройте адрес и введите PIN").muted();
                    for url in self.urls.iter().take(MAX_URLS) { ui.text(url).selectable(); }
                });
            } else {
                ui.text("Локальная сеть не найдена. Подключитесь к Wi-Fi или кабелю и откройте LanDrop заново.").w_fill().text_align(Align::Center);
            }
            pin(ui, &app.pin);
            ui.text("Закроете окно — LanDrop остановится").text_sm().muted();
        });
    }
}

fn ended(ui: &mut Ui<'_>, t: &TransferView) {
    ui.row().w_fill().gap(14).items_center().children(|ui| { icon(ui, t, 48.0); about(ui, t) });
}

fn about(ui: &mut Ui<'_>, t: &TransferView) {
    let status = match t.status {
        Status::Offered if t.incoming => String::new(),
        Status::Offered => "Ждём, пока получатель примет".into(),
        Status::Waiting => "Начинаем…".into(),
        Status::Active if let Some(paused) = t.paused => paused.into(),
        Status::Active => format!("{}/с · передано {}", format_size(t.speed), format_size(t.sent)),
        Status::Done if t.incoming => "Получено, лежит в «Загрузках»".into(),
        Status::Done => "Отправлено".into(),
        Status::Rejected if t.incoming => "Вы отклонили файл".into(),
        Status::Rejected => "Получатель отклонил файл".into(),
        Status::Canceled | Status::Failed => t.reason.unwrap_or_default().into(),
    };
    ui.column().w_fill().gap(3).children(|ui| {
        ui.text(&t.name).w_fill().font_semibold().truncate();
        ui.text(format_args!("{} · {}: {}", format_size(t.size), if t.incoming { "от" } else { "для" }, t.peer)).w_fill().text_sm().truncate();
        if !status.is_empty() { ui.text(status).w_fill().text_sm(); }
    });
}

fn format_size(bytes: u64) -> String {
    let (mut value, mut unit) = (bytes as f64, 0);
    while value >= 1024.0 && unit < 4 { value /= 1024.0; unit += 1 }
    let number = format!("{value:.1}").replace('.', ",");
    format!("{} {}", number.strip_suffix(",0").unwrap_or(&number), ["Б", "КБ", "МБ", "ГБ", "ТБ"][unit])
}

/// Те же узоры, что на странице: цвета, на которых читается белый текст, и вид рисунка.
const TEXTURES: [(&[u32], fn(f32, f32) -> f32); 5] = [
    (&[0x24439f, 0x3159c9, 0x3f68dc], |_, y| if y % 2.0 == 1.0 { 0.0 } else { 0.4 + noise(9.0, y) * 0.6 }),
    (&[0x8a3411, 0xbf4a17], |x, y| (x + y) % 2.0 * 0.9),
    (&[0x33560f, 0x436e17, 0x4d7c1c], noise),
    (&[0x6f2350, 0x8f3269, 0xb04583], |_, y| noise(3.0, y)),
    (&[0x523d9f, 0x6049b6, 0x6f57c8], noise),
];

fn noise(x: f32, y: f32) -> f32 { ((x as f64 * 127.1 + y as f64 * 311.7).sin() * 43758.5453).rem_euclid(1.0) as f32 }

fn texture(ui: &mut Ui<'_>, t: &TransferView, width: impl Into<Sizing>, height: f32, shown: f32) {
    const CELL: f32 = 4.0;
    let (colors, tone) = TEXTURES[t.id.bytes().map(usize::from).sum::<usize>() % TEXTURES.len()];
    ui.canvas(width, height).pointer_events_none().paint(|p| {
        let columns = (p.size().0 / CELL).ceil();
        let edge = (columns * 0.12).max(4.0); // ширина края, который рассыпается
        let front = shown * (columns + edge);
        for y in 0..(height / CELL).ceil() as usize {
            for x in 0..columns.min(front) as usize {
                let (cx, cy) = (x as f32, y as f32);
                if (front - cx) / edge <= noise(cx, cy) { continue }
                let color = colors[(tone(cx, cy) * colors.len() as f32) as usize % colors.len()];
                p.rect(Rect::new(cx * CELL, cy * CELL, CELL, CELL), Color::hex(color));
            }
        }
    });
}

fn icon(ui: &mut Ui<'_>, t: &TransferView, size: f32) {
    ui.stack().w(size).h(size).rounded(size * 0.24).overflow_hidden().children(|ui| texture(ui, t, size, size, 1.0));
}

fn qr(ui: &mut Ui<'_>, url: &str) {
    const SIZE: f32 = 248.0;
    let code = QrCode::new(url).unwrap();
    let modules = code.width();
    // Модуль — целое число пикселей экрана, иначе между квадратами видны щели.
    let scale = ui.scale_factor();
    let cell = ((SIZE - 28.0) * scale / modules as f32).floor() / scale;
    let start = ((SIZE - cell * modules as f32) / 2.0 * scale).round() / scale;
    ui.canvas(SIZE, SIZE).rounded(22.0).aria_label("QR-код для входа").paint(|p| {
        p.rounded(Rect::new(0.0, 0.0, SIZE, SIZE), 22.0, WHITE);
        for (i, module) in code.to_colors().into_iter().enumerate() {
            if module == Module::Dark {
                p.rect(Rect::new(start + (i % modules) as f32 * cell, start + (i / modules) as f32 * cell, cell, cell), Color::hex(0x000000));
            }
        }
    });
}

fn pin(ui: &mut Ui<'_>, pin: &str) {
    const HEIGHT: f32 = 72.0;
    ui.stack().w_fill().h(HEIGHT).rounded(18).overflow_hidden().children(|ui| {
        ui.canvas(Sizing::FILL, HEIGHT).pointer_events_none().paint(|p| {
            for i in 0..(HEIGHT / 6.0) as usize {
                p.rect(Rect::new(0.0, i as f32 * 6.0, p.size().0, 6.0), Color::hex(if i % 2 == 0 { 0x2747a8 } else { 0x3861d1 }));
            }
        });
        ui.row().fill().items_center().justify_center().children(|ui| {
            ui.text(pin).text_size(38).font_bold().tabular_nums(true).letter_spacing(7).text_color(WHITE).selectable();
        });
    });
}

pub fn run(server: Result<Screen, String>, waker: watch::Sender<Option<Waker>>) -> Result<(), cpui::Error> {
    let themed = |theme: Theme, background, surface| {
        let mut theme = theme.with_accent(LIME).with_radius(14.0);
        theme.background = Color::hex(background);
        theme.surface = Color::hex(surface);
        theme.accent_foreground = INK;
        theme
    };
    let options = Options::new("LanDrop").centered().app_id("landrop")
        .themes(themed(Theme::light(), 0xececef, 0xffffff), themed(Theme::dark(), 0x0b0b0d, 0x1d1d22))
        .icon(Bitmap::from_png(include_bytes!("../assets/icon-256.png")).expect("иконка вшита в программу"));
    let options = if server.is_ok() { options.size(820, 660).min_size(700, 620) } else { options.size(330, 200).resizable(false) };
    cpui::run(options, Window { server, waker })
}
