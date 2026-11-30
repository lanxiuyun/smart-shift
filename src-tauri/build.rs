fn main() {
    let mut resource = winresource::WindowsResource::new();
    resource.set_icon("icons/icon.ico");
    resource.set("ProductName", "Smart Shift");
    resource.set("FileDescription", "Smart Shift IME auto-switcher");
    resource.set("InternalName", "smart-shift");
    resource.set("OriginalFilename", "smart-shift.exe");
    resource.set("FileVersion", "26.11.30");
    resource.set("ProductVersion", "26.11.30");

    if let Err(error) = resource.compile() {
        println!("cargo:warning=failed to embed Windows icon: {error}");
    }
}
