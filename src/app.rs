//! Interfaz gráfica (egui/eframe): vista previa, medidor de audio, controles, monitor de
//! recursos e historial de grabaciones con miniaturas.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;

use eframe::egui;
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender};
use sysinfo::{Pid, ProcessesToUpdate, System};
use windows_capture::monitor::Monitor;
use windows_capture::window::Window;

use crate::audio::{self, AudioEngine, AudioSource, Microphone};
use crate::preview::{PreviewCapture, PreviewFrame};
use crate::recorder::{self, CaptureTarget, RecordConfig, RecorderEvent, RecordingSession};
use crate::storage::{self, Config, HistoryEntry};
use crate::update::{self, Updater};

/// Perfil del autor, enlazado en la barra inferior.
const AUTHOR_URL: &str = "https://github.com/edgarguitarist";

/// Tras «Ahora no», la misma versión no se vuelve a ofrecer hasta pasado este tiempo.
const UPDATE_SKIP_SECS: i64 = 24 * 3600;

/// Altura (en píxeles) de la vista previa hasta saber a qué tamaño se muestra.
const PREVIEW_HEIGHT: u32 = 720;

/// Altura (en píxeles) de las miniaturas del historial.
const THUMBNAIL_HEIGHT: u32 = 360;

/// Límites de la altura visible de la vista previa al redimensionarla con el tirador.
const PREVIEW_MIN_HEIGHT: f32 = 120.0;
const PREVIEW_MAX_HEIGHT: f32 = 1200.0;

/// Ancho disponible (px) mínimo para que el layout de dos columnas quepa sin aplastar el
/// historial. Por debajo se fuerza el layout vertical aunque el usuario tenga activadas las
/// dos columnas, evitando que la columna derecha quede tan estrecha que el texto se parta
/// letra por letra.
const TWO_COLUMN_MIN_WIDTH: f32 = 620.0;

/// Tipo de fuente a capturar: un monitor completo, una ventana/programa o una región de un monitor.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    Monitor,
    Window,
    Region,
}

/// Lado mínimo (px) de la región grabada.
const REGION_MIN_SIDE: u32 = 16;

/// Pasa una región en fracciones del monitor `[x, y, ancho, alto]` a píxeles, dentro del monitor,
/// con dimensiones pares (H.264 lo exige) y un tamaño mínimo.
fn region_pixels(region: [f32; 4], monitor_w: u32, monitor_h: u32) -> [u32; 4] {
    let axis = |pos: f32, len: f32, total: u32| {
        let side = ((len * total as f32) as u32).clamp(REGION_MIN_SIDE.min(total), total) & !1;
        let start = ((pos * total as f32) as u32).min(total - side) & !1;
        (start, side)
    };
    let (x, w) = axis(region[0], region[2], monitor_w);
    let (y, h) = axis(region[1], region[3], monitor_h);
    [x, y, w, h]
}

/// Un monitor disponible para grabar, con sus datos ya resueltos para mostrarlos.
struct MonitorChoice {
    monitor: Monitor,
    label: String,
    width: u32,
    height: u32,
}

/// Una ventana/programa disponible para grabar.
struct WindowChoice {
    window: Window,
    /// Texto mostrado en el desplegable (ej. "YouTube — chrome.exe").
    label: String,
    /// Título crudo de la ventana, para reseleccionarla al reabrir la app.
    title: String,
    /// PID del proceso dueño de la ventana, para capturar solo su audio.
    pid: u32,
    width: u32,
    height: u32,
}

/// Un programa abierto cuyo audio se puede grabar por separado.
#[derive(Clone)]
struct ProgramChoice {
    pid: u32,
    /// Ejecutable (ej. "chrome.exe").
    name: String,
    /// Título de una de sus ventanas, para reconocerlo en el desplegable.
    title: String,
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
    /// Fuente de captura activa (monitor completo o una ventana/programa).
    source_kind: SourceKind,
    monitors: Vec<MonitorChoice>,
    selected_monitor: usize,
    windows: Vec<WindowChoice>,
    selected_window: usize,
    output_dir: PathBuf,

    frame_rate: u32,
    bitrate_mbps: u32,
    capture_cursor: bool,
    capture_audio: bool,
    capture_mic: bool,
    microphones: Vec<Microphone>,
    /// Id del micrófono elegido; `None` es el predeterminado de Windows.
    mic_id: Option<String>,
    programs: Vec<ProgramChoice>,
    /// Programa cuyo audio se graba en modo Monitor o Región; `None` es todo el sistema.
    audio_program: Option<ProgramChoice>,
    /// Región a grabar en modo Región: `[x, y, ancho, alto]` en fracciones del monitor.
    region: [f32; 4],
    /// Punto (en fracciones) donde empezó el arrastre que está definiendo la región.
    region_drag: Option<egui::Pos2>,

    session: Option<RecordingSession>,
    current: Option<CurrentRecording>,
    last_output: Option<PathBuf>,
    status: String,
    closing: bool,
    updater: Updater,
    update_skipped: Option<(String, i64)>,

    events_tx: Sender<RecorderEvent>,
    events_rx: Receiver<RecorderEvent>,

    // Audio: motor persistente (mide siempre, alimenta el encoder al grabar).
    audio: AudioEngine,
    meter_level: f32,
    /// Motor del micrófono: mide siempre y, si se pide, se mezcla en la grabación.
    mic: AudioEngine,
    mic_meter_level: f32,

