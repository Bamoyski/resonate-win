//! Embeds the Windows icon and version metadata into `Resonate.exe`.

fn main() {
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/resonate.ico");
        res.set("ProductName", "Resonate");
        res.set("FileDescription", "Resonate for Windows");
        res.set("OriginalFilename", "Resonate.exe");
        res.set(
            "LegalCopyright",
            "MIT License - Copyright (c) 2026 Abhijit Sipahimalani and contributors",
        );
        if let Err(e) = res.compile() {
            eprintln!("warning: could not embed the Windows icon resource: {e}");
        }
    }
}
