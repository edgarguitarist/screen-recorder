//! Vista previa en vivo del monitor: una captura ligera que escala cada frame y lo envía a la
//! interfaz para mostrarlo como textura. Es independiente de la grabación.

use std::sync::mpsc::SyncSender;

use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    GraphicsCaptureItemType, MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};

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
    target_height: u32,
}

struct PreviewHandler {
    tx: SyncSender<PreviewFrame>,
    target_height: u32,
}

impl GraphicsCaptureApiHandler for PreviewHandler {
    type Flags = PreviewFlags;
    type Error = HandlerError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            tx: ctx.flags.tx,
            target_height: ctx.flags.target_height,
        })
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

        // Escalamos manteniendo la proporción a una altura objetivo (downscale por muestreo).
        let dst_h = self.target_height.min(src_h).max(1);
        let dst_w = (src_w * dst_h / src_h).max(1);
        let raw = buffer.as_raw_buffer();

        let mut rgba = vec![0u8; (dst_w * dst_h * 4) as usize];
        for y in 0..dst_h {
            let sy = y * src_h / dst_h;
            let row = sy as usize * pitch;
            for x in 0..dst_w {
                let sx = (x * src_w / dst_w) as usize;
                let si = row + sx * 4;
                let di = ((y * dst_w + x) * 4) as usize;
                // El frame viene en BGRA; egui espera RGBA.
                rgba[di] = raw[si + 2];
                rgba[di + 1] = raw[si + 1];
                rgba[di + 2] = raw[si];
                rgba[di + 3] = 255;
            }
        }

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

/// Una sesión de vista previa en curso. Al soltarse (drop) la detiene.
pub struct PreviewCapture {
    control: Option<CaptureControl<PreviewHandler, HandlerError>>,
}

impl PreviewCapture {
    /// Inicia la vista previa de la fuente indicada (monitor o ventana), escalando a
    /// `target_height` píxeles de alto.
    pub fn start(
        target: CaptureTarget,
        target_height: u32,
        tx: SyncSender<PreviewFrame>,
    ) -> Result<Self, String> {
        match target {
            CaptureTarget::Monitor(m) => Self::start_item(m, target_height, tx),
            CaptureTarget::Window(w) => Self::start_item(w, target_height, tx),
        }
    }

    /// Arranca la vista previa de un ítem concreto (genérico sobre monitor/ventana).
    fn start_item<T>(
        item: T,
        target_height: u32,
        tx: SyncSender<PreviewFrame>,
    ) -> Result<Self, String>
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
            ColorFormat::Bgra8,
            PreviewFlags { tx, target_height },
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
