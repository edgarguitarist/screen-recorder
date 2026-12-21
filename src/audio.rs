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

use wasapi::{
    initialize_mta, AudioClient, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat,
};

/// Formato de audio que producimos y que debe coincidir con el del encoder.
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
pub const BITS: u32 = 16;
/// Bytes por frame de audio (todas las muestras de un instante): canales × bytes por muestra.
const BLOCK_ALIGN: usize = (CHANNELS as usize) * (BITS as usize / 8);

/// Período de buffer fijo (20 ms en unidades de 100 ns) para el modo de captura por proceso,
/// donde `get_device_period` no está disponible.
const PROCESS_BUFFER_HNS: i64 = 200_000;

/// De dónde se captura el audio.
#[derive(Clone, PartialEq, Eq)]
pub enum AudioSource {
    /// Loopback del dispositivo de reproducción por defecto (todo el sistema).
    System,
    /// Loopback de un proceso concreto (y, si `include_tree`, sus procesos hijos).
    Process { pid: u32, include_tree: bool },
    /// Micrófono con ese id de dispositivo, o el predeterminado de Windows si es `None`.
    Microphone(Option<String>),
}

/// Un micrófono conectado.
pub struct Microphone {
    pub id: String,
    pub name: String,
}

/// Micrófonos activos. Va en un hilo propio porque aquí COM usa MTA y el hilo de la interfaz, STA.
pub fn list_microphones() -> Vec<Microphone> {
    let list = || -> Result<Vec<Microphone>, Box<dyn std::error::Error>> {
        let _ = initialize_mta();
        let devices = DeviceEnumerator::new()?.get_device_collection(&Direction::Capture)?;
        // Se omite el dispositivo que falle, sin perder el resto.
        Ok(devices
            .into_iter()
            .flatten()
            .filter_map(|d| Some(Microphone { id: d.get_id().ok()?, name: d.get_friendlyname().ok()? }))
            .collect())
    };
    thread::spawn(move || list().unwrap_or_default())
        .join()
        .unwrap_or_default()
}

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
    /// Fuente de audio deseada; el hilo reconstruye su cliente cuando cambia.
    source: Mutex<AudioSource>,
}

/// Motor de audio persistente. Al soltarse (drop) detiene el hilo.
pub struct AudioEngine {
    shared: Arc<Shared>,
    sink: Arc<Mutex<Option<RecordSink>>>,
    handle: Option<JoinHandle<()>>,
}

impl AudioEngine {
    /// Arranca el hilo de audio (medición continua) con el audio del sistema.
    pub fn start() -> Self {
        Self::start_with(AudioSource::System)
    }

