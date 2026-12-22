# CLAUDE.md

Este archivo orienta a Claude Code (claude.ai/code) al trabajar en este repositorio.

Grabador de pantalla para **Windows** escrito en **Rust** con interfaz gráfica (egui/eframe).
Captura un monitor completo con el **audio del sistema** (loopback WASAPI) y lo guarda como
**MP4 (H.264 + AAC)** usando la API nativa `Windows.Graphics.Capture` + Media Foundation a
través del crate `windows-capture`. No requiere ffmpeg.

## Comandos principales

```powershell
# Ejecutar en modo desarrollo (con consola para ver logs)
cargo run

# Compilar versión optimizada (release oculta la consola de Windows)
cargo build --release
# El ejecutable queda en target\release\screen-recorder.exe

# Prueba rápida del pipeline sin interfaz: graba dos MP4 temporales de 5 s del monitor
# primario (completo y recortado a su zona central) con sistema + micrófono mezclados.
cargo run -- --selftest

# Ejecutar los tests (config/historial, mezcla de audio, volteo de filas, región en píxeles, versiones)
cargo test
```

Requiere Rust edición **2024** (probado con 1.94) y Windows 10 1903+ / Windows 11.

## Arquitectura

La app arranca una ventana `eframe`; el estado vive en `RecorderApp` (`src/app.rs`), cuyo
método `ui()` se repinta de continuo (`request_repaint`) para mantener en vivo la vista previa
y el medidor. La captura y el audio corren en hilos aparte y se comunican con la interfaz por
canales `std::sync::mpsc`.

Flujo real:

- **`src/main.rs`** — Punto de entrada. Configura `eframe::NativeOptions` y lanza `RecorderApp`.
  Si recibe `--selftest`, ejecuta `run_selftest()` (arma manualmente `RecordConfig` + `AudioEngine`
  + `recorder::start`, graba 5 s y comprueba el archivo) sin abrir ventana. En release usa
  `#![windows_subsystem = "windows"]` para ocultar la consola.
- **`src/app.rs`** — Toda la interfaz egui: vista previa, dos medidores de audio (dBFS: sistema o
  programa, y micrófono), selector de **fuente** (monitor completo, una ventana/programa concreto o
  una **región** de un monitor, que se elige arrastrando sobre la vista previa —
  `draw_region_overlay`— y se guarda en fracciones del monitor; `region_pixels` la pasa a píxeles
  pares dentro del monitor), sliders de FPS/bitrate, selector
  de carpeta, controles Grabar/Detener con cronómetro, monitor de recursos (CPU/RAM del proceso vía
  `sysinfo`) e historial con miniaturas. El selector de fuente (`draw_source_selector`) alterna
  entre `SourceKind::Monitor` (desplegable de monitores) y `SourceKind::Window` (desplegable de
  ventanas de `load_windows()` + botón ⟳ para refrescar). `current_target()` resuelve la fuente
  elegida a un `CaptureTarget` con sus dimensiones (releídas en vivo y redondeadas a pares para las
  ventanas, que pueden redimensionarse) y, en modo Región, el recorte. Soporta dos layouts (vertical y de dos columnas); si la
  ventana es más estrecha que `TWO_COLUMN_MIN_WIDTH` se fuerza el vertical aunque el usuario tenga
  activadas las dos columnas (evita que el historial quede aplastado). `start_recording()` construye
  `RecordConfig`, crea un canal de audio por motor grabado (sistema y/o micrófono, con el mismo
  `audio_start`) y arranca `recorder::start` + `start_recording` de cada motor. `drain_events()` procesa
  los `RecorderEvent` del hilo de captura y, al terminar, registra la grabación en el historial.
  Al cerrar la ventana mientras se graba, cancela el cierre, detiene la grabación (para finalizar
  el MP4) y luego cierra.
