//! Interfaz gráfica (egui/eframe): vista previa, medidor de audio, controles, monitor de
//! recursos e historial de grabaciones con miniaturas.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use eframe::egui;
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender};
use sysinfo::{Pid, ProcessesToUpdate, System};
use windows_capture::monitor::Monitor;

use crate::audio::AudioEngine;
use crate::preview::{PreviewCapture, PreviewFrame};
use crate::recorder::{self, RecordConfig, RecorderEvent, RecordingSession};
use crate::storage::{self, Config, HistoryEntry};

/// Altura (en píxeles) a la que se escala la vista previa antes de subirla como textura.
const PREVIEW_HEIGHT: u32 = 360;

/// Un monitor disponible para grabar, con sus datos ya resueltos para mostrarlos.
struct MonitorChoice {
    monitor: Monitor,
    label: String,
    width: u32,
    height: u32,
}

/// Datos de la grabación en curso, para registrarla en el historial al terminar.
struct CurrentRecording {
    path: PathBuf,
    created: String,
    width: u32,
    height: u32,
    thumbnail: Option<PathBuf>,
    started: Instant,
}

/// Estado de la aplicación.
pub struct RecorderApp {
    monitors: Vec<MonitorChoice>,
    selected: usize,
    output_dir: PathBuf,

    frame_rate: u32,
    bitrate_mbps: u32,
    capture_cursor: bool,
    capture_audio: bool,

    session: Option<RecordingSession>,
    current: Option<CurrentRecording>,
    last_output: Option<PathBuf>,
    status: String,
    closing: bool,

    events_tx: Sender<RecorderEvent>,
    events_rx: Receiver<RecorderEvent>,

    // Audio: motor persistente (mide siempre, alimenta el encoder al grabar).
    audio: AudioEngine,
    meter_level: f32,

    // Vista previa en vivo.
    preview: Option<PreviewCapture>,
    preview_tx: SyncSender<PreviewFrame>,
    preview_rx: Receiver<PreviewFrame>,
    preview_texture: Option<egui::TextureHandle>,
    preview_monitor_idx: Option<usize>,
    last_preview: Option<(usize, usize, Vec<u8>)>,

    // Monitor de recursos (CPU/RAM del proceso).
    sys: System,
    self_pid: Option<Pid>,
    cpu_divisor: f32,
    cpu_usage: f32,
    mem_mb: f64,
    last_res_refresh: Option<Instant>,

    // Historial de grabaciones y caché de miniaturas.
    history: Vec<HistoryEntry>,
    thumb_textures: HashMap<PathBuf, Option<egui::TextureHandle>>,
}

impl RecorderApp {
    pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        let (events_tx, events_rx) = channel();
        let (preview_tx, preview_rx) = sync_channel(1);

        let config = storage::load_config();
        let history = storage::load_history();

        let monitors = load_monitors();
        let selected = if monitors.is_empty() {
            0
        } else {
            config.selected_monitor.min(monitors.len() - 1)
        };
        let output_dir = config
            .output_dir
            .filter(|p| p.is_dir())
            .unwrap_or_else(default_output_dir);

        let status = if monitors.is_empty() {
            "No se detectaron monitores.".to_owned()
        } else {
            "Listo para grabar.".to_owned()
        };

        let cpu_divisor = std::thread::available_parallelism()
            .map(|n| n.get() as f32)
            .unwrap_or(1.0);

