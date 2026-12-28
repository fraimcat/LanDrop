//! Значок и название программы для Проводника Windows.

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    #[cfg(windows)]
    winresource::WindowsResource::new()
        .set_icon("assets/icon.ico")
        .set("ProductName", "LanDrop")
        .set("FileDescription", "LanDrop")
        .compile()
        .expect("не удалось встроить значок");
}
