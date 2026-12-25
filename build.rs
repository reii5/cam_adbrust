fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winres::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("CompanyName", "reii5");
        res.set("FileDescription", "cam_adb Virtual Webcam");
        res.set("ProductName", "cam_adb");
        res.set("OriginalFilename", "cam_adb.exe");
        res.compile()
            .expect("gagal meng-embed assets/icon.ico ke executable Windows");
    }
}