        let mut app = Self {
            monitors,
            selected,
            output_dir,
            frame_rate: config.frame_rate,
            bitrate_mbps: config.bitrate_mbps,
            capture_cursor: config.capture_cursor,
            capture_audio: config.capture_audio,
            session: None,
            current: None,
            last_output: None,
            status,
            closing: false,
            events_tx,
            events_rx,
            audio: AudioEngine::start(),
            meter_level: 0.0,
            preview: None,
            preview_tx,
            preview_rx,
            preview_texture: None,
            preview_monitor_idx: None,
            last_preview: None,
            sys: System::new(),
            self_pid: sysinfo::get_current_pid().ok(),
            cpu_divisor,
            cpu_usage: 0.0,
            mem_mb: 0.0,
            last_res_refresh: None,
            history,
            thumb_textures: HashMap::new(),
        };
        app.restart_preview();
        app
    }

    fn is_recording(&self) -> bool {
        self.session.is_some()
    }

    /// Configuración actual, para persistirla.
    fn current_config(&self) -> Config {
        Config {
            selected_monitor: self.selected,
            frame_rate: self.frame_rate,
            bitrate_mbps: self.bitrate_mbps,
            capture_cursor: self.capture_cursor,
            capture_audio: self.capture_audio,
            output_dir: Some(self.output_dir.clone()),
        }
    }

    /// (Re)inicia la vista previa para el monitor seleccionado.
    fn restart_preview(&mut self) {
        self.preview = None; // el drop detiene la captura anterior
        self.preview_texture = None;
        self.preview_monitor_idx = Some(self.selected);

        let Some(choice) = self.monitors.get(self.selected) else {
            return;
        };
        match PreviewCapture::start(choice.monitor, PREVIEW_HEIGHT, self.preview_tx.clone()) {
            Ok(preview) => self.preview = Some(preview),
            Err(e) => self.status = e,
        }
    }

    /// Toma el último frame de preview disponible y lo sube/actualiza como textura.
    fn update_preview_texture(&mut self, ctx: &egui::Context) {
        let mut latest: Option<PreviewFrame> = None;
        while let Ok(frame) = self.preview_rx.try_recv() {
            latest = Some(frame);
        }
        if let Some(frame) = latest {
            let image =
                egui::ColorImage::from_rgba_unmultiplied([frame.width, frame.height], &frame.rgba);
            match &mut self.preview_texture {
                Some(texture) => texture.set(image, egui::TextureOptions::LINEAR),
                None => {
                    self.preview_texture =
                        Some(ctx.load_texture("preview", image, egui::TextureOptions::LINEAR));
                }
            }
            // Guardamos el último frame para usarlo como miniatura al iniciar la grabación.
            self.last_preview = Some((frame.width, frame.height, frame.rgba));
        }
    }

    /// Suaviza el nivel del medidor (ataque rápido, caída lenta) a partir del motor de audio.
    fn update_meter(&mut self) {
        let raw = self.audio.level().clamp(0.0, 1.0);
        if raw > self.meter_level {
            self.meter_level = raw;
        } else {
            self.meter_level = self.meter_level * 0.85 + raw * 0.15;
        }
    }

    /// Refresca el consumo de CPU/RAM del proceso, como mucho una vez por segundo.
    fn update_resources(&mut self) {
        let now = Instant::now();
        let due = self
            .last_res_refresh
            .map(|t| now.duration_since(t).as_millis() >= 1000)
            .unwrap_or(true);
        if !due {
            return;
        }
        self.last_res_refresh = Some(now);

        let Some(pid) = self.self_pid else {
            return;
        };
        self.sys
            .refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
        if let Some(process) = self.sys.process(pid) {
            self.cpu_usage = process.cpu_usage() / self.cpu_divisor;
            self.mem_mb = process.memory() as f64 / (1024.0 * 1024.0);
        }
    }

    /// Genera una miniatura PNG a partir del último frame de preview.
    fn make_thumbnail(&self, stamp: &str) -> Option<PathBuf> {
        let (w, h, rgba) = self.last_preview.as_ref()?;
        let dir = storage::thumbnails_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{stamp}.png"));
        let image = image::RgbaImage::from_raw(*w as u32, *h as u32, rgba.clone())?;
        image.save(&path).ok().map(|()| path)
    }

    /// Construye la configuración y lanza la grabación.
    fn start_recording(&mut self) {
        let Some(choice) = self.monitors.get(self.selected) else {
            self.status = "No hay un monitor seleccionado.".to_owned();
            return;
        };
        let (width, height, monitor) = (choice.width, choice.height, choice.monitor);

        let now = chrono::Local::now();
        let stamp = now.format("%Y-%m-%d_%H-%M-%S").to_string();
        let created = now.format("%Y-%m-%d %H:%M:%S").to_string();
        let path = self.output_dir.join(format!("grabacion_{stamp}.mp4"));

        let thumbnail = self.make_thumbnail(&stamp);

        // Canal de audio hacia el encoder (alimentado por el motor de audio).
        let (audio_tx, audio_rx) = if self.capture_audio {
            let (tx, rx) = channel::<Vec<u8>>();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        let config = RecordConfig {
            monitor,
            width,
            height,
            path: path.clone(),
            bitrate: self.bitrate_mbps * 1_000_000,
            frame_rate: self.frame_rate,
            capture_cursor: self.capture_cursor,
            capture_audio: self.capture_audio,
        };

        match recorder::start(config, self.events_tx.clone(), audio_rx) {
            Ok(session) => {
                if let Some(tx) = audio_tx {
                    self.audio.start_recording(tx);
                }
                self.session = Some(session);
                self.current = Some(CurrentRecording {
                    path,
                    created,
                    width,
                    height,
                    thumbnail,
                    started: Instant::now(),
                });
                self.status = "Grabando…".to_owned();
                storage::save_config(&self.current_config());
            }
            Err(e) => {
                self.status = e;
            }
        }
    }

    /// Pide detener la grabación en curso.
    fn stop_recording(&mut self) {
        if let Some(session) = &mut self.session {
            session.request_stop();
            self.status = "Deteniendo…".to_owned();
        }
    }

    /// Registra en el historial la grabación que acaba de terminar.
    fn record_history(&mut self) {
        let Some(rec) = self.current.take() else {
            return;
        };
        let size_bytes = std::fs::metadata(&rec.path).map(|m| m.len()).unwrap_or(0);
        let entry = HistoryEntry {
            path: rec.path.clone(),
            created: rec.created,
            duration_secs: rec.started.elapsed().as_secs(),
            size_bytes,
            width: rec.width,
            height: rec.height,
            thumbnail: rec.thumbnail,
        };
        self.history.insert(0, entry);
        storage::save_history(&self.history);
        self.last_output = Some(rec.path);
    }

    /// Procesa los eventos del hilo de captura y actualiza el estado al terminar.
    fn drain_events(&mut self) {
        let mut finished = false;

        while let Ok(event) = self.events_rx.try_recv() {
            match event {
                RecorderEvent::Stopped => {
                    finished = true;
                    self.status = match &self.last_output_or_current() {
                        Some(p) => format!("Guardado: {}", p.display()),
                        None => "Grabación finalizada.".to_owned(),
                    };
                }
                RecorderEvent::Error(e) => {
                    finished = true;
                    self.status = format!("Error: {e}");
                }
            }
        }

        if !finished {
            if let Some(session) = &self.session {
                if session.is_finished() {
                    finished = true;
                    if !self.status.starts_with("Error") {
                        self.status = "Grabación finalizada.".to_owned();
                    }
                }
            }
        }

        if finished {
            self.session = None;
            self.audio.stop_recording();
            self.record_history();
        }
    }

    /// Ruta del archivo que se está/acaba de grabar, para el mensaje de estado.
    fn last_output_or_current(&self) -> Option<PathBuf> {
        self.current
            .as_ref()
            .map(|c| c.path.clone())
            .or_else(|| self.last_output.clone())
    }

    /// Carga en la caché las miniaturas del historial que aún no se han subido como textura.
    fn ensure_thumbnails(&mut self, ctx: &egui::Context) {
        let to_load: Vec<PathBuf> = self
            .history
            .iter()
            .filter_map(|e| e.thumbnail.clone())
            .filter(|t| !self.thumb_textures.contains_key(t))
            .collect();
        for thumb in to_load {
            let texture = load_thumbnail_texture(ctx, &thumb);
            self.thumb_textures.insert(thumb, texture);
        }
    }

    /// Dibuja la vista previa (o un marcador mientras arranca).
    fn draw_preview(&self, ui: &mut egui::Ui) {
        let max_height = 260.0;
        match &self.preview_texture {
            Some(texture) => {
                let size = texture.size_vec2();
                let aspect = if size.x > 0.0 { size.y / size.x } else { 9.0 / 16.0 };
                let mut w = ui.available_width();
                let mut h = w * aspect;
                if h > max_height {
                    h = max_height;
                    w = h / aspect;
                }
                let image =
                    egui::Image::new(egui::load::SizedTexture::new(texture.id(), egui::vec2(w, h)))
                        .corner_radius(6.0);
                ui.vertical_centered(|ui| {
                    ui.add(image);
                });
            }
            None => {
                let (rect, _) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), 160.0),
                    egui::Sense::hover(),
                );
                let painter = ui.painter();
                painter.rect_filled(rect, egui::CornerRadius::same(6), egui::Color32::from_gray(25));
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "Iniciando vista previa…",
                    egui::FontId::proportional(14.0),
                    egui::Color32::from_gray(160),
                );
            }
        }
    }

    /// Dibuja el medidor de nivel de audio (dBFS) con color por zona.
    fn draw_meter(&self, ui: &mut egui::Ui) {
        let level = self.meter_level.clamp(0.0, 1.0);
        let db = if level > 1e-6 { 20.0 * level.log10() } else { -90.0 };
        let norm = ((db + 60.0) / 60.0).clamp(0.0, 1.0); // mapea -60 dB..0 dB a 0..1

        let (rect, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 18.0), egui::Sense::hover());
        let painter = ui.painter();
        let radius = egui::CornerRadius::same(4);
        painter.rect_filled(rect, radius, egui::Color32::from_gray(35));

        if norm > 0.0 {
            let fill =
                egui::Rect::from_min_size(rect.min, egui::vec2(rect.width() * norm, rect.height()));
            let color = if db >= -3.0 {
                egui::Color32::from_rgb(220, 70, 70)
            } else if db >= -12.0 {
                egui::Color32::from_rgb(225, 185, 60)
            } else {
                egui::Color32::from_rgb(70, 190, 90)
            };
            painter.rect_filled(fill, radius, color);
        }

        let label = if level > 1e-6 {
            format!("{db:.0} dB")
        } else {
            "—".to_owned()
        };
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::proportional(12.0),
            egui::Color32::WHITE,
        );
    }

    /// Dibuja la lista del historial de grabaciones con miniaturas.
    fn draw_history(&self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .max_height(190.0)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.history.is_empty() {
                    ui.add_space(6.0);
                    ui.weak("Aún no hay grabaciones.");
                    return;
                }
                for entry in &self.history {
                    self.draw_history_row(ui, entry);
                    ui.separator();
                }
            });
    }

    fn draw_history_row(&self, ui: &mut egui::Ui, entry: &HistoryEntry) {
        ui.horizontal(|ui| {
            // Miniatura.
            let texture = entry
                .thumbnail
                .as_ref()
                .and_then(|t| self.thumb_textures.get(t))
                .and_then(|opt| opt.as_ref());
            match texture {
                Some(tex) => {
                    ui.add(
                        egui::Image::new(egui::load::SizedTexture::new(
                            tex.id(),
                            egui::vec2(96.0, 54.0),
                        ))
                        .corner_radius(4.0),
                    );
                }
                None => {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(96.0, 54.0), egui::Sense::hover());
                    ui.painter().rect_filled(
                        rect,
                        egui::CornerRadius::same(4),
                        egui::Color32::from_gray(30),
                    );
                }
            }

            ui.vertical(|ui| {
                let name = entry
                    .path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "—".to_owned());
                ui.label(egui::RichText::new(name).strong());
                ui.label(
                    egui::RichText::new(format!(
                        "{} · {} · {} · {}×{}",
                        entry.created,
                        format_duration(entry.duration_secs),
                        human_size(entry.size_bytes),
                        entry.width,
                        entry.height,
                    ))
                    .small()
                    .weak(),
                );
                ui.horizontal(|ui| {
                    let exists = entry.path.exists();
                    if ui
                        .add_enabled(exists, egui::Button::new("▶ Abrir").small())
                        .clicked()
                    {
                        let _ = open::that(&entry.path);
                    }
                    if ui
                        .add_enabled(exists, egui::Button::new("📂 Carpeta").small())
                        .clicked()
                    {
                        reveal_in_explorer(&entry.path);
                    }
                    if !exists {
                        ui.label(
                            egui::RichText::new("(no encontrado)")
                                .small()
                                .color(egui::Color32::from_rgb(200, 120, 120)),
                        );
                    }
                });
            });
        });
    }
}

