// En compilaciones de release ocultamos la consola de Windows; en debug la dejamos para ver logs.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod hdr;
mod preview;
mod recorder;
mod storage;
mod update;

use app::RecorderApp;

fn main() -> eframe::Result {
    // Modo de prueba sin interfaz: graba unos segundos del monitor primario y sale.
    // Útil para verificar el pipeline (vídeo + audio) sin abrir la ventana.
    if std::env::args().any(|a| a == "--selftest") {
        run_selftest();
        return Ok(());
    }

    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_inner_size([480.0, 800.0])
        .with_min_inner_size([460.0, 680.0])
        .with_title("Grabador de Pantalla");
    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(std::sync::Arc::new(icon));
    }

    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Grabador de Pantalla",
        native_options,
        Box::new(|cc| Ok(Box::new(RecorderApp::new(cc)))),
    )
}

/// Carga el icono de la aplicación (PNG embebido) para la barra de título y la de tareas.
fn load_window_icon() -> Option<eframe::egui::IconData> {
    let bytes = include_bytes!("../assets/icon.png");
    let image = image::load_from_memory(bytes).ok()?.into_rgba8();
    let (width, height) = image.dimensions();
    Some(eframe::egui::IconData {
        rgba: image.into_raw(),
        width,
        height,
    })
}

/// Graba dos MP4 temporales de 5 s del monitor primario —uno completo y otro recortado a su
/// zona central— con el audio del sistema y el micrófono mezclados, y reporta el resultado.
fn run_selftest() {
    let Ok(monitors) = windows_capture::monitor::Monitor::enumerate() else {
        eprintln!("[selftest] no se pudieron enumerar monitores");
        return;
    };
    let Some(monitor) = monitors.into_iter().next() else {
        eprintln!("[selftest] no hay monitores");
        return;
    };
    let width = monitor.width().unwrap_or(0);
    let height = monitor.height().unwrap_or(0);
    let center = [width / 4 & !1, height / 4 & !1, width / 2 & !1, height / 2 & !1];

    let system = audio::AudioEngine::start();
    let mic = audio::AudioEngine::start_with(audio::AudioSource::Microphone(None));
    selftest_pass(monitor, None, &system, &mic, "screen-recorder-selftest.mp4");
    selftest_pass(monitor, Some(center), &system, &mic, "screen-recorder-selftest-region.mp4");
}

fn selftest_pass(
    monitor: windows_capture::monitor::Monitor,
    crop: Option<[u32; 4]>,
    system: &audio::AudioEngine,
    mic: &audio::AudioEngine,
    file: &str,
) {
    use std::sync::mpsc::channel;
    use std::time::{Duration, Instant};

    let seconds = 5u64;
    let (width, height) = match crop {
        Some([_, _, w, h]) => (w, h),
        None => (monitor.width().unwrap_or(0), monitor.height().unwrap_or(0)),
    };
    let path = std::env::temp_dir().join(file);
    let _ = std::fs::remove_file(&path);

    let (events_tx, events_rx) = channel();
    let (sys_tx, sys_rx) = channel();
    let (mic_tx, mic_rx) = channel();
    let audio_start = Instant::now();
    let config = recorder::RecordConfig {
        target: recorder::CaptureTarget::Monitor(monitor),
        width,
        height,
        path: path.clone(),
        bitrate: 8_000_000,
        frame_rate: 30,
        capture_cursor: true,
        capture_audio: true,
        crop,
        audio_start,
    };

    println!("[selftest] grabando {seconds}s ({width}x{height}, recorte {crop:?}) con sistema + micrófono en {}", path.display());
    let mut session = match recorder::start(config, events_tx, vec![sys_rx, mic_rx]) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[selftest] error al iniciar: {e}");
            return;
        }
    };
    system.start_recording(sys_tx, audio_start);
    mic.start_recording(mic_tx, audio_start);

    let mut peak_sys = 0.0f32;
    let mut peak_mic = 0.0f32;
    let until = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < until {
        peak_sys = peak_sys.max(system.level());
        peak_mic = peak_mic.max(mic.level());
        std::thread::sleep(Duration::from_millis(50));
    }
    session.request_stop();

    // Esperamos a que el hilo de captura finalice el MP4.
    let _ = events_rx.recv_timeout(Duration::from_secs(10));
    for _ in 0..50 {
        if session.is_finished() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    system.stop_recording();
    mic.stop_recording();
    drop(session);

    println!("[selftest] pico sistema {peak_sys:.3} · pico micrófono {peak_mic:.3}");
    match std::fs::metadata(&path) {
        Ok(m) if m.len() > 0 => println!("[selftest] OK: {} bytes en {}", m.len(), path.display()),
        Ok(_) => eprintln!("[selftest] FALLO: el archivo quedó vacío"),
        Err(e) => eprintln!("[selftest] FALLO: no se creó el archivo: {e}"),
    }
}
