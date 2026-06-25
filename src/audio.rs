//! Motor de audio del sistema (loopback WASAPI) que vive mientras la app está abierta.
//!
//! Tiene dos funciones:
//! 1. **Medir** el nivel (pico) de lo que suena ahora mismo, para el medidor de la interfaz.
//! 2. **Alimentar** al encoder durante la grabación (cuando hay un "sink" conectado).
//!
//! El audio se produce como PCM **16-bit, 48 kHz, estéreo intercalado**. Como el encoder de
//! `windows-capture` fija el tiempo del audio contando muestras, mientras se graba producimos un
//! flujo **continuo** marcado por un reloj de pared, rellenando con silencio los huecos.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wasapi::{initialize_mta, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};

/// Formato de audio que producimos y que debe coincidir con el del encoder.
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
pub const BITS: u32 = 16;
/// Bytes por frame de audio (todas las muestras de un instante): canales × bytes por muestra.
const BLOCK_ALIGN: usize = (CHANNELS as usize) * (BITS as usize / 8);

/// Estado del destino de grabación; existe solo mientras se está grabando.
struct RecordSink {
    tx: Sender<Vec<u8>>,
    start: Instant,
    sent_frames: u64,
}

/// Estado compartido entre el hilo de audio y la interfaz.
struct Shared {
    /// Nivel de pico actual en [0, 1], guardado como bits de `f32`.
    level: AtomicU32,
    stop: AtomicBool,
}

/// Motor de audio persistente. Al soltarse (drop) detiene el hilo.
pub struct AudioEngine {
    shared: Arc<Shared>,
    sink: Arc<Mutex<Option<RecordSink>>>,
    handle: Option<JoinHandle<()>>,
}

impl AudioEngine {
    /// Arranca el hilo de audio (medición continua del sistema).
    pub fn start() -> Self {
        let shared = Arc::new(Shared {
            level: AtomicU32::new(0),
            stop: AtomicBool::new(false),
        });
        let sink: Arc<Mutex<Option<RecordSink>>> = Arc::new(Mutex::new(None));

        let shared_thread = shared.clone();
        let sink_thread = sink.clone();
        let handle = thread::Builder::new()
            .name("audio-engine".to_owned())
            .spawn(move || run(&shared_thread, &sink_thread))
            .ok();

        Self { shared, sink, handle }
    }

    /// Nivel de pico actual del audio del sistema, en [0, 1].
    pub fn level(&self) -> f32 {
        f32::from_bits(self.shared.level.load(Ordering::Relaxed))
    }

    /// Conecta un destino de grabación: a partir de ahora el audio se envía por `tx`.
    pub fn start_recording(&self, tx: Sender<Vec<u8>>) {
        if let Ok(mut guard) = self.sink.lock() {
            *guard = Some(RecordSink {
                tx,
                start: Instant::now(),
                sent_frames: 0,
            });
        }
    }