impl eframe::App for RecorderApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        self.drain_events();
        self.update_preview_texture(&ctx);
        self.update_meter();
        self.update_resources();
        self.ensure_thumbnails(&ctx);

        // Si se pide cerrar, persistimos la config; si se graba, paramos antes de salir.
        if ctx.input(|i| i.viewport().close_requested()) {
            storage::save_config(&self.current_config());
            if self.is_recording() {
                self.closing = true;
                self.stop_recording();
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
        }
        if self.closing && !self.is_recording() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        // Barra inferior: consumo de recursos.
        egui::Panel::bottom("recursos").show_inside(ui, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(format!("CPU: {:.0}%", self.cpu_usage)).small());
                ui.separator();
                ui.label(egui::RichText::new(format!("RAM: {:.0} MB", self.mem_mb)).small());
            });
            ui.add_space(2.0);
        });

        egui::CentralPanel::default().show_inside(ui, |ui| {
            let recording = self.is_recording();

            ui.heading("Grabador de Pantalla");
            ui.add_space(6.0);

            self.draw_preview(ui);
            ui.add_space(8.0);

            ui.horizontal(|ui| ui.label("🔊 Audio del sistema"));
            self.draw_meter(ui);
            ui.add_space(10.0);

            // --- Monitor ---
            ui.add_enabled_ui(!recording, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Monitor:");
                    let labels: Vec<String> =
                        self.monitors.iter().map(|m| m.label.clone()).collect();
                    let selected_text = labels
                        .get(self.selected)
                        .cloned()
                        .unwrap_or_else(|| "—".to_owned());
                    let mut selected = self.selected;
                    egui::ComboBox::from_id_salt("monitor")
                        .selected_text(selected_text)
                        .width(280.0)
                        .show_ui(ui, |ui| {
                            for (i, label) in labels.iter().enumerate() {
                                ui.selectable_value(&mut selected, i, label);
                            }
                        });
                    self.selected = selected;
                });
            });
            if self.preview_monitor_idx != Some(self.selected) {
                self.restart_preview();
            }

            ui.add_space(4.0);

            // --- Opciones ---
            ui.add_enabled_ui(!recording, |ui| {
                ui.add(egui::Slider::new(&mut self.frame_rate, 15..=120).text("FPS"));
                ui.add(egui::Slider::new(&mut self.bitrate_mbps, 1..=50).text("Calidad (Mbps)"));
                ui.checkbox(&mut self.capture_cursor, "Capturar el cursor");
                ui.checkbox(&mut self.capture_audio, "Grabar audio del sistema");
            });

            ui.add_space(8.0);

            // --- Carpeta de salida ---
            ui.horizontal(|ui| {
                ui.label("Carpeta:");
                ui.add_enabled_ui(!recording, |ui| {
                    if ui.button("📁 Elegir…").clicked() {
                        if let Some(dir) = rfd::FileDialog::new()
                            .set_directory(&self.output_dir)
                            .pick_folder()
                        {
                            self.output_dir = dir;
                        }
                    }
                });
            });
            ui.label(
                egui::RichText::new(self.output_dir.display().to_string())
                    .small()
                    .weak(),
            );

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(8.0);

            // --- Controles de grabación ---
            ui.vertical_centered(|ui| {
                if recording {
                    let elapsed = self
                        .current
                        .as_ref()
                        .map(|c| c.started.elapsed().as_secs())
                        .unwrap_or(0);
                    ui.label(
                        egui::RichText::new(format!("⏺ {}", format_duration(elapsed)))
                            .size(24.0)
                            .strong()
                            .color(egui::Color32::from_rgb(220, 70, 70)),
                    );
                    ui.add_space(4.0);
                    if ui
                        .add_sized([160.0, 32.0], egui::Button::new("⏹ Detener"))
                        .clicked()
                    {
                        self.stop_recording();
                    }
                } else {
                    let enabled = !self.monitors.is_empty();
                    if ui
                        .add_enabled(
                            enabled,
                            egui::Button::new("⏺ Grabar").min_size([160.0, 32.0].into()),
                        )
                        .clicked()
                    {
                        self.start_recording();
                    }
                }
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(&self.status).italics());
                if !recording {
                    if let Some(path) = self.last_output.clone() {
                        if path.exists() && ui.button("▶ Abrir").clicked() {
                            let _ = open::that(&path);
                        }
                    }
                }
            });

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);
            ui.label(egui::RichText::new("Historial").strong());
            ui.add_space(4.0);
            self.draw_history(ui);
        });

        // Repintamos de continuo para que la vista previa y el medidor vayan en vivo.
        ctx.request_repaint();
    }
}