- **`src/recorder.rs`** — Captura de vídeo y codificación del MP4. Define `CaptureTarget`
  (enum `Monitor`/`Window`, ambos ligeros `Copy`); `start()` desestructura `RecordConfig` y despacha
  a `start_item::<T>()`, genérico sobre cualquier `T: TryInto<GraphicsCaptureItemType>` (monitor o
  ventana). Configura `windows-capture` (`Settings` + `VideoEncoder` con `VideoSettingsSubType::H264`)
  y lanza la captura con `start_free_threaded`. `CaptureHandler` recibe cada frame (`on_frame_arrived`), lo
  codifica y vuelca el audio pendiente. Con `crop` (modo Región) recorta el frame en la GPU
  (`Frame::buffer_crop`), lo voltea (`flip_rows`: sin relleno y de abajo hacia arriba) y lo envía
  con `send_frame_buffer`. Las entradas de audio (`AudioInput`) se mezclan sumando muestras con
  saturación (`mix_inputs`); el audio previo al primer frame se descarta **por tiempo** desde
  `audio_start`, así todas las entradas quedan alineadas. `RecordingSession::request_stop()` finaliza el
  encoder desde un hilo aparte, de modo que el MP4 queda **válido aunque la pantalla esté
  estática** (sin frames nuevos). Descarta el audio previo al primer frame para alinear A/V.
- **`src/audio.rs`** — Motor de audio (loopback WASAPI vía `wasapi`) que vive mientras la app está
  abierta. La fuente (`AudioSource`) puede ser **todo el sistema** (dispositivo de render por
  defecto), **un micrófono** (`AudioSource::Microphone(id)`, `None` = el predeterminado; captura normal; la app tiene un
  segundo `AudioEngine` para él, creado con `start_with`) o **un proceso concreto**
  (`AudioClient::new_application_loopback_client`, con
  `include_tree` para incluir procesos hijos como el servicio de audio de un navegador). `AudioEngine`
  corre un hilo que construye el cliente de la fuente deseada (`capture_once`) y lo reconstruye
  cuando `set_source` cambia la fuente (así el medidor y la grabación siguen a la ventana elegida).
  Lee en **PCM 16-bit, 48 kHz, estéreo** (constantes `SAMPLE_RATE`, `CHANNELS`, `BITS` — deben
  coincidir con las del encoder), publica el nivel de pico para el medidor y, si hay una grabación
  conectada (`start_recording`), envía un flujo **continuo** al encoder rellenando con silencio los
  huecos (`emit_until_now`, sincronizado por reloj de pared). Si el modo por proceso falla (Windows
  sin soporte), cae al audio del sistema; si todo falla, mantiene silencio (`silence_until_change`)
  para no colgar el encoder.
- **`src/update.rs`** — Actualizador (mismo esquema que el `Actualizador.kt` de Lince, Clima y
  Reproductor). Al abrir (solo en release) o al pulsar la versión en la barra inferior consulta
  `releases/latest` con el `curl.exe` de Windows, baja el primer asset `.exe` a
  `screen-recorder.exe.new` y, al reiniciar, renombra el actual a `.exe.old` (se borra en el
  siguiente arranque). «Ahora no» calla esa versión 24 h (`Config::update_skipped`).
- **`src/preview.rs`** — Vista previa en vivo, independiente de la grabación. `PreviewCapture::start`
  acepta el mismo `CaptureTarget` (monitor o ventana) y despacha a `start_item::<T>()`. Usa
  `windows-capture` limitado a ~30 fps; cada frame se reduce (`downscale`, promedio de 2×2 muestras) a la altura
  en píxeles con la que se está mostrando (`preview_target`), se convierte de BGRA a RGBA y se envía por un `sync_channel(1)` (solo importa el frame
  más reciente). El último frame se reutiliza como miniatura al iniciar una grabación.
- **`src/storage.rs`** — Persistencia en JSON. `Config` (monitor, fuente ventana + título de la
  última ventana, región, FPS, bitrate, cursor, audio y su programa, micrófono y su id, carpeta, layout) e `HistoryEntry` (ruta, fecha, duración, tamaño, resolución, miniatura) se
  guardan en `%APPDATA%\screen-recorder\` (config.json, history.json y `thumbnails\`). `Config`
  usa `#[serde(default)]` para tolerar JSON parciales de versiones anteriores.

Los tests unitarios están en `app`, `hdr`, `preview`, `recorder`, `storage` y `update`.

