//! Lógica de captura de pantalla y codificación a MP4.
//!
//! Usa `windows-capture` (API `Windows.Graphics.Capture` + Media Foundation), por lo que
//! produce un MP4 con H.264 sin necesidad de ffmpeg. La captura corre en su propio hilo
//! (`start_free_threaded`).
//!
//! La parada NO depende de que lleguen frames: si la pantalla está estática, `on_frame_arrived`
//! no se invoca, así que el encoder se finaliza desde fuera (vía `CaptureControl::callback`) para
//! que el MP4 siempre quede válido.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use parking_lot::Mutex;

use crate::audio;
use crate::hdr::ToneMap;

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
    /// Grabar audio (hay al menos una entrada de audio conectada).
    pub capture_audio: bool,
    /// Recorte `[x, y, ancho, alto]` en píxeles del monitor; `width`/`height` deben coincidir con
    /// el ancho y alto del recorte. `None` graba la fuente completa.
    pub crop: Option<[u32; 4]>,
    /// Instante desde el que los motores de audio cuentan su flujo (`AudioEngine::start_recording`).
    pub audio_start: Instant,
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
    /// Canales por los que llegan los buffers de audio (sistema, micrófono…); se mezclan.
    audio_rx: Vec<Receiver<Vec<u8>>>,
    audio_start: Instant,
    crop: Option<[u32; 4]>,
    /// Monitor con HDR: se captura en RGBA16F y se convierte a SDR en la CPU.
    hdr: Option<ToneMap>,
}

/// Una entrada de audio: su canal, lo recibido aún sin mezclar y los bytes a descartar del
/// principio (el audio anterior al primer frame de vídeo).
struct AudioInput {
    rx: Receiver<Vec<u8>>,
    pending: VecDeque<u8>,
    skip: usize,
}

impl AudioInput {
    /// Pasa a `pending` todo lo recibido, descartando primero lo que quede por saltar.
    fn pull(&mut self) {
        while let Ok(chunk) = self.rx.try_recv() {
            let drop = self.skip.min(chunk.len());
            self.skip -= drop;
            self.pending.extend(&chunk[drop..]);
        }
    }
}

/// Bytes por frame de audio (todas las muestras de un instante).
const AUDIO_BLOCK: usize = (audio::CHANNELS as usize) * (audio::BITS as usize / 8);

/// Mezcla las entradas sumando muestras i16 con saturación. Consume lo que todas tienen en común
/// o, con `flush`, todo (rellenando con silencio la entrada más corta). Devuelve PCM listo.
fn mix_inputs(inputs: &mut [AudioInput], flush: bool) -> Vec<u8> {
    let lens = inputs.iter().map(|i| i.pending.len());
    let n = if flush { lens.max() } else { lens.min() }.unwrap_or(0) / AUDIO_BLOCK * AUDIO_BLOCK;
    if n == 0 {
        return Vec::new();
    }
    if inputs.len() == 1 {
        return inputs[0].pending.drain(..n).collect();
    }
    let mut acc = vec![0i32; n / 2];
    for input in inputs.iter_mut() {
        let take = n.min(input.pending.len() & !1);
        let bytes: Vec<u8> = input.pending.drain(..take).collect();
        for (a, s) in acc.iter_mut().zip(bytes.chunks_exact(2)) {
            *a += i16::from_le_bytes([s[0], s[1]]) as i32;
        }
    }
    acc.iter()
        .flat_map(|&a| (a.clamp(i16::MIN as i32, i16::MAX as i32) as i16).to_le_bytes())
        .collect()
}

/// Copia la imagen BGRA (`pitch` bytes por fila, puede traer relleno) a `out` sin relleno y con
/// las filas de abajo hacia arriba, que es lo que pide `VideoEncoder::send_frame_buffer`.
fn flip_rows(raw: &[u8], pitch: usize, width: usize, height: usize, out: &mut Vec<u8>) {
    let row = width * 4;
    out.clear();
    for y in (0..height).rev() {
        out.extend_from_slice(&raw[y * pitch..y * pitch + row]);
    }
}