/// Carga un PNG de miniatura como textura de egui.
fn load_thumbnail_texture(ctx: &egui::Context, path: &Path) -> Option<egui::TextureHandle> {
    let image = image::open(path).ok()?.to_rgba8();
    let (w, h) = image.dimensions();
    let color = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], image.as_raw());
    Some(ctx.load_texture(
        format!("thumb:{}", path.display()),
        color,
        egui::TextureOptions::LINEAR,
    ))
}

/// Abre el explorador de Windows con el archivo seleccionado.
fn reveal_in_explorer(path: &Path) {
    let _ = std::process::Command::new("explorer")
        .arg(format!("/select,{}", path.display()))
        .spawn();
}

/// Formatea una duración en segundos como `mm:ss` (o `h:mm:ss`).
fn format_duration(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Formatea un tamaño en bytes de forma legible.
fn human_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Enumera los monitores activos resolviendo nombre y resolución de cada uno.
fn load_monitors() -> Vec<MonitorChoice> {
    let mut out = Vec::new();
    if let Ok(monitors) = Monitor::enumerate() {
        for (i, monitor) in monitors.into_iter().enumerate() {
            let width = monitor.width().unwrap_or(0);
            let height = monitor.height().unwrap_or(0);
            let name = monitor
                .name()
                .or_else(|_| monitor.device_name())
                .unwrap_or_else(|_| format!("Monitor {}", i + 1));
            let label = format!("#{} · {} ({}×{})", i + 1, name, width, height);
            out.push(MonitorChoice {
                monitor,
                label,
                width,
                height,
            });
        }
    }
    out
}

/// Carpeta de salida por defecto: `%USERPROFILE%\Videos` si existe, si no el directorio actual.
fn default_output_dir() -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let videos = PathBuf::from(profile).join("Videos");
        if videos.is_dir() {
            return videos;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}
