//! Gives the program its icon, its manifest and what Explorer says about it.
fn main() {
    println!("cargo:rerun-if-changed=res");
    let mut r = winresource::WindowsResource::new();
    r.set_icon("res/smooth.ico")
        .set_manifest_file("res/smooth.manifest")
        .set("ProductName", "SuperBar")
        .set("FileDescription", "SuperBar — Glass Shell & BatteryHub for Windows 10/11")
        .set("CompanyName", "sonsamset26")
        .set("OriginalFilename", "superbar.exe")
        .set("InternalName", "superbar")
        .set("LegalCopyright", "sonsamset26 & Smooth/BatteryHub contributors, GPL-3.0");
    if let Err(e) = r.compile() {
        // The program works without it, for those who build without the resource compiler.
        println!("cargo:warning=no icon: {e}");
    }
}