/// Handler que recibe los frames capturados y los va codificando al MP4.
struct CaptureHandler {
    encoder: Option<VideoEncoder>,
    events: Sender<RecorderEvent>,
    audio: Vec<AudioInput>,
    audio_start: Instant,
    crop: Option<[u32; 4]>,
    hdr: Option<ToneMap>,
    width: u32,
    height: u32,
    /// Buffer reutilizable para el frame recortado.
    crop_buf: Vec<u8>,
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
        let _ = self.drain_audio(true);
        if let Some(encoder) = self.encoder.take() {
            let _ = encoder.finish();
        }
        if !self.notified {
            self.notified = true;
            let _ = self.events.send(RecorderEvent::Stopped);
        }
    }

    /// Descarta el audio anterior al primer frame de vídeo. La captura de vídeo tarda un instante
    /// en arrancar; sin esto el audio quedaría adelantado respecto a la imagen. Se descarta por
    /// tiempo (no por buffers recibidos) para que todas las entradas queden alineadas entre sí.
    fn discard_pending_audio(&mut self) {
        let frames = (self.audio_start.elapsed().as_secs_f64() * audio::SAMPLE_RATE as f64) as usize;
        for input in &mut self.audio {
            input.skip = frames * AUDIO_BLOCK;
            input.pull();
        }
    }

    /// Mezcla y reenvía al encoder el audio pendiente de las entradas.
    fn drain_audio(&mut self, flush: bool) -> Result<(), HandlerError> {
        for input in &mut self.audio {
            input.pull();
        }
        let pcm = mix_inputs(&mut self.audio, flush);
        if let (Some(encoder), false) = (self.encoder.as_mut(), pcm.is_empty()) {
            encoder.send_audio_buffer(&pcm, 0)?;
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
            audio: f
                .audio_rx
                .into_iter()
                .map(|rx| AudioInput { rx, pending: VecDeque::new(), skip: 0 })
                .collect(),
            audio_start: f.audio_start,
            crop: f.crop,
            hdr: f.hdr,
            width: f.width,
            height: f.height,
            crop_buf: Vec::new(),
            first_frame_seen: false,
            notified: false,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let Some(encoder) = self.encoder.as_mut() else {
            // Ya se finalizó (parada en curso); ignoramos los frames que aún lleguen.
            return Ok(());
        };

        match (self.crop, &self.hdr) {
            (None, None) => encoder.send_frame(frame)?,
            (None, Some(tone)) => {
                let timestamp = frame.timestamp()?.Duration;
                let mut buffer = frame.buffer()?;
                let src = (buffer.width() as usize, buffer.height() as usize);
                let pitch = buffer.row_pitch() as usize;
                let dst = (self.width as usize, self.height as usize);
                tone.to_bgra_flipped(buffer.as_raw_buffer(), pitch, src, dst, &mut self.crop_buf);
                encoder.send_frame_buffer(&self.crop_buf, timestamp)?;
            }
            (Some([x, y, w, h]), tone) => {
                // Si el monitor cambió de resolución y el recorte ya no cabe, saltamos el frame.
                if x + w > frame.width() || y + h > frame.height() {
                    return Ok(());
                }
                let timestamp = frame.timestamp()?.Duration;
                let mut buffer = frame.buffer_crop(x, y, x + w, y + h)?;
                let pitch = buffer.row_pitch() as usize;
                let (w, h) = (w as usize, h as usize);
                match tone {
                    Some(tone) => tone.to_bgra_flipped(buffer.as_raw_buffer(), pitch, (w, h), (w, h), &mut self.crop_buf),
                    None => flip_rows(buffer.as_raw_buffer(), pitch, w, h, &mut self.crop_buf),
                }
                encoder.send_frame_buffer(&self.crop_buf, timestamp)?;
            }
        }

        if self.first_frame_seen {
            self.drain_audio(false)?;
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
/// llega por `audio_rx` (una entrada por motor de audio: sistema, micrófono…) y se mezcla.
pub fn start(
    config: RecordConfig,
    events: Sender<RecorderEvent>,
    audio_rx: Vec<Receiver<Vec<u8>>>,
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
        crop,
        audio_start,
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
        audio_start,
        crop,
        hdr: ToneMap::for_target(&target),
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
        if flags.hdr.is_some() { ColorFormat::Rgba16F } else { ColorFormat::Bgra8 },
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    fn input(samples: &[i16]) -> AudioInput {
        let (_tx, rx) = channel();
        AudioInput {
            rx,
            pending: samples.iter().flat_map(|s| s.to_le_bytes()).collect(),
            skip: 0,
        }
    }

    fn samples(pcm: &[u8]) -> Vec<i16> {
        pcm.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect()
    }

    #[test]
    fn mezcla_suma_con_saturacion_y_espera_a_la_entrada_corta() {
        let mut inputs = vec![input(&[100, -100, 30000, 30000]), input(&[1, 2])];
        // Sin flush solo se mezcla el tramo común (1 frame estéreo = 2 muestras).
        assert_eq!(samples(&mix_inputs(&mut inputs, false)), vec![101, -98]);
        inputs[1].pending.extend(10000i16.to_le_bytes());
        // Con flush se vacía todo; lo que falta se toma como silencio. 30000+10000 satura.
        assert_eq!(samples(&mix_inputs(&mut inputs, true)), vec![i16::MAX, 30000]);
    }

    #[test]
    fn flip_quita_relleno_e_invierte_filas() {
        // 1 px de ancho, 2 filas, pitch de 8 bytes (4 de relleno).
        let raw = [1, 1, 1, 1, 0, 0, 0, 0, 2, 2, 2, 2, 0, 0, 0, 0];
        let mut out = Vec::new();
        flip_rows(&raw, 8, 1, 2, &mut out);
        assert_eq!(out, vec![2, 2, 2, 2, 1, 1, 1, 1]);
    }
}