    // Vista previa en vivo.
    preview: Option<PreviewCapture>,
    preview_tx: SyncSender<PreviewFrame>,
    /// Altura (px físicos) a la que se muestra la vista previa; la captura escala a ese tamaño.
    preview_target: Arc<AtomicU32>,
    preview_rx: Receiver<PreviewFrame>,
    preview_texture: Option<egui::TextureHandle>,
    /// Clave (tipo de fuente + índice) de la fuente que se está previsualizando; si cambia, se
    /// reinicia la vista previa.
    preview_key: Option<(SourceKind, usize)>,
    last_preview: Option<(usize, usize, Vec<u8>)>,
    /// Altura visible de la vista previa (px), ajustable arrastrando su tirador.
    preview_view_height: f32,
    /// Layout de dos columnas (true) o vertical de una columna (false).
    two_column_layout: bool,
    /// Fracción del ancho (0..1) de la columna izquierda en el layout de dos columnas.
    two_column_split: f32,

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
        let selected_monitor = if monitors.is_empty() {
            0
        } else {
            config.selected_monitor.min(monitors.len() - 1)
        };

        let windows = load_windows();
        let source_kind = if config.capture_region {
            SourceKind::Region
        } else if config.capture_window {
            SourceKind::Window
        } else {
            SourceKind::Monitor
        };
        // Al reabrir, intentamos recuperar la última ventana elegida por su título.
        let selected_window = if config.last_window_title.is_empty() {
            0
        } else {
            windows
                .iter()
                .position(|w| w.title == config.last_window_title)
                .unwrap_or(0)
        };

        let programs = load_programs(&windows);
        let audio_program = config
            .audio_program
            .and_then(|name| programs.iter().find(|p| p.name == name).cloned());

