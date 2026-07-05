//! Script de compilación: en Windows embebe el icono en el .exe como recurso, de modo que
//! el Explorador y la barra de tareas lo muestren. El icono de la ventana se fija aparte en
//! tiempo de ejecución (ver `main.rs`).

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");

    #[cfg(target_os = "windows")]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        if let Err(e) = res.compile() {
            // No abortamos la compilación si falta el toolkit de recursos (rc.exe/windres);
            // simplemente el .exe quedará sin icono embebido.
            println!("cargo:warning=No se pudo embeber el icono: {e}");
        }
    }
}
