//! Persistencia en JSON de la configuración y del historial de grabaciones.
//!
//! Los datos viven en `%APPDATA%\screen-recorder\` (config.json, history.json y las miniaturas).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Carpeta de datos de la aplicación.
pub fn data_dir() -> PathBuf {
    let base = std::env::var("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    base.join("screen-recorder")
}

/// Carpeta donde se guardan las miniaturas.
pub fn thumbnails_dir() -> PathBuf {
    data_dir().join("thumbnails")
}

fn ensure_dir(path: &Path) {
    let _ = std::fs::create_dir_all(path);
}

/// Configuración persistente de la aplicación.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Config {
    pub selected_monitor: usize,
    /// Si es true la fuente de captura es una ventana/programa; si no, un monitor completo.
    pub capture_window: bool,
    /// Título de la última ventana elegida, para intentar reseleccionarla al reabrir la app.
    pub last_window_title: String,
    pub frame_rate: u32,
    pub bitrate_mbps: u32,
    pub capture_cursor: bool,
    pub capture_audio: bool,
    /// Mezclar el micrófono en la grabación.
    pub capture_mic: bool,
    /// Si es true la fuente es una región de un monitor (tiene prioridad sobre `capture_window`).
    pub capture_region: bool,
    /// Región elegida `[x, y, ancho, alto]`, en fracciones (0..1) del monitor.
    pub region: [f32; 4],
    pub output_dir: Option<PathBuf>,
    /// Altura (en píxeles) elegida para la vista previa, ajustable arrastrando su tirador.
    pub preview_height: f32,
    /// Si es true se usa el layout de dos columnas; si no, el vertical de una columna.
    pub two_column_layout: bool,
    /// Fracción del ancho (0..1) ocupada por la columna izquierda en el layout de dos columnas.
    pub two_column_split: f32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            selected_monitor: 0,
            capture_window: false,
            last_window_title: String::new(),
            frame_rate: 30,
            bitrate_mbps: 12,
            capture_cursor: true,
            capture_audio: true,
            capture_mic: false,
            capture_region: false,
            region: [0.25, 0.25, 0.5, 0.5],
            output_dir: None,
            preview_height: 360.0,
            two_column_layout: false,
            two_column_split: 0.5,
        }
    }
}

/// Una grabación registrada en el historial.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct HistoryEntry {
    pub path: PathBuf,
    /// Fecha/hora de creación, legible (ej. "2026-06-13 15:30:00").
    pub created: String,
    pub duration_secs: u64,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    /// Ruta a la miniatura PNG, si se pudo generar.
    pub thumbnail: Option<PathBuf>,
}

/// Carga la configuración; devuelve los valores por defecto si no existe o está corrupta.
pub fn load_config() -> Config {
    let path = data_dir().join("config.json");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Guarda la configuración (silencioso: los errores de E/S no deben tumbar la app).
pub fn save_config(config: &Config) {
    ensure_dir(&data_dir());
    if let Ok(json) = serde_json::to_string_pretty(config) {
        let _ = std::fs::write(data_dir().join("config.json"), json);
    }
}

/// Carga el historial (más reciente primero, según se haya guardado).
pub fn load_history() -> Vec<HistoryEntry> {
    let path = data_dir().join("history.json");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Guarda el historial completo.
pub fn save_history(entries: &[HistoryEntry]) {
    ensure_dir(&data_dir());
    if let Ok(json) = serde_json::to_string_pretty(entries) {
        let _ = std::fs::write(data_dir().join("history.json"), json);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrip() {
        let config = Config {
            selected_monitor: 2,
            capture_window: true,
            last_window_title: "Chrome".to_owned(),
            frame_rate: 60,
            bitrate_mbps: 20,
            capture_cursor: false,
            capture_audio: true,
            capture_mic: true,
            capture_region: true,
            region: [0.1, 0.2, 0.3, 0.4],
            output_dir: Some(PathBuf::from(r"C:\Videos")),
            preview_height: 480.0,
            two_column_layout: true,
            two_column_split: 0.6,
        };
        let json = serde_json::to_string(&config).unwrap();
        let back: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(back.selected_monitor, 2);
        assert!(back.capture_window);
        assert_eq!(back.last_window_title, "Chrome");
        assert_eq!(back.frame_rate, 60);
        assert_eq!(back.bitrate_mbps, 20);
        assert!(!back.capture_cursor);
        assert_eq!(back.output_dir, Some(PathBuf::from(r"C:\Videos")));
        assert_eq!(back.preview_height, 480.0);
        assert!(back.two_column_layout);
        assert_eq!(back.two_column_split, 0.6);
        assert!(back.capture_mic && back.capture_region);
        assert_eq!(back.region, [0.1, 0.2, 0.3, 0.4]);
    }

    #[test]
    fn config_uses_defaults_for_missing_fields() {
        // Un JSON parcial (p. ej. de una versión anterior) debe completar con los valores por defecto.
        let back: Config = serde_json::from_str("{\"frame_rate\": 45}").unwrap();
        assert_eq!(back.frame_rate, 45);
        assert_eq!(back.bitrate_mbps, 12); // valor por defecto
        assert!(back.capture_audio); // valor por defecto
    }

    #[test]
    fn history_roundtrip() {
        let entries = vec![HistoryEntry {
            path: PathBuf::from(r"D:\grabaciones\a.mp4"),
            created: "2026-06-13 10:00:00".to_owned(),
            duration_secs: 12,
            size_bytes: 345_000,
            width: 1920,
            height: 1080,
            thumbnail: Some(PathBuf::from("a.png")),
        }];
        let json = serde_json::to_string(&entries).unwrap();
        let back: Vec<HistoryEntry> = serde_json::from_str(&json).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].path, PathBuf::from(r"D:\grabaciones\a.mp4"));
        assert_eq!(back[0].duration_secs, 12);
        assert_eq!(back[0].size_bytes, 345_000);
    }
}
