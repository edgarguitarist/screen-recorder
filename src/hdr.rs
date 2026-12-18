//! Captura en monitores HDR. Con HDR activo, Windows compone el escritorio en scRGB (lineal,
//! 1.0 = 80 nits) y el contenido SDR queda multiplicado por el «brillo del contenido SDR» (p. ej.
//! 480 nits → 6.0). Capturar en 8 bits recorta todo lo que pasa de 1.0 y la imagen sale quemada.
//! Aquí se captura en RGBA 16F y se lleva a sRGB de 8 bits: se divide por el blanco SDR, se
//! recorta en 1.0 y se aplica la curva sRGB, todo con una tabla por valor de f16.

use std::mem::size_of;

use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};

use crate::recorder::CaptureTarget;

/// Tabla de valor f16 (sus 16 bits) → canal sRGB de 8 bits.
pub struct ToneMap {
    lut: Vec<u8>,
}

impl ToneMap {
    /// `white`: valor scRGB que corresponde al blanco SDR (nits del blanco SDR / 80).
    pub fn new(white: f32) -> Self {
        let lut = (0..=u16::MAX)
            .map(|bits| {
                let v = f16_to_f32(bits) / white;
                if !(v > 0.0) {
                    return 0; // negativos y NaN
                }
                // El SDR sale exacto; las luces HDR (> blanco SDR) se recortan, como en SDR.
                let v = v.min(1.0);
                let s = if v <= 0.003_130_8 { 12.92 * v } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
                (s * 255.0 + 0.5) as u8
            })
            .collect();
        Self { lut }
    }

    /// Para la fuente dada: `Some` si su monitor tiene HDR activo.
    pub fn for_target(target: &CaptureTarget) -> Option<Self> {
        // shortcut: una ventana usa el monitor donde está al empezar; si se mueve a otro con
        // distinto HDR durante la grabación, el tono queda mal hasta reiniciar.
        let monitor = match target {
            CaptureTarget::Monitor(m) => *m,
            CaptureTarget::Window(w) => w.monitor()?,
        };
        sdr_white(&monitor.device_name().ok()?).map(Self::new)
    }

    /// Canal sRGB de un valor f16 leído en `raw[i..i + 2]`.
    #[inline]
    pub fn channel(&self, raw: &[u8], i: usize) -> u8 {
        self.lut[u16::from_le_bytes([raw[i], raw[i + 1]]) as usize]
    }

    /// Convierte un frame RGBA16F (`pitch` bytes por fila) de `sw`×`sh` a BGRA de `dw`×`dh` sin
    /// relleno y de abajo hacia arriba (lo que pide `VideoEncoder::send_frame_buffer`). Si los
    /// tamaños difieren (ventana redimensionada) copia la parte común y deja el resto en negro.
    pub fn to_bgra_flipped(
        &self,
        raw: &[u8],
        pitch: usize,
        (sw, sh): (usize, usize),
        (dw, dh): (usize, usize),
        out: &mut Vec<u8>,
    ) {
        out.clear();
        out.resize(dw * dh * 4, 0);
        let w = sw.min(dw);
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(8);
        let rows_per = dh.div_ceil(threads).max(1);
        std::thread::scope(|s| {
            for (chunk_i, chunk) in out.chunks_mut(rows_per * dw * 4).enumerate() {
                s.spawn(move || {
                    for (k, row) in chunk.chunks_exact_mut(dw * 4).enumerate() {
                        let sy = dh - 1 - (chunk_i * rows_per + k);
                        if sy >= sh {
                            continue;
                        }
                        let src = sy * pitch;
                        for x in 0..w {
                            let si = src + x * 8;
                            let d = &mut row[x * 4..x * 4 + 4];
                            d[0] = self.channel(raw, si + 4);
                            d[1] = self.channel(raw, si + 2);
                            d[2] = self.channel(raw, si);
                            d[3] = 255;
                        }
                    }
                });
            }
        });
    }
}