        let mut updater = Updater::new();
        let now = chrono::Local::now().timestamp();
        updater.check_on_start(
            config
                .update_skipped
                .clone()
                .filter(|(_, at)| now - at < UPDATE_SKIP_SECS)
                .map(|(version, _)| version),
        );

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
            source_kind,
            monitors,
            selected_monitor,
            windows,
            selected_window,
            output_dir,
            frame_rate: config.frame_rate,
            bitrate_mbps: config.bitrate_mbps,
            capture_cursor: config.capture_cursor,
            capture_audio: config.capture_audio,
            capture_mic: config.capture_mic,
            microphones: audio::list_microphones(),
            mic_id: config.mic_id.clone(),
            programs,
            audio_program,
            region: config.region,
            region_drag: None,
            session: None,
            current: None,
            last_output: None,
            status,
            closing: false,
            updater,
            update_skipped: config.update_skipped,
            events_tx,
            events_rx,
            audio: AudioEngine::start(),
            meter_level: 0.0,
            mic: AudioEngine::start_with(AudioSource::Microphone(config.mic_id)),
            mic_meter_level: 0.0,
            preview: None,
            preview_tx,
            preview_target: Arc::new(AtomicU32::new(PREVIEW_HEIGHT)),
            preview_rx,
            preview_texture: None,
            preview_key: None,
            last_preview: None,
            preview_view_height: config
                .preview_height
                .clamp(PREVIEW_MIN_HEIGHT, PREVIEW_MAX_HEIGHT),
            two_column_layout: config.two_column_layout,
            two_column_split: config.two_column_split.clamp(0.2, 0.8),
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
        app.audio.set_source(app.current_audio_source());
        app
    }

    fn is_recording(&self) -> bool {
        self.session.is_some()
    }

    /// Configuración actual, para persistirla.
    fn current_config(&self) -> Config {
        Config {
            selected_monitor: self.selected_monitor,
            capture_window: matches!(self.source_kind, SourceKind::Window),
            capture_region: matches!(self.source_kind, SourceKind::Region),
            region: self.region,
            last_window_title: self
                .windows
                .get(self.selected_window)
                .map(|w| w.title.clone())
                .unwrap_or_default(),
            frame_rate: self.frame_rate,
            bitrate_mbps: self.bitrate_mbps,
            capture_cursor: self.capture_cursor,
            capture_audio: self.capture_audio,
            capture_mic: self.capture_mic,
            mic_id: self.mic_id.clone(),
            audio_program: self.audio_program.as_ref().map(|p| p.name.clone()),
            update_skipped: self.update_skipped.clone(),
            output_dir: Some(self.output_dir.clone()),
            preview_height: self.preview_view_height,
            two_column_layout: self.two_column_layout,
            two_column_split: self.two_column_split,
        }
    }

    /// Fuente de audio acorde a la selección: en modo Ventana, solo el audio de ese programa
    /// (incluidos sus procesos hijos, p. ej. el servicio de audio de un navegador); en modo
    /// Monitor o Región, el del programa elegido o el de todo el sistema.
    fn current_audio_source(&self) -> AudioSource {
        match self.source_kind {
            SourceKind::Window => match self.windows.get(self.selected_window) {
                Some(w) if w.pid != 0 => AudioSource::Process {
                    pid: w.pid,
                    include_tree: true,
                },
                _ => AudioSource::System,
            },
            SourceKind::Monitor | SourceKind::Region => match &self.audio_program {
                Some(p) => AudioSource::Process {
                    pid: p.pid,
                    include_tree: true,
                },
                None => AudioSource::System,
            },
        }
    }

    /// Comprueba que el programa elegido para el audio sigue abierto (si se reabrió, toma su PID
    /// nuevo). Si ya no está devuelve el error a mostrar, en vez de grabar otra cosa en silencio.
    fn check_audio_program(&mut self) -> Result<(), String> {
        if !self.capture_audio || self.source_kind == SourceKind::Window {
            return Ok(());
        }
        let Some(program) = self.audio_program.clone() else {
            return Ok(());
        };
        if process_names(&[program.pid]).get(&program.pid) == Some(&program.name) {
            return Ok(());
        }
        self.programs = load_programs(&load_windows());
        match self.programs.iter().find(|p| p.name == program.name) {
            Some(p) => {
                self.audio_program = Some(p.clone());
                self.audio.set_source(self.current_audio_source());
                Ok(())
            }
            None => Err(format!(
                "{} ya no está abierto: elige otro programa o «Todo el sistema».",
                program.name
            )),
        }
    }

    /// Clave (tipo de fuente + índice seleccionado) que identifica la fuente actual.
    fn preview_key_now(&self) -> (SourceKind, usize) {
        match self.source_kind {
            SourceKind::Monitor => (SourceKind::Monitor, self.selected_monitor),
            SourceKind::Window => (SourceKind::Window, self.selected_window),
            SourceKind::Region => (SourceKind::Region, self.selected_monitor),
        }
    }

    /// Fuente de captura activa junto con las dimensiones del vídeo (releídas en vivo para las
    /// ventanas, que pueden haberse redimensionado) y el recorte en modo Región. Devuelve `None`
    /// si no hay nada seleccionado.
    fn current_target(&self) -> Option<(CaptureTarget, u32, u32, Option<[u32; 4]>)> {
        match self.source_kind {
            SourceKind::Monitor => {
                let c = self.monitors.get(self.selected_monitor)?;
                Some((CaptureTarget::Monitor(c.monitor), c.width, c.height, None))
            }
            SourceKind::Region => {
                let c = self.monitors.get(self.selected_monitor)?;
                let crop = region_pixels(self.region, c.width, c.height);
                Some((CaptureTarget::Monitor(c.monitor), crop[2], crop[3], Some(crop)))
            }
            SourceKind::Window => {
                let c = self.windows.get(self.selected_window)?;
                // Releemos el tamaño por si la ventana cambió; H.264 exige dimensiones pares.
                let w = c.window.width().ok().filter(|v| *v > 0).map_or(c.width, |v| v as u32) & !1;
                let h = c.window.height().ok().filter(|v| *v > 0).map_or(c.height, |v| v as u32) & !1;
                Some((CaptureTarget::Window(c.window), w.max(2), h.max(2), None))
            }
        }
    }

    /// Re-enumera las ventanas disponibles conservando la selección por título si sigue presente.
    fn refresh_windows(&mut self) {
        let prev_title = self.windows.get(self.selected_window).map(|w| w.title.clone());
        self.windows = load_windows();
        self.selected_window = prev_title
            .and_then(|t| self.windows.iter().position(|w| w.title == t))
            .unwrap_or(0)
            .min(self.windows.len().saturating_sub(1));
        self.restart_preview();
        self.audio.set_source(self.current_audio_source());
    }

    /// (Re)inicia la vista previa para la fuente seleccionada (monitor o ventana).
    fn restart_preview(&mut self) {
        self.preview = None; // el drop detiene la captura anterior
        self.preview_texture = None;
        self.preview_key = Some(self.preview_key_now());

        let Some((target, ..)) = self.current_target() else {
            return;
        };
        match PreviewCapture::start(target, self.preview_target.clone(), self.preview_tx.clone()) {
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

    /// Suaviza el nivel de los medidores (ataque rápido, caída lenta) a partir de los motores.
    fn update_meter(&mut self) {
        let smooth = |shown: f32, raw: f32| {
            let raw = raw.clamp(0.0, 1.0);
            if raw > shown { raw } else { shown * 0.85 + raw * 0.15 }
        };
        self.meter_level = smooth(self.meter_level, self.audio.level());
        self.mic_meter_level = smooth(self.mic_meter_level, self.mic.level());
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

    /// Genera una miniatura PNG a partir del último frame de preview (recortado en modo Región).
    fn make_thumbnail(&self, stamp: &str) -> Option<PathBuf> {
        let (w, h, rgba) = self.last_preview.as_ref()?;
        let dir = storage::thumbnails_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{stamp}.png"));
        let mut image = image::RgbaImage::from_raw(*w as u32, *h as u32, rgba.clone())?;
        if self.source_kind == SourceKind::Region {
            let [x, y, cw, ch] = region_pixels(self.region, *w as u32, *h as u32);
            image = image::imageops::crop_imm(&image, x, y, cw, ch).to_image();
        }
        if image.height() > THUMBNAIL_HEIGHT {
            let width = (image.width() * THUMBNAIL_HEIGHT / image.height()).max(1);
            image = image::imageops::thumbnail(&image, width, THUMBNAIL_HEIGHT);
        }
        image.save(&path).ok().map(|()| path)
    }

    /// Construye la configuración y lanza la grabación.
    fn start_recording(&mut self) {
        let Some((target, width, height, crop)) = self.current_target() else {
            self.status = match self.source_kind {
                SourceKind::Monitor | SourceKind::Region => {
                    "No hay un monitor seleccionado.".to_owned()
                }
                SourceKind::Window => "No hay una ventana seleccionada.".to_owned(),
            };
            return;
        };
        if let Err(e) = self.check_audio_program() {
            self.status = e;
            return;
        }

        let now = chrono::Local::now();
        let stamp = now.format("%Y-%m-%d_%H-%M-%S").to_string();
        let created = now.format("%Y-%m-%d %H:%M:%S").to_string();
        let path = self.output_dir.join(format!("grabacion_{stamp}.mp4"));

        let thumbnail = self.make_thumbnail(&stamp);

        // Un canal hacia el encoder por cada motor de audio que se graba; allí se mezclan.
        let mut audio_tx: Vec<(&AudioEngine, Sender<Vec<u8>>)> = Vec::new();
        let mut audio_rx = Vec::new();
        for (enabled, engine) in [(self.capture_audio, &self.audio), (self.capture_mic, &self.mic)] {
            if enabled {
                let (tx, rx) = channel::<Vec<u8>>();
                audio_tx.push((engine, tx));
                audio_rx.push(rx);
            }
        }
        let audio_start = Instant::now();

        let config = RecordConfig {
            target,
            width,
            height,
            path: path.clone(),
            bitrate: self.bitrate_mbps * 1_000_000,
            frame_rate: self.frame_rate,
            capture_cursor: self.capture_cursor,
            capture_audio: !audio_rx.is_empty(),
            crop,
            audio_start,
        };

        match recorder::start(config, self.events_tx.clone(), audio_rx) {
            Ok(session) => {
                for (engine, tx) in audio_tx {
                    engine.start_recording(tx, audio_start);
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
            self.mic.stop_recording();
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
    ///
    /// Con `fill_width` (layout de dos columnas) el preview ocupa el ancho disponible —así su
    /// tamaño lo controla el divisor de columnas—; en caso contrario usa la altura ajustable con
    /// su propio tirador.
    /// `fill_max_h`: si es `Some`, llena el ancho con esa altura máxima (layout de dos columnas).
    fn draw_preview(&mut self, ui: &mut egui::Ui, fill_max_h: Option<f32>) {
        let avail_w = ui.available_width();
        match self.preview_texture.as_ref().map(|t| (t.id(), t.size_vec2())) {
            Some((texture_id, size)) => {
                let aspect = if size.x > 0.0 { size.y / size.x } else { 9.0 / 16.0 };
                let (w, h) = if let Some(max_h) = fill_max_h {
                    // Llena el ancho; se limita la altura para dejar sitio a controles y config.
                    let mut w = avail_w;
                    let mut h = w * aspect;
                    if h > max_h {
                        h = max_h;
                        w = h / aspect;
                    }
                    (w, h)
                } else {
                    // La altura la elige el usuario; si el ancho no cabe, se limita al disponible.
                    let mut h = self.preview_view_height;
                    let mut w = h / aspect;
                    if w > avail_w {
                        w = avail_w;
                        h = w * aspect;
                    }
                    (w, h)
                };
                // Margen de 2 px: el redondeo del ancho mueve un poco la altura de un frame a otro.
                let shown = (h * ui.ctx().pixels_per_point()).round() as u32;
                if shown.abs_diff(self.preview_target.load(Ordering::Relaxed)) > 2 {
                    self.preview_target.store(shown, Ordering::Relaxed);
                }
                let region_mode = self.source_kind == SourceKind::Region;
                let editable = region_mode && !self.is_recording();
                let image =
                    egui::Image::new(egui::load::SizedTexture::new(texture_id, egui::vec2(w, h)))
                        .corner_radius(6.0)
                        .sense(if editable { egui::Sense::drag() } else { egui::Sense::hover() });
                let response = ui.vertical_centered(|ui| ui.add(image)).inner;
                if region_mode {
                    self.draw_region_overlay(ui, &response, editable);
                }
            }
            None => {
                let h = self.preview_view_height.min(260.0);
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(avail_w, h), egui::Sense::hover());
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
        // El tirador de altura solo tiene sentido en el layout vertical.
        if fill_max_h.is_none() {
            self.draw_preview_resize_handle(ui);
        }
    }

    /// En modo Región: oscurece lo que queda fuera de la región sobre la vista previa y, si
    /// `editable`, permite redefinirla arrastrando un rectángulo.
    fn draw_region_overlay(&mut self, ui: &egui::Ui, response: &egui::Response, editable: bool) {
        let rect = response.rect;
        let to_norm = |p: egui::Pos2| {
            egui::pos2(
                ((p.x - rect.min.x) / rect.width()).clamp(0.0, 1.0),
                ((p.y - rect.min.y) / rect.height()).clamp(0.0, 1.0),
            )
        };
        if editable {
            if response.hovered() || response.dragged() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
            }
            if response.drag_started() {
                self.region_drag = response.interact_pointer_pos().map(to_norm);
            }
            if let (true, Some(start), Some(pos)) =
                (response.dragged(), self.region_drag, response.interact_pointer_pos())
            {
                let r = egui::Rect::from_two_pos(start, to_norm(pos));
                // Ignoramos los clics sueltos para no reducir la región a un punto.
                if r.width() > 0.01 && r.height() > 0.01 {
                    self.region = [r.min.x, r.min.y, r.width(), r.height()];
                }
            }
            if response.drag_stopped() {
                self.region_drag = None;
            }
        }

        let [x, y, w, h] = self.region;
        let sel = egui::Rect::from_min_size(
            rect.min + egui::vec2(x * rect.width(), y * rect.height()),
            egui::vec2(w * rect.width(), h * rect.height()),
        );
        let painter = ui.painter_at(rect);
        let dim = egui::Color32::from_black_alpha(150);
        for shade in [
            egui::Rect::from_min_max(rect.min, egui::pos2(rect.max.x, sel.min.y)),
            egui::Rect::from_min_max(egui::pos2(rect.min.x, sel.max.y), rect.max),
            egui::Rect::from_min_max(egui::pos2(rect.min.x, sel.min.y), egui::pos2(sel.min.x, sel.max.y)),
            egui::Rect::from_min_max(egui::pos2(sel.max.x, sel.min.y), egui::pos2(rect.max.x, sel.max.y)),
        ] {
            painter.rect_filled(shade, 0.0, dim);
        }
        painter.rect_stroke(
            sel,
            0.0,
            egui::Stroke::new(2.0, egui::Color32::from_rgb(220, 70, 70)),
            egui::StrokeKind::Inside,
        );
    }

    /// Tirador bajo la vista previa: arrastrar verticalmente cambia su altura.
    fn draw_preview_resize_handle(&mut self, ui: &mut egui::Ui) {
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 10.0), egui::Sense::drag());

        let active = response.hovered() || response.dragged();
        let color = if active {
            egui::Color32::from_gray(190)
        } else {
            egui::Color32::from_gray(90)
        };
        let grip = egui::Rect::from_center_size(rect.center(), egui::vec2(64.0, 4.0));
        ui.painter()
            .rect_filled(grip, egui::CornerRadius::same(2), color);

        if active {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
        }
        if response.dragged() {
            self.preview_view_height = (self.preview_view_height + response.drag_delta().y)
                .clamp(PREVIEW_MIN_HEIGHT, PREVIEW_MAX_HEIGHT);
        }
    }

    /// Dibuja un medidor de nivel de audio (dBFS) con color por zona.
    fn draw_meter(ui: &mut egui::Ui, level: f32) {
        let level = level.clamp(0.0, 1.0);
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

    /// Sección de audio: un medidor para el sistema (o el programa) y otro para el micrófono.
    fn draw_audio(&self, ui: &mut egui::Ui) {
        let (label, hint) = match self.current_audio_source() {
            AudioSource::Process { .. } => ("🔊 Programa", "Solo el audio del programa elegido"),
            _ => ("🔊 Sistema", "Lo que suena por los altavoces"),
        };
        for (label, hint, level) in [
            (label, hint, self.meter_level),
            ("🎤 Micrófono", "Nivel del micrófono elegido", self.mic_meter_level),
        ] {
            ui.horizontal(|ui| {
                ui.add_sized([96.0, 18.0], egui::Label::new(label))
                    .on_hover_text(hint);
                Self::draw_meter(ui, level);
            });
        }
    }

    /// Selector de fuente (monitor completo o ventana/programa) con su desplegable
    /// correspondiente. Reinicia la vista previa cuando cambia la fuente seleccionada.
    fn draw_source_selector(&mut self, ui: &mut egui::Ui) {
        let recording = self.is_recording();
        ui.add_enabled_ui(!recording, |ui| {
            ui.horizontal(|ui| {
                ui.label("Fuente:");
                ui.selectable_value(&mut self.source_kind, SourceKind::Monitor, "🖵 Monitor");
                ui.selectable_value(&mut self.source_kind, SourceKind::Window, "🗖 Ventana");
                ui.selectable_value(&mut self.source_kind, SourceKind::Region, "⛶ Región");
            });
            ui.add_space(4.0);
            match self.source_kind {
                SourceKind::Monitor => self.draw_monitor_combo(ui),
                SourceKind::Window => self.draw_window_combo(ui),
                SourceKind::Region => {
                    self.draw_monitor_combo(ui);
                    if let Some((_, w, h, _)) = self.current_target() {
                        ui.label(
                            egui::RichText::new(format!(
                                "Arrastra sobre la vista previa para elegir la zona · {w}×{h}"
                            ))
                            .small()
                            .weak(),
                        );
                    }
                }
            }
        });

        // Si cambió la fuente (tipo o índice), reiniciamos la vista previa y el audio.
        if self.preview_key != Some(self.preview_key_now()) {
            self.restart_preview();
            self.audio.set_source(self.current_audio_source());
        }
    }

    /// Desplegable de monitores.
    fn draw_monitor_combo(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Monitor:");
            let labels: Vec<String> = self.monitors.iter().map(|m| m.label.clone()).collect();
            let selected_text = labels
                .get(self.selected_monitor)
                .cloned()
                .unwrap_or_else(|| "—".to_owned());
            let mut selected = self.selected_monitor;
            egui::ComboBox::from_id_salt("monitor")
                .selected_text(selected_text)
                .width(ui.available_width().min(280.0))
                .truncate()
                .show_ui(ui, |ui| {
                    for (i, label) in labels.iter().enumerate() {
                        ui.selectable_value(&mut selected, i, label);
                    }
                });
            self.selected_monitor = selected;
        });
    }

    /// Desplegable de ventanas/programas, con botón para refrescar la lista.
    fn draw_window_combo(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Ventana:");
            let labels: Vec<String> = self.windows.iter().map(|w| w.label.clone()).collect();
            let selected_text = labels
                .get(self.selected_window)
                .cloned()
                .unwrap_or_else(|| "— (sin ventanas)".to_owned());
            let mut selected = self.selected_window;
            // Se reserva sitio para el botón de refrescar: `truncate` ocupa todo el ancho que haya.
            let width = (ui.available_width() - 44.0).clamp(80.0, 400.0);
            ui.scope(|ui| {
                ui.set_max_width(width);
                egui::ComboBox::from_id_salt("window")
                    .selected_text(selected_text)
                    .width(width)
                    .truncate()
                    .show_ui(ui, |ui| {
                        for (i, label) in labels.iter().enumerate() {
                            ui.selectable_value(&mut selected, i, label);
                        }
                    });
            });
            self.selected_window = selected;

            if ui
                .button("⟳")
                .on_hover_text("Actualizar la lista de ventanas")
                .clicked()
            {
                self.refresh_windows();
            }
        });
        if self.windows.is_empty() {
            ui.label(
                egui::RichText::new("No se encontraron ventanas capturables.")
                    .small()
                    .weak(),
            );
        }
    }

    /// Configuración completa. Con ancho suficiente va en dos columnas: fuente, FPS y calidad a
    /// la izquierda; cursor, audio y carpeta a la derecha.
    fn draw_config(&mut self, ui: &mut egui::Ui) {
        if ui.available_width() >= 700.0 {
            ui.columns(2, |c| {
                self.draw_source_selector(&mut c[0]);
                c[0].add_space(4.0);
                self.draw_sliders(&mut c[0]);
                self.draw_toggles(&mut c[1]);
                c[1].add_space(8.0);
                self.draw_output_folder(&mut c[1]);
            });
        } else {
            self.draw_source_selector(ui);
            ui.add_space(4.0);
            self.draw_sliders(ui);
            self.draw_toggles(ui);
            ui.add_space(8.0);
            self.draw_output_folder(ui);
        }
    }

    /// FPS y calidad.
    fn draw_sliders(&mut self, ui: &mut egui::Ui) {
        ui.add_enabled_ui(!self.is_recording(), |ui| {
            ui.add(egui::Slider::new(&mut self.frame_rate, 15..=120).text("FPS"));
            ui.add(egui::Slider::new(&mut self.bitrate_mbps, 1..=50).text("Calidad (Mbps)"));
        });
    }

    /// Cursor y audio.
    fn draw_toggles(&mut self, ui: &mut egui::Ui) {
        let recording = self.is_recording();
        ui.add_enabled_ui(!recording, |ui| {
            ui.checkbox(&mut self.capture_cursor, "Capturar el cursor");
            ui.horizontal(|ui| {
                if self.source_kind == SourceKind::Window {
                    ui.checkbox(&mut self.capture_audio, "Grabar solo el audio de la ventana");
                } else {
                    ui.checkbox(&mut self.capture_audio, "Grabar audio de:");
                    self.draw_program_combo(ui);
                }
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.capture_mic, "Grabar micrófono:");
                self.draw_mic_combo(ui);
            });
        });
    }

    /// Desplegable del programa cuyo audio se graba; la lista se actualiza al abrirlo.
    fn draw_program_combo(&mut self, ui: &mut egui::Ui) {
        const ALL: &str = "Todo el sistema";
        let current = self.audio_program.as_ref().map(|p| p.pid);
        let mut selected = current;
        let response = egui::ComboBox::from_id_salt("audio_program")
            .selected_text(self.audio_program.as_ref().map_or(ALL, |p| &p.name))
            .width(ui.available_width().min(260.0))
            .truncate()
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut selected, None, ALL);
                for p in &self.programs {
                    // Recortado: un título largo ensancharía la lista más que la ventana.
                    let label = format!("{} — {:.40}", p.name, p.title);
                    ui.selectable_value(&mut selected, Some(p.pid), label);
                }
            })
            .response;
        if selected != current {
            self.audio_program = self
                .programs
                .iter()
                .find(|p| Some(p.pid) == selected)
                .cloned();
            self.audio.set_source(self.current_audio_source());
        } else if response.clicked() {
            self.programs = load_programs(&load_windows());
        }
    }

    /// Desplegable de micrófonos; la lista se actualiza al abrirlo.
    fn draw_mic_combo(&mut self, ui: &mut egui::Ui) {
        const DEFAULT: &str = "Predeterminado de Windows";
        let selected_text = match &self.mic_id {
            None => DEFAULT,
            Some(id) => self
                .microphones
                .iter()
                .find(|m| m.id == *id)
                .map_or("No conectado: uso el predeterminado", |m| &m.name),
        };
        let mut selected = self.mic_id.clone();
        let response = egui::ComboBox::from_id_salt("microphone")
            .selected_text(selected_text)
            .width(ui.available_width().min(260.0))
            .truncate()
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut selected, None, DEFAULT);
                for m in &self.microphones {
                    ui.selectable_value(&mut selected, Some(m.id.clone()), &m.name);
                }
            })
            .response;
        if selected != self.mic_id {
            self.mic_id = selected.clone();
            self.mic.set_source(AudioSource::Microphone(selected));
        } else if response.clicked() {
            self.microphones = audio::list_microphones();
        }
    }

    /// Selector de carpeta de salida.
    fn draw_output_folder(&mut self, ui: &mut egui::Ui) {
        let recording = self.is_recording();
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
    }

    /// Controles de grabación (Grabar/Detener) y línea de estado.
    fn draw_controls(&mut self, ui: &mut egui::Ui) {
        let recording = self.is_recording();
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
    }

    /// Botón para alternar entre el layout vertical y el de dos columnas. Cuando la ventana es
    /// demasiado estrecha (`wide_enough == false`) el layout de dos columnas no cabe, así que el
    /// botón se muestra deshabilitado con una pista.
    fn draw_layout_toggle(&mut self, ui: &mut egui::Ui, wide_enough: bool) {
        if !wide_enough {
            ui.add_enabled(false, egui::Button::new("☰ Una columna"))
                .on_disabled_hover_text("Amplía la ventana para usar dos columnas");
            return;
        }
        let (icon, tip) = if self.two_column_layout {
            ("☰ Una columna", "Cambiar al layout vertical")
        } else {
            ("⊞ Dos columnas", "Cambiar al layout de dos columnas")
        };
        if ui.button(icon).on_hover_text(tip).clicked() {
            self.two_column_layout = !self.two_column_layout;
        }
    }

    /// Dibuja la lista del historial de grabaciones con miniaturas.
    fn draw_history(&self, ui: &mut egui::Ui, max_height: f32) {
        egui::ScrollArea::vertical()
            .max_height(max_height)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // Se ocultan (sin borrarlas) las grabaciones cuyo archivo ya no existe: puede
                // ser un disco desconectado y volver a aparecer.
                let mut any = false;
                for entry in self.history.iter().filter(|e| e.path.exists()) {
                    any = true;
                    self.draw_history_row(ui, entry);
                    ui.separator();
                }
                if !any {
                    ui.add_space(6.0);
                    ui.weak("Aún no hay grabaciones.");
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
                ui.add(egui::Label::new(egui::RichText::new(name).strong()).truncate());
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
                    if ui.small_button("▶ Abrir").clicked() {
                        let _ = open::that(&entry.path);
                    }
                    if ui.small_button("📂 Carpeta").clicked() {
                        reveal_in_explorer(&entry.path);
                    }
                });
            });
        });
    }

    /// Aviso de versión nueva: notas, descarga con progreso y reinicio. Durante una grabación no
    /// se muestra, para no tapar los controles; reaparece al terminarla.
    fn draw_update_window(&mut self, ctx: &egui::Context) {
        self.updater.poll();
        if self.is_recording() {
            return;
        }
        let Some(release) = self.updater.release.clone() else {
            // Sin versión que ofrecer, el resultado de la búsqueda manual va a la línea de estado.
            if let Some(message) = self.updater.message.take() {
                self.status = message;
            }
            return;
        };
        egui::Window::new(format!("Grabador de Pantalla {} disponible", release.version))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                    ui.label(if release.notes.is_empty() {
                        "Hay una versión nueva."
                    } else {
                        &release.notes
                    });
                });
                ui.add_space(8.0);
                if let Some(message) = &self.updater.message {
                    ui.colored_label(egui::Color32::from_rgb(220, 70, 70), message);
                }
                if self.updater.state == update::State::Downloading {
                    ui.add(egui::ProgressBar::new(self.updater.progress()).show_percentage());
                    return;
                }
                ui.horizontal(|ui| {
                    if self.updater.state == update::State::Ready {
                        if ui.button("Reiniciar y actualizar").clicked() {
                            storage::save_config(&self.current_config());
                            match update::install_and_launch() {
                                // Salida directa: cerrar la ventana volvería a escribir la
                                // configuración mientras la versión nueva la está leyendo.
                                Ok(()) => std::process::exit(0),
                                Err(e) => {
                                    self.updater.message = Some(format!("No se pudo instalar: {e}"));
                                }
                            }
                        }
                    } else if ui
                        .button(format!("Actualizar ({})", human_size(release.size)))
                        .clicked()
                    {
                        self.updater.download();
                    }
                    if ui.button("Ahora no").clicked() {
                        self.update_skipped =
                            Some((release.version.clone(), chrono::Local::now().timestamp()));
                        self.updater.release = None;
                        self.updater.message = None;
                        self.updater.state = update::State::Idle;
                        storage::save_config(&self.current_config());
                    }
                });
            });
    }

    /// Autoría y versión, a la derecha de la barra inferior.
    fn draw_credits(&mut self, ui: &mut egui::Ui) {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let small = |text: &str| egui::RichText::new(text).small();
            let can_check = self.updater.state == update::State::Idle && !self.is_recording();
            let version = egui::Link::new(small(&format!("v{}", update::VERSION)));
            if ui
                .add_enabled(can_check, version)
                .on_hover_text("Buscar actualizaciones")
                .clicked()
            {
                self.updater.check_now();
            }
            ui.separator();
            ui.hyperlink_to(small("github.com/edgarguitarist"), AUTHOR_URL);
            ui.label(small("Por Edgar Laz ·"));
        });
    }

    /// Layout vertical clásico: todo apilado en una columna.
    fn draw_vertical_layout(&mut self, ui: &mut egui::Ui) {
        self.draw_preview(ui, None);
        ui.add_space(8.0);

        self.draw_audio(ui);
        ui.add_space(10.0);

        self.draw_config(ui);

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(8.0);

        self.draw_controls(ui);

        ui.add_space(8.0);
        ui.separator();
        ui.add_space(4.0);
        ui.label(egui::RichText::new("Historial").strong());
        ui.add_space(4.0);
        self.draw_history(ui, 190.0);
    }

    /// Layout de dos columnas: a la izquierda preview, controles y configuración;
    /// a la derecha el historial a toda la altura. El divisor central es arrastrable.
    fn draw_two_column_layout(&mut self, ui: &mut egui::Ui) {
        const MIN_COL: f32 = 270.0;
        let handle_w = 8.0;
        let total_w = ui.available_width();
        let col_h = ui.available_height();

        // Ancho de la columna izquierda según la proporción guardada (con mínimos por columna).
        let max_left = (total_w - handle_w - MIN_COL).max(MIN_COL);
        let left_w = (total_w * self.two_column_split).clamp(MIN_COL, max_left);

        ui.horizontal_top(|ui| {
            // --- Columna izquierda: preview, controles y configuración ---
            // Rectángulo fijo: aunque algo dentro no quepa, no empuja el divisor ni el historial.
            let (rect, _) =
                ui.allocate_exact_size(egui::vec2(left_w, col_h), egui::Sense::hover());
            let mut left = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            left.shrink_clip_rect(rect);
            // Scroll propio: con la ventana baja, la configuración no cabe en la columna.
            egui::ScrollArea::vertical()
                .id_salt("columna_izquierda")
                .auto_shrink([false, false])
                .show(&mut left, |ui| {
                    self.draw_preview(ui, Some((col_h * 0.55).max(120.0)));
                    ui.add_space(8.0);
                    self.draw_audio(ui);
                    ui.add_space(10.0);
                    self.draw_controls(ui);

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new("Configuración").strong());
                    ui.add_space(4.0);
                    self.draw_config(ui);
                });

            // --- Divisor central arrastrable ---
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(handle_w, col_h), egui::Sense::drag());
            let active = response.hovered() || response.dragged();
            let color = if active {
                egui::Color32::from_gray(190)
            } else {
                egui::Color32::from_gray(70)
            };
            let line = egui::Rect::from_center_size(rect.center(), egui::vec2(2.0, col_h));
            ui.painter()
                .rect_filled(line, egui::CornerRadius::same(1), color);
            if active {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            }
            if response.dragged() && total_w > 0.0 {
                let new_left = (left_w + response.drag_delta().x).clamp(MIN_COL, max_left);
                self.two_column_split = (new_left / total_w).clamp(0.2, 0.8);
            }

            // --- Columna derecha: historial a toda la altura ---
            ui.vertical(|ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new("Historial").strong());
                ui.add_space(4.0);
                let hist_h = ui.available_height().max(120.0);
                self.draw_history(ui, hist_h);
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

        self.draw_update_window(&ctx);

        // Barra inferior: consumo de recursos, autoría y versión.
        egui::Panel::bottom("recursos").show_inside(ui, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(format!("CPU: {:.0}%", self.cpu_usage)).small());
                ui.separator();
                ui.label(egui::RichText::new(format!("RAM: {:.0} MB", self.mem_mb)).small());
                self.draw_credits(ui);
            });
            ui.add_space(2.0);
        });

        egui::CentralPanel::default().show_inside(ui, |ui| {
            // ¿Cabe el layout de dos columnas? Si no, se fuerza el vertical.
            let wide_enough = ui.available_width() >= TWO_COLUMN_MIN_WIDTH;

            // Cabecera: título y toggle de layout alineado a la derecha.
            ui.horizontal(|ui| {
                ui.heading("Grabador de Pantalla");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.draw_layout_toggle(ui, wide_enough);
                });
            });
            ui.add_space(6.0);

            if self.two_column_layout && wide_enough {
                self.draw_two_column_layout(ui);
            } else {
                self.draw_vertical_layout(ui);
            }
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

