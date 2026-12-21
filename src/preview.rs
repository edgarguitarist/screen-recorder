//! Vista previa en vivo del monitor: una captura ligera que escala cada frame y lo envía a la
//! interfaz para mostrarlo como textura. Es independiente de la grabación.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::Arc;

use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    GraphicsCaptureItemType, MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};

use crate::hdr::ToneMap;
use crate::recorder::CaptureTarget;

type HandlerError = Box<dyn std::error::Error + Send + Sync>;

/// Un frame de vista previa ya escalado y en formato RGBA listo para egui.
pub struct PreviewFrame {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

struct PreviewFlags {
    tx: SyncSender<PreviewFrame>,
    target_height: Arc<AtomicU32>,
    hdr: Option<ToneMap>,
}

struct PreviewHandler {
    tx: SyncSender<PreviewFrame>,
    target_height: Arc<AtomicU32>,
    hdr: Option<ToneMap>,
}

impl GraphicsCaptureApiHandler for PreviewHandler {
    type Flags = PreviewFlags;
    type Error = HandlerError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        let f = ctx.flags;
        Ok(Self { tx: f.tx, target_height: f.target_height, hdr: f.hdr })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let mut buffer = frame.buffer()?;
        let src_w = buffer.width();
        let src_h = buffer.height();
        let pitch = buffer.row_pitch() as usize; // bytes por fila (puede incluir padding)
        if src_w == 0 || src_h == 0 {
            return Ok(());
        }

        // Escalamos manteniendo la proporción a la altura con la que se está mostrando.
        let dst_h = self.target_height.load(Ordering::Relaxed).min(src_h).max(1);
        let dst_w = (src_w * dst_h / src_h).max(1);
        let raw = buffer.as_raw_buffer();

        let (src, dst) = ((src_w as usize, src_h as usize), (dst_w as usize, dst_h as usize));
        let rgba = match &self.hdr {
            // RGBA16F: cada canal son 2 bytes.
            Some(tone) => downscale(src, dst, |x, y| {
                let i = y * pitch + x * 8;
                [tone.channel(raw, i), tone.channel(raw, i + 2), tone.channel(raw, i + 4)]
            }),
            // El frame viene en BGRA; egui espera RGBA.
            None => downscale(src, dst, |x, y| {
                let i = y * pitch + x * 4;
                [raw[i + 2], raw[i + 1], raw[i]]
            }),
        };

        // Si la interfaz va por detrás, descartamos: solo importa el frame más reciente.
        let _ = self.tx.try_send(PreviewFrame {
            width: dst_w as usize,
            height: dst_h as usize,
            rgba,
        });

        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Reduce la imagen `src` (ancho, alto) a `dst` en RGBA, promediando 2×2 muestras repartidas por el
/// área de cada píxel de destino: con una sola, el texto y las líneas finas salen rotos.
fn downscale(
    src: (usize, usize),
    dst: (usize, usize),
    pixel: impl Fn(usize, usize) -> [u8; 3],
) -> Vec<u8> {
    // Las dos muestras de cada píxel de destino, a 1/4 y 3/4 de su lado.
    let samples = |src: usize, dst: usize| -> Vec<[usize; 2]> {
        (0..dst)
            .map(|i| [1, 3].map(|q| (4 * i + q) * src / (4 * dst)))
            .collect()
    };
    let columns = samples(src.0, dst.0);
    let mut rgba = Vec::with_capacity(dst.0 * dst.1 * 4);
    for [y0, y1] in samples(src.1, dst.1) {
        for &[x0, x1] in &columns {
            let (a, b, c, d) = (pixel(x0, y0), pixel(x1, y0), pixel(x0, y1), pixel(x1, y1));
            for i in 0..3 {
                let sum = a[i] as u16 + b[i] as u16 + c[i] as u16 + d[i] as u16;
                rgba.push(((sum + 2) / 4) as u8);
            }
            rgba.push(255);
        }
    }
    rgba
}

/// Una sesión de vista previa en curso. Al soltarse (drop) la detiene.
pub struct PreviewCapture {
    control: Option<CaptureControl<PreviewHandler, HandlerError>>,
}

impl PreviewCapture {
    /// Inicia la vista previa de la fuente indicada (monitor o ventana), escalando a
    /// `target_height` píxeles de alto (se relee en cada frame).
    pub fn start(
        target: CaptureTarget,
        target_height: Arc<AtomicU32>,
        tx: SyncSender<PreviewFrame>,
    ) -> Result<Self, String> {
        let flags = PreviewFlags { tx, target_height, hdr: ToneMap::for_target(&target) };
        match target {
            CaptureTarget::Monitor(m) => Self::start_item(m, flags),
            CaptureTarget::Window(w) => Self::start_item(w, flags),
        }
    }

    /// Arranca la vista previa de un ítem concreto (genérico sobre monitor/ventana).
    fn start_item<T>(item: T, flags: PreviewFlags) -> Result<Self, String>
    where
        T: TryInto<GraphicsCaptureItemType> + Send + 'static,
    {
        let settings = Settings::new(
            item,
            CursorCaptureSettings::WithCursor,
            DrawBorderSettings::Default,
            SecondaryWindowSettings::Default,
            // Limitamos la cadencia de la preview (~30 fps) para no cargar el sistema.
            MinimumUpdateIntervalSettings::Custom(std::time::Duration::from_millis(33)),
            DirtyRegionSettings::Default,
            if flags.hdr.is_some() { ColorFormat::Rgba16F } else { ColorFormat::Bgra8 },
            flags,
        );

        let control = PreviewHandler::start_free_threaded(settings)
            .map_err(|e| format!("No se pudo iniciar la vista previa: {e}"))?;

        Ok(Self { control: Some(control) })
    }

    /// Detiene la vista previa (no hay archivo que finalizar, así que basta con parar).
    pub fn stop(&mut self) {
        if let Some(control) = self.control.take() {
            let _ = control.stop();
        }
    }
}

impl Drop for PreviewCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::downscale;

    #[test]
    fn downscale_promedia_y_a_tamano_real_no_cambia_nada() {
        // Damero de blanco y negro: a la mitad queda gris, no blanco o negro según dónde caiga.
        let checker = |x: usize, y: usize| [if (x + y) % 2 == 0 { 255 } else { 0 }; 3];
        assert_eq!(downscale((4, 4), (2, 2), checker), [128, 128, 128, 255].repeat(4));
        let ident = |x: usize, y: usize| [x as u8, y as u8, 7];
        assert_eq!(downscale((2, 2), (2, 2), ident), [0, 0, 7, 255, 1, 0, 7, 255, 0, 1, 7, 255, 1, 1, 7, 255]);
    }
}
