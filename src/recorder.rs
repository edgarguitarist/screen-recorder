//! Lógica de captura de pantalla y codificación a MP4.
//!
//! Usa `windows-capture` (API `Windows.Graphics.Capture` + Media Foundation), por lo que
//! produce un MP4 con H.264 sin necesidad de ffmpeg. La captura corre en su propio hilo
//! (`start_free_threaded`).
//!
//! La parada NO depende de que lleguen frames: si la pantalla está estática, `on_frame_arrived`
//! no se invoca, así que el encoder se finaliza desde fuera (vía `CaptureControl::callback`) para
//! que el MP4 siempre quede válido.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::thread;

use parking_lot::Mutex;

use crate::audio;

use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::encoder::{
    AudioSettingsBuilder, ContainerSettingsBuilder, VideoEncoder, VideoSettingsBuilder,
    VideoSettingsSubType,
};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    GraphicsCaptureItemType, MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

/// Error usado por el handler de captura.
type HandlerError = Box<dyn std::error::Error + Send + Sync>;

/// Fuente de la captura: un monitor completo o una ventana/programa concreto. Ambos tipos son
/// ligeros (`Copy`), así que se comparten sin problema entre la vista previa y la grabación.
#[derive(Clone, Copy)]
pub enum CaptureTarget {
    Monitor(Monitor),
    Window(Window),
}

/// Eventos que el hilo de captura envía de vuelta a la GUI.
pub enum RecorderEvent {
    /// La grabación terminó y el archivo quedó guardado.
    Stopped,
    /// Ocurrió un error durante la grabación. Reservado para reportes en vivo a futuro.
    #[allow(dead_code)]
    Error(String),
}

/// Parámetros con los que se inicia una grabación.
pub struct RecordConfig {
    pub target: CaptureTarget,
    pub width: u32,
    pub height: u32,
    pub path: PathBuf,
    /// Bitrate del vídeo en bits por segundo.
    pub bitrate: u32,
    pub frame_rate: u32,
    pub capture_cursor: bool,
    /// Grabar también el audio del sistema (loopback).
    pub capture_audio: bool,
}

/// Datos que se pasan al handler a través de las `Flags` de la captura.
struct Flags {
    events: Sender<RecorderEvent>,
    width: u32,
    height: u32,
    path: PathBuf,
    bitrate: u32,
    frame_rate: u32,
    audio_enabled: bool,
    /// Canal por el que llegan los buffers de audio del hilo de loopback.
    audio_rx: Option<Receiver<Vec<u8>>>,
}

/// Handler que recibe los frames capturados y los va codificando al MP4.
struct CaptureHandler {
    encoder: Option<VideoEncoder>,
    events: Sender<RecorderEvent>,
    audio_rx: Option<Receiver<Vec<u8>>>,
    /// Se pone a `true` tras el primer frame de vídeo (para alinear el inicio del audio).
    first_frame_seen: bool,
    /// Evita enviar el evento `Stopped` más de una vez.
    notified: bool,
}

impl CaptureHandler {
    /// Finaliza el encoder (cierra el MP4) y avisa una sola vez. Idempotente.
    ///
    /// Puede llamarse desde el hilo de la captura (`on_closed`) o desde fuera al parar.
    fn finalize(&mut self) {
        // Vaciamos el audio pendiente antes de cerrar para no perder el tramo final.
        let _ = self.drain_audio();
        if let Some(encoder) = self.encoder.take() {
            let _ = encoder.finish();
        }
        if !self.notified {
            self.notified = true;
            let _ = self.events.send(RecorderEvent::Stopped);
        }
    }

    /// Descarta el audio capturado antes del primer frame de vídeo. La captura de vídeo tarda
    /// un instante en arrancar; sin esto el audio quedaría adelantado respecto a la imagen.
    fn discard_pending_audio(&mut self) {
        if let Some(rx) = &self.audio_rx {
            while rx.try_recv().is_ok() {}
        }
    }

    /// Reenvía al encoder todos los buffers de audio pendientes en el canal.
    fn drain_audio(&mut self) -> Result<(), HandlerError> {
        // Recogemos primero para liberar el préstamo de `audio_rx` antes de tocar el encoder.
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        if let Some(rx) = &self.audio_rx {
            while let Ok(chunk) = rx.try_recv() {
                chunks.push(chunk);
            }
        }
        if let Some(encoder) = self.encoder.as_mut() {
            for chunk in chunks {
                encoder.send_audio_buffer(&chunk, 0)?;
            }
        }
        Ok(())
    }
}

impl GraphicsCaptureApiHandler for CaptureHandler {
    type Flags = Flags;
    type Error = HandlerError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        let f = ctx.flags;

