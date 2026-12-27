//! Puts the icon and the version into the exe, and the name that Windows shows for it.

fn main() {
    let icon = "assets/icon.ico";
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={icon}");
    winresource::WindowsResource::new()
        .set_icon(icon)
        .set("FileDescription", "Soundboard")
        .set("ProductName", "Soundboard")
        // Only into the app itself, not into the programs of the tests.
        .compile_for("Soundboard")
        .expect("the Windows SDK puts the icon into the exe");
}