Datos en disco: config, historial y miniaturas se guardan en `%APPDATA%\screen-recorder\`. Los
vídeos se nombran `grabacion_AAAA-MM-DD_HH-MM-SS.mp4` en la carpeta de salida elegida (por
defecto `%USERPROFILE%\Videos`).

## Estructura del repo

```
screen-recorder/
├── Cargo.toml          # Paquete y dependencias
├── Cargo.lock
├── build.rs            # Embebe assets/icon.ico en el .exe (recurso Windows, vía winresource)
├── assets/
│   ├── icon.ico        # Icono del .exe (multi-resolución, para Explorador/barra de tareas)
│   └── icon.png        # Mismo icono en PNG, embebido para el icono de la ventana
├── README.md           # Documentación de usuario (no modificar aquí)
├── CLAUDE.md           # Este archivo
└── src/
    ├── main.rs         # Entrada; ventana eframe o modo --selftest
    ├── app.rs          # Interfaz egui y estado de la app (RecorderApp)
    ├── recorder.rs     # Captura de vídeo y codificación MP4 (windows-capture)
    ├── audio.rs        # Motor de audio del sistema (loopback WASAPI)
    ├── preview.rs      # Vista previa en vivo (captura ligera escalada)
    ├── update.rs      # Actualizador desde los releases de GitHub
    ├── hdr.rs          # Monitores HDR: captura RGBA16F → sRGB 8 bits (blanco SDR)
    └── storage.rs      # Persistencia JSON de config e historial
```

## Dependencias clave (Cargo.toml)

- `eframe` / egui — interfaz gráfica.
- `windows-capture` — captura de pantalla y codificación MP4 (H.264/AAC).
- `wasapi` — captura del audio del sistema (loopback).
- `sysinfo` — consumo de CPU/RAM del proceso.
- `image` (feature `png`) — miniaturas del historial.
- `serde` / `serde_json` — persistencia en JSON.
- `chrono` — fecha/hora para nombrar archivos y el historial.
- `rfd` — diálogo para elegir carpeta de salida.
- `open` — abrir el vídeo grabado con el reproductor predeterminado.
- `parking_lot` — mutex para la sesión de grabación.
- `winresource` (build-dependency) — embebe el icono en el `.exe` al compilar (`build.rs`).

## Notas

- En modo **Monitor** y **Región** el audio es, por defecto, el loopback del dispositivo de
  reproducción **predeterminado**, o el de un programa elegido (`audio_program`); cambiar de salida a mitad de grabación puede detener la captura de audio. En
  modo **Ventana** se captura solo el audio del **programa** de esa ventana (*process loopback*, con
  `include_tree` para cubrir procesos hijos como el servicio de audio de un navegador). El *process
  loopback* requiere Windows 10 20H1+/11; si no está disponible se cae al audio del sistema.
- La captura por ventana usa `Windows.Graphics.Capture` a nivel de **HWND**: se puede grabar un
  programa/ventana, pero **no una pestaña suelta** de un navegador (todas comparten la misma
  ventana). Si la ventana se minimiza el frame se congela; si se cierra, `on_closed` finaliza el
  MP4. El encoder es de tamaño fijo: si la ventana se redimensiona, `send_frame` hace *padding* del
  frame, así que el archivo sigue válido.
- La sincronía A/V se logra entregando el audio como flujo continuo marcado por reloj de pared; el
  encoder fija el tiempo del audio contando muestras.
- **HDR**: si el monitor de la fuente tiene HDR activo (`hdr::ToneMap::for_target`, vía
  `DisplayConfigGetDeviceInfo`), grabación y vista previa capturan en `Rgba16F`, dividen por el
  blanco SDR del monitor, recortan en 1.0 y pasan a sRGB en la CPU (`send_frame_buffer`). Sin HDR
  se sigue capturando `Bgra8` por GPU como antes.
- `.cargo/config.toml` enlaza el runtime de Visual C++ estático (`+crt-static`): el `.exe` es
  portable y no necesita vcredist.
- **Publicar una versión**: subir `version` en `Cargo.toml`, `cargo build --release` y
  `gh release create vX.Y.Z target/release/screen-recorder.exe --title … --notes …`. El tag debe
  coincidir con `Cargo.toml` o la app ofrecerá la misma versión una y otra vez.
- No hay CI ni scripts de build adicionales: todo se gestiona con `cargo`.