    /// Desconecta el destino de grabación; el motor vuelve a solo medir.
    pub fn stop_recording(&self) {
        if let Ok(mut guard) = self.sink.lock() {
            *guard = None;
        }
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Punto de entrada del hilo. Si WASAPI falla, cae a un modo de respaldo (nivel 0 y, si se está
/// grabando, silencio) para no colgar el encoder.
fn run(shared: &Arc<Shared>, sink: &Arc<Mutex<Option<RecordSink>>>) {
    if let Err(e) = capture_loop(shared, sink) {
        eprintln!("[audio] loopback no disponible ({e}); medidor inactivo.");
        fallback_loop(shared, sink);
    }
}

/// Bucle principal: lee el loopback, actualiza el medidor y alimenta la grabación si la hay.
fn capture_loop(
    shared: &Arc<Shared>,
    sink: &Arc<Mutex<Option<RecordSink>>>,
) -> Result<(), Box<dyn std::error::Error>> {
    initialize_mta().ok()?;

    let enumerator = DeviceEnumerator::new()?;
    // Loopback = capturar lo que sale por los altavoces: dispositivo Render + Direction::Capture.
    let device = enumerator.get_default_device(&Direction::Render)?;
    let mut audio_client = device.get_iaudioclient()?;

    // Pedimos 16-bit/48 kHz/estéreo directamente; con autoconvert WASAPI hace la conversión.
    let format = WaveFormat::new(
        BITS as usize,
        BITS as usize,
        &SampleType::Int,
        SAMPLE_RATE as usize,
        CHANNELS as usize,
        None,
    );

    let (_default_period, min_period) = audio_client.get_device_period()?;
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: min_period,
    };
    audio_client.initialize_client(&format, &Direction::Capture, &mode)?;

    let event = audio_client.set_get_eventhandle()?;
    let capture_client = audio_client.get_audiocaptureclient()?;

    let mut queue: VecDeque<u8> = VecDeque::new();
    audio_client.start_stream()?;

    while !shared.stop.load(Ordering::SeqCst) {
        let _ = event.wait_for_event(100);

        if let Err(e) = capture_client.read_from_device_to_deque(&mut queue) {
            eprintln!("[audio] error leyendo del dispositivo: {e}");
        }

        update_level(shared, &queue);

        // Si hay grabación, vamos enviando el audio; si no, descartamos (ya medimos).
        if let Ok(mut guard) = sink.lock() {
            match guard.as_mut() {
                Some(record) => {
                    if !emit_until_now(record, &mut queue) {
                        *guard = None; // el receptor se cerró
                    }
                }
                None => queue.clear(),
            }
        }
    }

    let _ = audio_client.stop_stream();
    Ok(())
}

/// Respaldo cuando no hay loopback: mantiene el nivel a 0 y, si se graba, envía silencio.
fn fallback_loop(shared: &Arc<Shared>, sink: &Arc<Mutex<Option<RecordSink>>>) {
    let mut empty: VecDeque<u8> = VecDeque::new();
    while !shared.stop.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(50));
        shared.level.store(0.0f32.to_bits(), Ordering::Relaxed);
        if let Ok(mut guard) = sink.lock() {
            if let Some(record) = guard.as_mut() {
                if !emit_until_now(record, &mut empty) {
                    *guard = None;
                }
            }
        }
    }
}

/// Calcula el pico de las muestras de la cola y lo publica (con un decaimiento si no hay datos).
fn update_level(shared: &Shared, queue: &VecDeque<u8>) {
    if queue.len() < BLOCK_ALIGN {
        let current = f32::from_bits(shared.level.load(Ordering::Relaxed));
        shared.level.store((current * 0.8).to_bits(), Ordering::Relaxed);
        return;
    }

    let mut peak: f32 = 0.0;
    let mut bytes = queue.iter();
    while let (Some(&lo), Some(&hi)) = (bytes.next(), bytes.next()) {
        let sample = i16::from_le_bytes([lo, hi]) as f32 / 32768.0;
        let magnitude = sample.abs();
        if magnitude > peak {
            peak = magnitude;
        }
    }
    shared.level.store(peak.to_bits(), Ordering::Relaxed);
}

/// Envía las muestras necesarias para cubrir el tiempo transcurrido desde `record.start`,
/// tomándolas de `queue` y rellenando con silencio lo que falte. Devuelve `false` si el
/// receptor se cerró.
fn emit_until_now(record: &mut RecordSink, queue: &mut VecDeque<u8>) -> bool {
    let target = (record.start.elapsed().as_secs_f64() * SAMPLE_RATE as f64) as u64;
    if target <= record.sent_frames {
        return true;
    }

    let need_frames = (target - record.sent_frames) as usize;
    let need_bytes = need_frames * BLOCK_ALIGN;

    let available_bytes = (queue.len() / BLOCK_ALIGN) * BLOCK_ALIGN;
    let take_bytes = need_bytes.min(available_bytes);

    let mut buf: Vec<u8> = Vec::with_capacity(need_bytes);
    buf.extend(queue.drain(..take_bytes));
    buf.resize(need_bytes, 0); // silencio para lo que falte

    if record.tx.send(buf).is_err() {
        return false;
    }
    record.sent_frames = target;
    true
}