/// Enumera las ventanas capturables (con título y tamaño válidos), resolviendo su etiqueta.
fn load_windows() -> Vec<WindowChoice> {
    let mut out = Vec::new();
    let Ok(windows) = Window::enumerate() else {
        return out;
    };
    for window in windows {
        let title = window.title().unwrap_or_default();
        if title.trim().is_empty() {
            continue; // ventanas sin título no aportan nada útil al usuario
        }
        let width = window.width().unwrap_or(0).max(0) as u32;
        let height = window.height().unwrap_or(0).max(0) as u32;
        if width == 0 || height == 0 {
            continue;
        }
        let proc = window.process_name().unwrap_or_default();
        let label = if proc.is_empty() {
            title.clone()
        } else {
            format!("{title} — {proc}")
        };
        let pid = window.process_id().unwrap_or(0);
        out.push(WindowChoice {
            window,
            label,
            title,
            pid,
            width,
            height,
        });
    }
    out
}

/// Nombre del ejecutable de cada proceso que siga abierto.
fn process_names(pids: &[u32]) -> HashMap<u32, String> {
    let pids: Vec<Pid> = pids.iter().map(|p| Pid::from_u32(*p)).collect();
    let mut sys = System::new();
    // `false`: con `true`, sysinfo descarta los PID que vengan repetidos (varias ventanas).
    sys.refresh_processes(ProcessesToUpdate::Some(&pids), false);
    sys.processes()
        .iter()
        .map(|(pid, p)| (pid.as_u32(), p.name().to_string_lossy().into_owned()))
        .collect()
}

