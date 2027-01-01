use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=ui");
    println!("cargo:rerun-if-changed=resources/ferris.ico");

    slint_build::compile("ui/app-window.slint")
        .expect("Slint UI compilation failed; inspect apps/desktop/ui/app-window.slint");

    #[cfg(windows)]
    {
        let icon = Path::new("resources/ferris.ico");
        if !icon.is_file() {
            panic!("Required Windows icon is missing: {}", icon.display());
        }

        let mut resources = winresource::WindowsResource::new();
        resources
            .set_icon(icon.to_str().expect("Icon path must be valid UTF-8"))
            .set("FileDescription", "Ferris Launcher")
            .set("ProductName", "Ferris Launcher")
            .set("OriginalFilename", "ferris-launcher.exe")
            .set("FileVersion", env!("CARGO_PKG_VERSION"))
            .set("ProductVersion", env!("CARGO_PKG_VERSION"));
        resources.compile().expect(
            "Windows resource compilation failed; verify that the Windows SDK is installed",
        );
    }
}
