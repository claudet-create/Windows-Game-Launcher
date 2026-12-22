// WGL's upscaling / frame generation helper (see wgl_lib::fg). No console window.
#![windows_subsystem = "windows"]

fn main() {
    std::process::exit(wgl_lib::fg::main());
}