/// Programas con ventana, uno por proceso y ordenados por nombre.
fn load_programs(windows: &[WindowChoice]) -> Vec<ProgramChoice> {
    let names = process_names(&windows.iter().map(|w| w.pid).collect::<Vec<_>>());
    let mut out: Vec<ProgramChoice> = Vec::new();
    for w in windows {
        if out.iter().any(|p| p.pid == w.pid) {
            continue;
        }
        if let Some(name) = names.get(&w.pid) {
            out.push(ProgramChoice {
                pid: w.pid,
                name: name.clone(),
                title: w.title.clone(),
            });
        }
    }
    out.sort_by_key(|p| p.name.to_lowercase());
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

#[cfg(test)]
mod tests {
    use super::{load_programs, region_pixels, WindowChoice};
    use windows_capture::window::Window;

    #[test]
    fn programas_uno_por_proceso_y_sin_los_cerrados() {
        let me = std::process::id();
        let window = |pid, title: &str| WindowChoice {
            window: Window::from_raw_hwnd(std::ptr::null_mut()),
            label: String::new(),
            title: title.to_owned(),
            pid,
            width: 1,
            height: 1,
        };
        // Los PID de Windows son múltiplos de 4: u32::MAX no existe.
        let programs = load_programs(&[window(me, "a"), window(me, "b"), window(u32::MAX, "c")]);
        assert_eq!(programs.len(), 1);
        assert_eq!((programs[0].pid, programs[0].title.as_str()), (me, "a"));
        assert!(programs[0].name.ends_with(".exe"));
    }

    #[test]
    fn region_queda_dentro_del_monitor_y_con_lados_pares() {
        assert_eq!(region_pixels([0.25, 0.25, 0.5, 0.5], 1920, 1080), [480, 270, 960, 540]);
        // Lados impares se redondean a pares.
        assert_eq!(region_pixels([0.0, 0.0, 0.5, 0.5], 1001, 1001), [0, 0, 500, 500]);
        // Una región que se sale por la derecha/abajo se desplaza hacia dentro.
        let [x, y, w, h] = region_pixels([0.9, 0.9, 0.5, 0.5], 1920, 1080);
        assert!(x + w <= 1920 && y + h <= 1080 && w == 960 && h == 540);
        // Una región diminuta se agranda al mínimo.
        assert_eq!(region_pixels([0.5, 0.5, 0.0, 0.0], 1920, 1080)[2..], [16, 16]);
    }
}
