# Grabador de Pantalla

Grabador de pantalla para **Windows** escrito en Rust, con interfaz gráfica. Captura un
monitor completo con el **audio del sistema** y lo guarda como vídeo **MP4 (H.264 + AAC)**.

No necesita ffmpeg: usa la API nativa `Windows.Graphics.Capture` + Media Foundation a través
del crate [`windows-capture`](https://crates.io/crates/windows-capture) para el vídeo, y
[`wasapi`](https://crates.io/crates/wasapi) (loopback) para el audio. La interfaz está hecha
con [`egui`/`eframe`](https://crates.io/crates/eframe).

## Características

- **Vista previa en vivo** del monitor antes y durante la grabación.
- **Medidor de audio** (dBFS) que muestra en tiempo real el nivel de lo que está sonando.
- **Historial de grabaciones** con miniaturas, persistente entre sesiones (incluso de carpetas
  distintas). Un clic abre el vídeo con el reproductor predeterminado o lo muestra en el explorador.
- **Monitor de recursos**: consumo de CPU y RAM de la aplicación.
- **Configuración persistente** (monitor, FPS, calidad, cursor, audio, carpeta) en JSON.
- Selección del monitor a grabar (con su resolución).
- **Grabación del audio del sistema** (lo que suena por los altavoces) o **de un solo programa**,
  sincronizado con el vídeo. Al grabar una ventana se graba solo el audio de ese programa.
- **Micrófono** opcional, mezclado con lo anterior, con selector de dispositivo.
- **Actualizaciones**: al abrir avisa si hay una versión nueva en los
  [releases](https://github.com/edgarguitarist/screen-recorder/releases/latest), la descarga y se
  reinicia. También se puede buscar a mano con un clic en la versión, abajo a la derecha.
- Ajuste de **FPS** (15–120) y **calidad/bitrate** (1–50 Mbps).
- Captura opcional del cursor.
- Elección de la carpeta de salida; el archivo se nombra con la fecha y hora
  (`grabacion_AAAA-MM-DD_HH-MM-SS.mp4`).
- Cronómetro de grabación y cierre seguro (al cerrar la ventana mientras se graba, finaliza el
  MP4 antes de salir para no dejarlo corrupto).

## Requisitos

- Windows 10 1903+ / Windows 11.
- [Rust](https://rustup.rs/) (edición 2024; probado con Rust 1.94).

## Uso

```powershell
# Ejecutar en modo desarrollo
cargo run

# Compilar versión optimizada (sin ventana de consola)
cargo build --release
# El ejecutable queda en target\release\screen-recorder.exe

# Prueba rápida sin interfaz: graba 5 s del monitor primario y verifica el MP4
cargo run -- --selftest
```

1. Elige el monitor, los FPS, la calidad y si quieres capturar el cursor.
2. (Opcional) Cambia la carpeta de salida con **📁 Elegir…**.
3. Pulsa **⏺ Grabar**. Para terminar, pulsa **⏹ Detener**.
4. El vídeo se guarda en la carpeta elegida.

## Estructura del código

| Archivo            | Responsabilidad                                                        |
| ------------------ | --------------------------------------------------------------------- |
| `src/main.rs`      | Punto de entrada; lanza la ventana `eframe` (o el modo `--selftest`). |
| `src/app.rs`       | Interfaz gráfica (egui): vista previa, medidor, controles y cronómetro. |
| `src/recorder.rs`  | Captura de vídeo en un hilo aparte y codificación del MP4 (`windows-capture`). |
| `src/audio.rs`     | Motor de audio del sistema (loopback WASAPI): mide el nivel y alimenta el encoder al grabar. |
| `src/preview.rs`   | Vista previa en vivo (captura ligera escalada) en su propio hilo.     |
| `src/update.rs`    | Busca el último release en GitHub, baja el `.exe` y reemplaza el actual. |
| `src/storage.rs`   | Persistencia en JSON de la configuración y del historial (`%APPDATA%\screen-recorder\`). |

Los datos (config.json, history.json y las miniaturas) se guardan en `%APPDATA%\screen-recorder\`.

## Notas

- El audio se captura como loopback del dispositivo de reproducción **predeterminado**. Si cambias
  de dispositivo de salida a mitad de grabación, el audio puede dejar de capturarse.
- Para mantener la sincronía, el audio se entrega como un flujo continuo (rellenando con silencio
  los huecos), porque el encoder fija el tiempo del audio contando muestras.
- La parada finaliza el MP4 desde fuera del bucle de frames, así que el archivo queda **válido
  aunque la pantalla esté completamente estática** (en ese caso `Windows.Graphics.Capture` no
  entrega frames nuevos y el vídeo tendrá menos fotogramas, pero se reproduce sin problemas).

## Ideas para ampliar

- Selector de **códec** (H.264 / HEVC).
- **Atajo de teclado global** para iniciar/detener.
- Bandeja del sistema y cuenta atrás antes de empezar.