/// Blanco SDR en escala scRGB (nits / 80) del monitor GDI `device_name` (`\\.\DISPLAY1`), o
/// `None` si no tiene HDR activo o no se puede consultar.
fn sdr_white(device_name: &str) -> Option<f32> {
    unsafe {
        let (mut np, mut nm) = (0u32, 0u32);
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).ok().ok()?;
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut np,
            paths.as_mut_ptr(),
            &mut nm,
            modes.as_mut_ptr(),
            None,
        )
        .ok()
        .ok()?;

        for p in &paths[..np as usize] {
            let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            name.header = header(DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>(), p.sourceInfo.adapterId, p.sourceInfo.id);
            if DisplayConfigGetDeviceInfo(&mut name.header) != 0 {
                continue;
            }
            let len = name.viewGdiDeviceName.iter().position(|&c| c == 0).unwrap_or(32);
            if String::from_utf16_lossy(&name.viewGdiDeviceName[..len]) != device_name {
                continue;
            }

            let mut color = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO::default();
            color.header = header(DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO, size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>(), p.targetInfo.adapterId, p.targetInfo.id);
            // Bit 1 de la unión: advancedColorEnabled.
            if DisplayConfigGetDeviceInfo(&mut color.header) != 0 || color.Anonymous.value & 2 == 0 {
                return None;
            }
            let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
            white.header = header(DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>(), p.targetInfo.adapterId, p.targetInfo.id);
            if DisplayConfigGetDeviceInfo(&mut white.header) != 0 {
                return Some(1.0);
            }
            // SDRWhiteLevel viene en milésimas de 80 nits.
            return Some((white.SDRWhiteLevel as f32 / 1000.0).max(1.0));
        }
        None
    }
}

fn header(
    kind: windows::Win32::Devices::Display::DISPLAYCONFIG_DEVICE_INFO_TYPE,
    size: usize,
    adapter: windows::Win32::Foundation::LUID,
    id: u32,
) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER { r#type: kind, size: size as u32, adapterId: adapter, id }
}

fn f16_to_f32(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = (h >> 10) & 0x1f;
    let man = (h & 0x3ff) as f32;
    sign * match exp {
        0 => man * 2f32.powi(-24),
        31 if man == 0.0 => f32::INFINITY,
        31 => f32::NAN,
        e => (1.0 + man / 1024.0) * 2f32.powi(e as i32 - 15),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: u16 = 0x3c00; // 1.0 en f16
    const SIX: u16 = 0x4600; // 6.0 en f16

    #[test]
    fn f16_basicos() {
        assert_eq!(f16_to_f32(ONE), 1.0);
        assert_eq!(f16_to_f32(SIX), 6.0);
        assert_eq!(f16_to_f32(0xc000), -2.0);
        assert!(f16_to_f32(0x7e00).is_nan());
    }

    #[test]
    fn blanco_sdr_es_casi_blanco_y_lo_negativo_es_negro() {
        let t = ToneMap::new(6.0);
        let at = |bits: u16| t.lut[bits as usize];
        assert_eq!(at(SIX), 255);
        assert_eq!(at(0x5000), 255); // 32.0: luz HDR, recortada
        assert_eq!(at(0), 0);
        assert_eq!(at(0xc000), 0);
        assert_eq!(at(0x7e00), 0);
        // Un gris medio (0.18 del blanco) no debe salir quemado.
        assert!((100..140).contains(&at(0x3c52)), "gris: {}", at(0x3c52)); // ≈1.08 = 0.18×6
    }

    #[test]
    fn convierte_a_bgra_invertido_y_rellena_lo_que_sobra() {
        let t = ToneMap::new(1.0);
        // 1×2 px: fila 0 rojo puro, fila 1 azul puro (RGBA16F, sin relleno).
        let px = |r: u16, g: u16, b: u16| [r, g, b, ONE].iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
        let raw = [px(ONE, 0, 0), px(0, 0, ONE)].concat();
        let mut out = Vec::new();
        t.to_bgra_flipped(&raw, 8, (1, 2), (2, 2), &mut out);
        // Abajo-arriba: la primera fila de salida es la azul. La columna sobrante queda negra.
        assert_eq!(out, vec![255, 0, 0, 255, 0, 0, 0, 0, 0, 0, 255, 255, 0, 0, 0, 0]);
    }
}
