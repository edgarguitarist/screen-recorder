//! Avisa de las versiones nuevas publicadas en GitHub, baja el `.exe` y se reemplaza a sí mismo
//! (el mismo esquema que el `Actualizador` de Lince, Clima y Reproductor).
//!
//! La red va por el `curl.exe` que trae Windows desde la 1803: así no hace falta un cliente HTTP.

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{channel, Receiver, Sender};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const API: &str = "https://api.github.com/repos/edgarguitarist/screen-recorder/releases/latest";

/// Evita que `curl` abra una consola.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub size: u64,
    url: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum State {
    Idle,
    Checking,
    Downloading,
    /// El `.exe` nuevo ya está en disco, a falta de reiniciar.
    Ready,
}

enum Event {
    Checked { result: Result<Option<Release>, String>, manual: bool },
    Downloaded(Result<(), String>),
}

pub struct Updater {
    pub state: State,
    /// Versión nueva que se está ofreciendo.
    pub release: Option<Release>,
    /// Resultado de la última búsqueda manual, o error de la descarga o la instalación.
    pub message: Option<String>,
    tx: Sender<Event>,
    rx: Receiver<Event>,
}

impl Updater {
    pub fn new() -> Self {
        let (tx, rx) = channel();
        Self { state: State::Idle, release: None, message: None, tx, rx }
    }

    /// Búsqueda al abrir la app: calla si falla o si no hay nada nuevo, y no ofrece la versión
    /// `skipped`. Las builds de desarrollo no preguntan.
    pub fn check_on_start(&mut self, skipped: Option<String>) {
        if !cfg!(debug_assertions) {
            self.check(skipped, false);
        }
    }

    /// Búsqueda pedida por el usuario: siempre deja un resultado visible.
    pub fn check_now(&mut self) {
        self.check(None, true);
    }

    fn check(&mut self, skipped: Option<String>, manual: bool) {
        if self.state != State::Idle {
            return;
        }
        self.state = State::Checking;
        self.message = None;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = curl(&["--max-time", "30", API])
                .and_then(|json| parse_release(&json))
                .map(|r| {
                    r.filter(|r| is_newer(&r.version, VERSION) && Some(&r.version) != skipped.as_ref())
                });
            // El .exe anterior, tras una actualización: a estas alturas ese proceso ya terminó.
            if let Ok(old) = sibling("exe.old") {
                let _ = std::fs::remove_file(old);
            }
            let _ = tx.send(Event::Checked { result, manual });
        });
    }

    pub fn download(&mut self) {
        let Some(release) = self.release.clone() else {
            return;
        };
        self.state = State::Downloading;
        self.message = None;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Event::Downloaded(download(&release)));
        });
    }

    /// Fracción (0..1) descargada.
    pub fn progress(&self) -> f32 {
        let total = self.release.as_ref().map_or(0, |r| r.size).max(1);
        let done = sibling("exe.new")
            .ok()
            .and_then(|p| std::fs::metadata(p).ok())
            .map_or(0, |m| m.len());
        (done as f32 / total as f32).min(1.0)
    }

    /// Recoge los resultados de los hilos; se llama en cada repintado.
    pub fn poll(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                Event::Checked { result, manual } => {
                    self.state = State::Idle;
                    match result {
                        Ok(Some(release)) => self.release = Some(release),
                        Ok(None) if manual => {
                            self.message = Some("Ya tienes la última versión".to_owned());
                        }
                        Err(e) if manual => {
                            self.message = Some(format!("No se pudo consultar: {e}"));
                        }
                        _ => {}
                    }
                }
                Event::Downloaded(Ok(())) => self.state = State::Ready,
                Event::Downloaded(Err(e)) => {
                    self.state = State::Idle;
                    self.message = Some(format!("No se pudo bajar: {e}"));
                }
            }
        }
    }
}