    /// Arranca el hilo de audio (medición continua) con la fuente indicada.
    pub fn start_with(source: AudioSource) -> Self {
        let shared = Arc::new(Shared {
            level: AtomicU32::new(0),
            stop: AtomicBool::new(false),
            source: Mutex::new(source),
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

    /// Cambia la fuente de audio (sistema o un proceso). El hilo de captura reconstruye su
    /// cliente en cuanto detecta el cambio, así que también afecta al medidor en vivo.
    pub fn set_source(&self, source: AudioSource) {
        if let Ok(mut guard) = self.shared.source.lock() {
            *guard = source;
        }
    }

    /// Nivel de pico actual del audio del sistema, en [0, 1].
    pub fn level(&self) -> f32 {
        f32::from_bits(self.shared.level.load(Ordering::Relaxed))
    }

    /// Conecta un destino de grabación: a partir de ahora el audio se envía por `tx`, cubriendo
    /// el tiempo desde `start`. Varios motores con el mismo `start` producen flujos alineados que
    /// el encoder puede mezclar muestra a muestra.
    pub fn start_recording(&self, tx: Sender<Vec<u8>>, start: Instant) {
        if let Ok(mut guard) = self.sink.lock() {
            *guard = Some(RecordSink {
                tx,
                start,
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

/// Razón por la que el bucle de una fuente concreta terminó.
enum LoopEnd {
    /// Se pidió parar el motor.
    Stop,
    /// La fuente deseada cambió; hay que reconstruir el cliente.
    SourceChanged,
}

/// Fuente de audio deseada en este momento.
fn current_source(shared: &Shared) -> AudioSource {
    shared
        .source
        .lock()
        .map(|g| g.clone())
        .unwrap_or(AudioSource::System)
}

/// Punto de entrada del hilo. Construye un cliente para la fuente deseada y lo corre hasta que se
/// pide parar o la fuente cambia; entonces lo reconstruye. Si una fuente por proceso falla (p. ej.
/// Windows sin soporte), cae al audio del sistema; si falta el micrófono elegido, al
/// predeterminado; si todo falla, mantiene silencio hasta que la fuente cambie, para no colgar el encoder ni consumir CPU en vano.
fn run(shared: &Arc<Shared>, sink: &Arc<Mutex<Option<RecordSink>>>) {
    // COM en modo MTA para este hilo (no en el de la interfaz).
    let _ = initialize_mta();

    loop {
        if shared.stop.load(Ordering::SeqCst) {
            return;
        }
        let source = current_source(shared);

        let end = match capture_once(shared, sink, &source, &source) {
            Ok(end) => end,
            Err(e) => {
                let fallback = match &source {
                    AudioSource::Process { .. } => Some(AudioSource::System),
                    AudioSource::Microphone(Some(_)) => Some(AudioSource::Microphone(None)),
                    _ => None,
                };
                if let Some(fallback) = fallback {
                    eprintln!("[audio] la fuente elegida falló ({e}); uso la predeterminada.");
                    match capture_once(shared, sink, &source, &fallback) {
                        Ok(end) => end,
                        Err(e2) => {
                            eprintln!("[audio] fuente predeterminada no disponible ({e2}); silencio.");
                            if silence_until_change(shared, sink, &source) {
                                return;
                            }
                            continue;
                        }
                    }
                } else {
                    eprintln!("[audio] loopback no disponible ({e}); silencio.");
                    if silence_until_change(shared, sink, &source) {
                        return;
                    }
                    continue;
                }
            }
        };

        match end {
            LoopEnd::Stop => return,
            LoopEnd::SourceChanged => continue,
        }
    }
}

/// Construye el cliente de captura a partir de `use_source` y lee hasta que se pide parar o la
/// fuente deseada deja de ser `run_source`. Se separan ambas fuentes para poder correr el audio
/// del sistema como respaldo (`use_source = System`) mientras la fuente deseada sigue siendo un
/// proceso (`run_source = Process`), sin salir del bucle nada más arrancar.
fn capture_once(
    shared: &Arc<Shared>,
    sink: &Arc<Mutex<Option<RecordSink>>>,
    run_source: &AudioSource,
    use_source: &AudioSource,
) -> Result<LoopEnd, Box<dyn std::error::Error>> {
    let (mut audio_client, buffer_hns) = match use_source {
        AudioSource::System => {
            let enumerator = DeviceEnumerator::new()?;
            // Loopback del sistema: dispositivo Render + Direction::Capture.
            let device = enumerator.get_default_device(&Direction::Render)?;
            let client = device.get_iaudioclient()?;
            let (_default_period, min_period) = client.get_device_period()?;
            (client, min_period)
        }
        AudioSource::Process { pid, include_tree } => {
            // Captura solo el audio de ese proceso (y sus hijos si include_tree). En este modo
            // get_device_period no funciona, así que usamos un período fijo.
            let client = AudioClient::new_application_loopback_client(*pid, *include_tree)?;
            (client, PROCESS_BUFFER_HNS)
        }
        AudioSource::Microphone(id) => {
            // Captura normal (no loopback) del micrófono; autoconvert lo lleva a
            // 48 kHz estéreo aunque el micro sea mono.
            let enumerator = DeviceEnumerator::new()?;
            let device = match id {
                None => enumerator.get_default_device(&Direction::Capture)?,
                // `DeviceEnumerator::get_device` de wasapi 0.23 usa un puntero ya liberado.
                Some(id) => enumerator
                    .get_device_collection(&Direction::Capture)?
                    .into_iter()
                    .flatten()
                    .find(|d| d.get_id().is_ok_and(|other| other == *id))
                    .ok_or("el micrófono elegido no está conectado")?,
            };
            let client = device.get_iaudioclient()?;
            let (_default_period, min_period) = client.get_device_period()?;
            (client, min_period)
        }
    };

    // Pedimos 16-bit/48 kHz/estéreo directamente; con autoconvert WASAPI hace la conversión.
    let format = WaveFormat::new(
        BITS as usize,
        BITS as usize,
        &SampleType::Int,
        SAMPLE_RATE as usize,
        CHANNELS as usize,
        None,
    );
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: buffer_hns,
    };
    audio_client.initialize_client(&format, &Direction::Capture, &mode)?;

    let event = audio_client.set_get_eventhandle()?;
    let capture_client = audio_client.get_audiocaptureclient()?;

    let mut queue: VecDeque<u8> = VecDeque::new();
    audio_client.start_stream()?;

    let end = loop {
        if shared.stop.load(Ordering::SeqCst) {
            break LoopEnd::Stop;
        }
        if current_source(shared) != *run_source {
            break LoopEnd::SourceChanged;
        }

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
    };

    let _ = audio_client.stop_stream();
    Ok(end)
}

/// Mantiene el nivel a 0 y, si se graba, envía silencio, hasta que la fuente deseada cambie o se
/// pida parar. Devuelve `true` si hay que terminar el hilo.
fn silence_until_change(
    shared: &Arc<Shared>,
    sink: &Arc<Mutex<Option<RecordSink>>>,
    run_source: &AudioSource,
) -> bool {
    let mut empty: VecDeque<u8> = VecDeque::new();
    loop {
        if shared.stop.load(Ordering::SeqCst) {
            return true;
        }
        if current_source(shared) != *run_source {
            return false;
        }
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