        // El formato de audio debe coincidir con el que produce el hilo de loopback.
        let audio_settings = if f.audio_enabled {
            AudioSettingsBuilder::default()
                .sample_rate(audio::SAMPLE_RATE)
                .channel_count(audio::CHANNELS)
                .bit_per_sample(audio::BITS)
        } else {
            AudioSettingsBuilder::default().disabled(true)
        };

        let encoder = VideoEncoder::new(
            VideoSettingsBuilder::new(f.width, f.height)
                // H.264 por compatibilidad universal (el predeterminado del crate es HEVC).
                .sub_type(VideoSettingsSubType::H264)
                .bitrate(f.bitrate)
                .frame_rate(f.frame_rate),
            audio_settings,
            ContainerSettingsBuilder::default(),
            &f.path,
        )?;

        Ok(Self {
            encoder: Some(encoder),
            events: f.events,
            audio_rx: f.audio_rx,
            first_frame_seen: false,
            notified: false,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if let Some(encoder) = self.encoder.as_mut() {
            encoder.send_frame(frame)?;
        } else {
            // Ya se finalizó (parada en curso); ignoramos los frames que aún lleguen.
            return Ok(());
        }

        if self.first_frame_seen {
            self.drain_audio()?;
        } else {
            // Primer frame: descartamos el audio previo para alinear los inicios de A/V.
            self.first_frame_seen = true;
            self.discard_pending_audio();
        }

        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        // El monitor dejó de estar disponible: finalizamos lo grabado hasta ahora.
        self.finalize();
        Ok(())
    }
}

/// Una grabación en curso. Mantener viva esta estructura mantiene la captura activa.
pub struct RecordingSession {
    control: Option<CaptureControl<CaptureHandler, HandlerError>>,
    callback: Arc<Mutex<CaptureHandler>>,
    finished: Arc<AtomicBool>,
    stop_started: bool,
}

impl RecordingSession {
    /// Detiene la grabación de forma limpia y en segundo plano (finaliza el MP4 y para la
    /// captura), sin bloquear la interfaz. Funciona aunque no lleguen más frames.
    pub fn request_stop(&mut self) {
        if self.stop_started {
            return;
        }
        self.stop_started = true;

        let Some(control) = self.control.take() else {
            return;
        };
        let callback = self.callback.clone();
        let finished = self.finished.clone();

        thread::spawn(move || {
            // 1. Finalizar el encoder con lo grabado (cierra el MP4 aunque no haya más frames).
            callback.lock().finalize();
            // 2. Detener el hilo de captura (postea WM_QUIT y hace join).
            let _ = control.stop();
            // 3. Marcar como terminada.
            finished.store(true, Ordering::SeqCst);
        });
    }

    /// Indica si la grabación ya terminó por completo.
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }
}

/// Inicia una grabación en un hilo aparte y devuelve la sesión asociada. El audio (si lo hay)
/// llega por `audio_rx`, alimentado por el motor de audio persistente de la interfaz.
pub fn start(
    config: RecordConfig,
    events: Sender<RecorderEvent>,
    audio_rx: Option<Receiver<Vec<u8>>>,
) -> Result<RecordingSession, String> {
    let RecordConfig {
        target,
        width,
        height,
        path,
        bitrate,
        frame_rate,
        capture_cursor,
        capture_audio,
    } = config;

    let cursor = if capture_cursor {
        CursorCaptureSettings::WithCursor
    } else {
        CursorCaptureSettings::WithoutCursor
    };

    let flags = Flags {
        events,
        width,
        height,
        path,
        bitrate,
        frame_rate,
        audio_enabled: capture_audio,
        audio_rx,
    };

    // El tipo capturado (monitor o ventana) es genérico en `Settings`, así que despachamos aquí.
    match target {
        CaptureTarget::Monitor(m) => start_item(m, cursor, flags),
        CaptureTarget::Window(w) => start_item(w, cursor, flags),
    }
}

/// Arranca la captura de un ítem concreto (monitor o ventana) en su propio hilo.
fn start_item<T>(item: T, cursor: CursorCaptureSettings, flags: Flags) -> Result<RecordingSession, String>
where
    T: TryInto<GraphicsCaptureItemType> + Send + 'static,
{
    let settings = Settings::new(
        item,
        cursor,
        DrawBorderSettings::Default,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        flags,
    );

    let control = CaptureHandler::start_free_threaded(settings)
        .map_err(|e| format!("No se pudo iniciar la captura: {e}"))?;

    let callback = control.callback();

    Ok(RecordingSession {
        control: Some(control),
        callback,
        finished: Arc::new(AtomicBool::new(false)),
        stop_started: false,
    })
}