/// Pone el `.exe` descargado en lugar del actual y lo abre; quien llama debe salir enseguida.
/// Windows no deja borrar un `.exe` en uso, pero sí renombrarlo. Si algo falla, vuelve atrás.
pub fn install_and_launch() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let (new, old) = (sibling("exe.new")?, sibling("exe.old")?);
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&exe, &old).map_err(|e| e.to_string())?;
    let launched = std::fs::rename(&new, &exe).and_then(|()| Command::new(&exe).spawn());
    if let Err(e) = launched {
        let _ = std::fs::rename(&old, &exe); // reemplaza al nuevo si llegó a colocarse
        return Err(e.to_string());
    }
    Ok(())
}

/// Archivo junto al `.exe` actual, con otra extensión: en el mismo disco, para poder renombrar.
fn sibling(ext: &str) -> Result<PathBuf, String> {
    std::env::current_exe()
        .map(|p| p.with_extension(ext))
        .map_err(|e| e.to_string())
}

fn download(release: &Release) -> Result<(), String> {
    let path = sibling("exe.new")?;
    let _ = std::fs::remove_file(&path); // restos de una descarga anterior
    // Corta si se queda por debajo de 1 KB/s durante 30 s.
    curl(&[
        "--speed-limit", "1024", "--speed-time", "30",
        "-o", &path.to_string_lossy(),
        &release.url,
    ])?;
    let size = std::fs::metadata(&path).map_err(|e| e.to_string())?.len();
    if size != release.size {
        let _ = std::fs::remove_file(&path);
        return Err("la descarga quedó incompleta".to_owned());
    }
    Ok(())
}

/// Ejecuta el curl de Windows (por ruta completa, no el del PATH) y devuelve su salida.
fn curl(args: &[&str]) -> Result<Vec<u8>, String> {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
    let output = Command::new(PathBuf::from(root).join(r"System32\curl.exe"))
        .args(["-q", "-fsSL", "--proto", "=https", "--connect-timeout", "15", "-A", "screen-recorder"])
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

/// Interpreta la respuesta de GitHub. `None` si el release no trae un `.exe`.
fn parse_release(json: &[u8]) -> Result<Option<Release>, String> {
    let json: serde_json::Value = serde_json::from_slice(json).map_err(|e| e.to_string())?;
    let tag = json["tag_name"].as_str().ok_or("respuesta inesperada de GitHub")?;
    let asset = json["assets"]
        .as_array()
        .and_then(|a| a.iter().find(|a| a["name"].as_str().is_some_and(|n| n.ends_with(".exe"))));
    Ok(asset.and_then(|asset| {
        Some(Release {
            version: tag.trim_start_matches('v').to_owned(),
            notes: json["body"].as_str().unwrap_or("").replace("**", "").replace('`', "").trim().to_owned(),
            size: asset["size"].as_u64()?,
            url: asset["browser_download_url"].as_str()?.to_owned(),
        })
    }))
}

/// 0.1.10 > 0.1.9: compara número a número, no como texto.
fn is_newer(a: &str, b: &str) -> bool {
    let parts = |v: &str| {
        let mut n = v.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
        [(); 3].map(|()| n.next().unwrap_or(0))
    };
    parts(a) > parts(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compara_versiones_como_numeros() {
        assert!(is_newer("0.1.10", "0.1.9"));
        assert!(is_newer("1.0", "0.9.9"));
        assert!(!is_newer("0.3", "0.3.0"));
        assert!(!is_newer("0.2.9", "0.3.0"));
    }

    #[test]
    fn lee_el_release_de_github() {
        let json = br#"{"tag_name":"v0.4.0","body":"- **Nuevo** `x`\n","assets":[
            {"name":"notas.txt","size":1,"browser_download_url":"https://x/notas.txt"},
            {"name":"screen-recorder.exe","size":42,"browser_download_url":"https://x/a.exe"}]}"#;
        let r = parse_release(json).unwrap().unwrap();
        assert_eq!((r.version.as_str(), r.notes.as_str()), ("0.4.0", "- Nuevo x"));
        assert_eq!((r.url.as_str(), r.size), ("https://x/a.exe", 42));
        // Sin .exe no hay nada que ofrecer; un JSON que no es un release es un error.
        assert_eq!(parse_release(br#"{"tag_name":"v1","assets":[]}"#), Ok(None));
        assert!(parse_release(b"{}").is_err());
    }
}
