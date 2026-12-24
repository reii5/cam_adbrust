#![windows_subsystem = "windows"]

mod mf_decoder;

use mf_decoder::MfDecoder;
use std::env;
use std::ffi::CString;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tray_icon::menu::{
    accelerator::Accelerator, CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu,
};
use tray_icon::{Icon, TrayIconBuilder};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingA, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
    MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};
use windows_sys::Win32::System::Threading::{
    CreateEventA, CreateMutexA, GetCurrentThreadId, ReleaseMutex, SetEvent, WaitForSingleObject,
    INFINITE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MessageBoxW, PostThreadMessageW, TranslateMessage, MB_ICONERROR,
    MB_OK, MSG, WM_APP,
};

const PORT: u16 = 27183;
const DEFAULT_SERVER_VERSION: &str = "5.1";
const MAX_SHARED_IMAGE_SIZE: usize = 3840 * 2160 * 4 * 2;
const CREATE_NO_WINDOW: u32 = 0x08000000;

fn cmd(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut c = Command::new(program);
    c.creation_flags(CREATE_NO_WINDOW);
    c
}

#[repr(C)]
struct SharedMemHeader {
    max_size: u32,
    width: i32,
    height: i32,
    stride: i32,
    format: i32,       // 0 = FORMAT_UINT8 (RGBA32)
    resize_mode: i32,  // 0 = RESIZEMODE_DISABLED
    mirror_mode: i32,  // 0 = MIRRORMODE_DISABLED
    timeout: i32,
    _data: [u8; 1],
}

const DATA_OFFSET: usize = std::mem::offset_of!(SharedMemHeader, _data);
const MAP_SIZE: usize = std::mem::size_of::<SharedMemHeader>() + MAX_SHARED_IMAGE_SIZE;

static CHILDREN: Mutex<Option<Child>> = Mutex::new(None);
static THREAD_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static RUNNING: AtomicBool = AtomicBool::new(true);
static EXIT: AtomicBool = AtomicBool::new(false);
static CONFIG_GEN: AtomicU64 = AtomicU64::new(0);
static FRONT: AtomicBool = AtomicBool::new(false);
static RES_1080: AtomicBool = AtomicBool::new(false);
static FPS_60: AtomicBool = AtomicBool::new(false);
static ROTATE: AtomicU8 = AtomicU8::new(0);
static MIRROR: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
struct Config {
    front: bool,
    width: usize,
    height: usize,
    fps: u32,
    rotate: u8,
}

fn load_config() -> Config {
    let (width, height) = if RES_1080.load(Ordering::SeqCst) {
        (1920, 1080)
    } else {
        (1280, 720)
    };
    Config {
        front: FRONT.load(Ordering::SeqCst),
        width,
        height,
        fps: if FPS_60.load(Ordering::SeqCst) { 60 } else { 30 },
        rotate: ROTATE.load(Ordering::SeqCst),
    }
}

fn session_active(gen: u64) -> bool {
    !EXIT.load(Ordering::SeqCst)
        && RUNNING.load(Ordering::SeqCst)
        && CONFIG_GEN.load(Ordering::SeqCst) == gen
}

#[derive(Clone, Copy)]
struct SharedMem {
    header: usize,
    pixels: usize,
    h_mutex: HANDLE,
    h_want: HANDLE,
    h_sent: HANDLE,
}

impl SharedMem {
    unsafe fn publish(&self, frame: &[u8], out_w: usize, out_h: usize) -> Result<(), String> {
        let expected = out_w
            .checked_mul(out_h)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| format!("Overflow dimensi frame: {out_w}x{out_h}"))?;
        if frame.len() != expected {
            return Err(format!(
                "Ukuran buffer frame tidak cocok: {} byte (harus {} byte untuk {out_w}x{out_h})",
                frame.len(),
                expected
            ));
        }
        if expected > MAX_SHARED_IMAGE_SIZE {
            return Err(format!(
                "Frame melebihi MAX_SHARED_IMAGE_SIZE: {} > {}",
                expected, MAX_SHARED_IMAGE_SIZE
            ));
        }

        WaitForSingleObject(self.h_mutex, INFINITE);

        let header = self.header as *mut SharedMemHeader;
        let pixel_buf = self.pixels as *mut u8;
        (*header).max_size = MAX_SHARED_IMAGE_SIZE as u32;
        (*header).width = out_w as i32;
        (*header).height = out_h as i32;
        (*header).stride = out_w as i32;
        (*header).format = 0; // RGBA32
        (*header).resize_mode = 1; // 1 = RESIZEMODE_LINEAR (auto-resize mengikuti permintaan browser)
        (*header).mirror_mode = 0;
        (*header).timeout = 1000;

        ptr::copy_nonoverlapping(frame.as_ptr(), pixel_buf, expected);

        ReleaseMutex(self.h_mutex);
        SetEvent(self.h_sent);
        WaitForSingleObject(self.h_want, 0);
        Ok(())
    }
}

fn log(msg: impl AsRef<str>) {
    if let Some(dir) = exe_dir() {
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("cam_adb.log"))
        {
            let _ = writeln!(file, "{}", msg.as_ref());
        }
    }
}

fn show_error(msg: &str) {
    log(msg);
    let text: Vec<u16> = msg.encode_utf16().chain(std::iter::once(0)).collect();
    let title: Vec<u16> = "cam_adb".encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        MessageBoxW(0, text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

fn kill_children() {
    if let Ok(mut children) = CHILDREN.lock() {
        if let Some(child) = children.as_mut() {
            let _ = child.kill();
        }
    }
}

unsafe extern "system" fn ctrl_handler(_ctrl_type: u32) -> i32 {
    EXIT.store(true, Ordering::SeqCst);
    RUNNING.store(false, Ordering::SeqCst);
    kill_children();
    1
}

fn pkill_scrcpy(adb: &Path, device: &str) {
    let _ = cmd(adb)
        .args(["-s", device, "shell", "pkill -f '[s]crcpy'"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn stop_children(adb: &Path, device: &str) {
    let server = CHILDREN.lock().ok().and_then(|mut c| c.take());
    if let Some(mut server) = server {
        let _ = server.kill();
        let _ = server.wait();
    }
    let _ = cmd(adb)
        .args(["-s", device, "forward", "--remove", &format!("tcp:{PORT}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    pkill_scrcpy(adb, device);
}

fn sleep_session(gen: u64, duration: Duration) {
    let deadline = Instant::now() + duration;
    while session_active(gen) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(100)));
    }
}

fn wait_reconnect(gen: u64, attempt: &mut u32, wait_secs: u64) {
    *attempt += 1;
    log(format!(
        "Reconnect dalam {wait_secs} detik (percobaan ke-{})...",
        *attempt
    ));
    sleep_session(gen, Duration::from_secs(wait_secs));
}

fn exe_dir() -> Option<PathBuf> {
    env::current_exe().ok()?.parent().map(Path::to_path_buf)
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let out = cmd("where").arg(name).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let path = PathBuf::from(text.lines().next()?.trim());
    if path.is_file() { Some(path) } else { None }
}

fn find_tool(name: &str) -> Option<PathBuf> {
    if let Some(dir) = exe_dir() {
        let path = dir.join(name);
        if path.is_file() {
            return Some(path);
        }
    }
    find_in_path(name)
}

fn find_scrcpy_server() -> Option<PathBuf> {
    if let Some(dir) = exe_dir() {
        let path = dir.join("scrcpy-server");
        if path.is_file() {
            return Some(path);
        }
    }
    let scrcpy = find_in_path("scrcpy.exe")?;
    let server = scrcpy.parent()?.join("scrcpy-server");
    if server.is_file() { Some(server) } else { None }
}

fn detect_scrcpy_version(server_path: &Path) -> String {
    if let Some(exe) = server_path
        .parent()
        .map(|dir| dir.join("scrcpy.exe"))
        .filter(|path| path.is_file())
    {
        if let Ok(out) = cmd(exe).arg("--version").output() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(version) = text
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
            {
                return version.to_string();
            }
        }
    }
    DEFAULT_SERVER_VERSION.to_string()
}

fn detect_device(adb: &Path) -> Option<String> {
    let out = cmd(adb).args(["devices"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines().skip(1) {
        let mut cols = line.split_whitespace();
        if let (Some(serial), Some("device")) = (cols.next(), cols.next()) {
            return Some(serial.to_string());
        }
    }
    None
}

fn connect_ready(gen: u64, port: u16, timeout: Duration) -> Option<(TcpStream, Vec<u8>)> {
    let deadline = Instant::now() + timeout;
    let mut last_err = String::from("timeout");
    while Instant::now() < deadline {
        if !session_active(gen) {
            return None;
        }
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(mut stream) => {
                let _ = stream.set_nodelay(true);
                let remaining = deadline.saturating_duration_since(Instant::now());
                let _ = stream.set_read_timeout(Some(remaining.max(Duration::from_millis(1))));
                let mut initial = vec![0u8; 64 * 1024];
                match stream.read(&mut initial) {
                    Ok(0) => last_err = String::from("koneksi ditutup sebelum data H.264 diterima"),
                    Ok(n) => {
                        initial.truncate(n);
                        let _ = stream.set_read_timeout(None);
                        return Some((stream, initial));
                    }
                    Err(e) if e.kind() == ErrorKind::TimedOut || e.kind() == ErrorKind::WouldBlock => {
                        last_err = String::from("timeout menunggu data H.264");
                    }
                    Err(e) => last_err = format!("gagal membaca data H.264: {e}"),
                }
            }
            Err(e) => last_err = format!("koneksi TCP gagal: {e}"),
        }
        thread::sleep(Duration::from_millis(250));
    }
    log(format!(
        "Gagal menerima stream kamera dari scrcpy-server (port {port}): {last_err}"
    ));
    None
}

fn drain_tcp_and_flush(
    tcp_stream: &mut TcpStream,
    decoder: &mut MfDecoder,
    chunk: &mut [u8],
    mut last_n: usize,
) -> Result<bool, String> {
    const READ_TIMEOUT: Duration = Duration::from_millis(50);
    const COALESCE_TIMEOUT: Duration = Duration::from_millis(3);
    let mut eof = false;

    // Kuras seluruh byte yang sudah tersedia di socket tanpa blocking.
    if tcp_stream.set_nonblocking(true).is_ok() {
        for _ in 0..32 {
            match tcp_stream.read(chunk) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(m) => {
                    last_n = m;
                    decoder.feed(&chunk[..m])?;
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
                Err(e) => {
                    let _ = tcp_stream.set_nonblocking(false);
                    let _ = tcp_stream.set_read_timeout(Some(READ_TIMEOUT));
                    return Err(format!("Gagal membaca stream H.264: {e}"));
                }
            }
        }
        let _ = tcp_stream.set_nonblocking(false);
        let _ = tcp_stream.set_read_timeout(Some(READ_TIMEOUT));
    }

    // Jika trailing slice adalah IDR atau ukuran bacaan tepat di batas chunk besar,
    // tunggu singkat agar fragmen lanjutan dari USB/ADB terkumpul sebelum flush AU.
    if !eof
        && (decoder.has_trailing_idr()
            || (last_n >= 16 * 1024 && last_n % 4096 == 0 && decoder.has_trailing_vcl()))
    {
        let _ = tcp_stream.set_read_timeout(Some(COALESCE_TIMEOUT));
        for _ in 0..16 {
            match tcp_stream.read(chunk) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(m) => {
                    decoder.feed(&chunk[..m])?;
                    if m < 4096 && !decoder.has_trailing_idr() {
                        break;
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
                Err(e) => {
                    let _ = tcp_stream.set_read_timeout(Some(READ_TIMEOUT));
                    return Err(format!("Gagal membaca stream H.264: {e}"));
                }
            }
        }
        let _ = tcp_stream.set_read_timeout(Some(READ_TIMEOUT));
    }

    if !eof {
        decoder.flush_current_au();
    }
    Ok(eof)
}

fn run_worker(
    adb: PathBuf,
    scrcpy_server: PathBuf,
    scrcpy_ver: String,
    sm: SharedMem,
) {
    while !EXIT.load(Ordering::SeqCst) {
        if !RUNNING.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(100));
            continue;
        }

        let gen = CONFIG_GEN.load(Ordering::SeqCst);
        let cfg = load_config();
        let mut attempt: u32 = 0;
        log(format!(
            "Mulai stream: kamera={}, {}x{}, {} fps, rotasi={}°.",
            if cfg.front { "depan" } else { "belakang" },
            cfg.width,
            cfg.height,
            cfg.fps,
            u16::from(cfg.rotate) * 90
        ));

        while session_active(gen) {
            let device = match detect_device(&adb) {
                Some(serial) => serial,
                None => {
                    attempt += 1;
                    log(format!(
                        "Tidak ada perangkat ADB berstatus 'device' (percobaan ke-{attempt}). \
                        Aktifkan USB Debugging dan hubungkan HP. Reconnect dalam 3 detik..."
                    ));
                    sleep_session(gen, Duration::from_secs(3));
                    continue;
                }
            };
            log(format!("Perangkat ADB terdeteksi: {device}"));

            pkill_scrcpy(&adb, &device);

            // 1. Push scrcpy-server ke HP & setup ADB forward
            let push_ok = cmd(&adb)
                .args([
                    "-s",
                    device.as_str(),
                    "push",
                    &scrcpy_server.to_string_lossy(),
                    "/data/local/tmp/scrcpy-server.jar",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);

            if !push_ok {
                log("Gagal push scrcpy-server ke HP.");
                stop_children(&adb, &device);
                wait_reconnect(gen, &mut attempt, 2);
                continue;
            }

            if !session_active(gen) {
                stop_children(&adb, &device);
                break;
            }

            let _ = cmd(&adb)
                .args([
                    "-s",
                    device.as_str(),
                    "forward",
                    &format!("tcp:{PORT}"),
                    "localabstract:scrcpy",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();

            // 2. Jalankan scrcpy-server langsung di HP (tanpa jendela di PC, raw H.264 stream)
            let requested_max_size = cfg.width.max(cfg.height);
            let server_cmd = format!(
                "CLASSPATH=/data/local/tmp/scrcpy-server.jar app_process / com.genymobile.scrcpy.Server {} \
                video_source=camera camera_facing={} max_size={} max_fps={} \
                video_bit_rate=4000000 audio=false control=false raw_stream=true tunnel_forward=true send_dummy_byte=false",
                scrcpy_ver,
                if cfg.front { "front" } else { "back" },
                requested_max_size,
                cfg.fps
            );

            let server = match cmd(&adb)
                .args(["-s", device.as_str(), "shell", &server_cmd])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => child,
                Err(e) => {
                    log(format!("Gagal menjalankan scrcpy-server di HP: {e}"));
                    stop_children(&adb, &device);
                    wait_reconnect(gen, &mut attempt, 2);
                    continue;
                }
            };
            *CHILDREN.lock().unwrap() = Some(server);

            log(format!(
                "Menghubungkan ke stream kamera HP (kamera: {})...",
                if cfg.front { "depan" } else { "belakang" }
            ));
            let (mut tcp_stream, initial_bytes) = match connect_ready(gen, PORT, Duration::from_secs(30)) {
                Some(v) => v,
                None => {
                    stop_children(&adb, &device);
                    wait_reconnect(gen, &mut attempt, 2);
                    continue;
                }
            };

            // 3. Decode raw H.264 native dengan Windows Media Foundation
            let mut decoder = match MfDecoder::new() {
                Ok(decoder) => decoder,
                Err(e) => {
                    log(format!("Gagal inisialisasi decoder WMF: {e}"));
                    stop_children(&adb, &device);
                    wait_reconnect(gen, &mut attempt, 2);
                    continue;
                }
            };
            decoder.set_fps(cfg.fps);
            let _ = tcp_stream.set_nodelay(true);
            let _ = tcp_stream.set_read_timeout(Some(Duration::from_millis(50)));
            let mut frame_count: u64 = 0;
            let mut last_logged_dims: Option<(usize, usize, usize, usize)> = None;
            let mut stream_error: Option<String> = None;
            let mut chunk = vec![0u8; 128 * 1024];

            log(format!(
                "Streaming aktif (WMF Native Decoder, {})! Cek WhatsApp Web ('Unity Video Capture').",
                decoder.low_latency_status()
            ));
            let initial_len = initial_bytes.len();
            if let Err(e) = decoder.feed(&initial_bytes) {
                stream_error = Some(e);
            } else if let Err(e) =
                drain_tcp_and_flush(&mut tcp_stream, &mut decoder, &mut chunk, initial_len)
            {
                log(e);
                stop_children(&adb, &device);
                wait_reconnect(gen, &mut attempt, 2);
                continue;
            }

            while stream_error.is_none() && session_active(gen) {
                let mirror = MIRROR.load(Ordering::Relaxed);
                match decoder.decode_latest(cfg.rotate, mirror) {
                    Ok(Some(frame)) => {
                        if !session_active(gen) {
                            break;
                        }
                        if frame_count == 0 {
                            attempt = 0;
                        }
                        let dims = (
                            frame.src_width,
                            frame.src_height,
                            frame.out_width,
                            frame.out_height,
                        );
                        if last_logged_dims != Some(dims) {
                            log(format!(
                                "[DIM] scrcpy diminta max_size={} (menu {}x{}, rotasi={}°) | frame decoder aktual={}x{} | SharedMem header={}x{} (bytes={})",
                                requested_max_size,
                                cfg.width,
                                cfg.height,
                                u16::from(cfg.rotate) * 90,
                                frame.src_width,
                                frame.src_height,
                                frame.out_width,
                                frame.out_height,
                                frame.data.len()
                            ));
                            last_logged_dims = Some(dims);
                        }
                        if let Err(e) =
                            unsafe { sm.publish(frame.data, frame.out_width, frame.out_height) }
                        {
                            stream_error = Some(e);
                            break;
                        }
                        frame_count += 1;
                        if frame_count == 1 {
                            log("Frame pertama berhasil dikirim ke Unity Video Capture!");
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        stream_error = Some(e);
                        break;
                    }
                }
                if !session_active(gen) {
                    break;
                }
                match tcp_stream.read(&mut chunk) {
                    Ok(0) => {
                        log("Stream H.264 terputus (EOF).");
                        break;
                    }
                    Ok(n) => {
                        if let Err(e) = decoder.feed(&chunk[..n]) {
                            stream_error = Some(e);
                            continue;
                        }
                        match drain_tcp_and_flush(&mut tcp_stream, &mut decoder, &mut chunk, n) {
                            Ok(true) => {
                                log("Stream H.264 terputus (EOF).");
                                break;
                            }
                            Ok(false) => {}
                            Err(e) => {
                                log(e);
                                break;
                            }
                        }
                    }
                    Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                        decoder.flush_current_au();
                    }
                    Err(e) => {
                        log(format!("Gagal membaca stream H.264: {e}"));
                        break;
                    }
                }
            }
            if let Some(e) = stream_error {
                log(format!("Decoder WMF error: {e}"));
            }

            stop_children(&adb, &device);

            if session_active(gen) {
                log("Stream berhenti.");
                wait_reconnect(gen, &mut attempt, 2);
            }
        }
    }

    log("Worker stream berhenti.");
}

fn load_tray_icon() -> Icon {
    match Icon::from_resource(1, None) {
        Ok(icon) => icon,
        Err(e) => {
            log(format!("Gagal memuat icon resource executable (ID 1): {e}; memakai fallback."));
            make_fallback_icon()
        }
    }
}

fn make_fallback_icon() -> Icon {
    const SIZE: usize = 32;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let r = (dx * dx + dy * dy).sqrt();
            let i = (y * SIZE + x) * 4;
            if r <= 14.0 {
                rgba[i] = 40;
                rgba[i + 1] = 180;
                rgba[i + 2] = 120;
                rgba[i + 3] = 255;
                if r <= 6.0 {
                    rgba[i] = 20;
                    rgba[i + 1] = 40;
                    rgba[i + 2] = 35;
                }
            }
        }
    }
    Icon::from_rgba(rgba, SIZE as u32, SIZE as u32).expect("ikon tray valid")
}

fn apply_config_change() {
    CONFIG_GEN.fetch_add(1, Ordering::SeqCst);
    if RUNNING.load(Ordering::SeqCst) {
        kill_children();
    }
}

fn handle_menu_event(id: &str) {
    match id {
        "toggle" => {
            let running = !RUNNING.load(Ordering::SeqCst);
            RUNNING.store(running, Ordering::SeqCst);
            if !running {
                kill_children();
            }
            log(if running { "Stream dimulai." } else { "Stream dihentikan." });
        }
        "cam_back" => {
            if FRONT.swap(false, Ordering::SeqCst) {
                apply_config_change();
            }
        }
        "cam_front" => {
            if !FRONT.swap(true, Ordering::SeqCst) {
                apply_config_change();
            }
        }
        "res_720" => {
            if RES_1080.swap(false, Ordering::SeqCst) {
                apply_config_change();
            }
        }
        "res_1080" => {
            if !RES_1080.swap(true, Ordering::SeqCst) {
                apply_config_change();
            }
        }
        "fps_30" => {
            if FPS_60.swap(false, Ordering::SeqCst) {
                apply_config_change();
            }
        }
        "fps_60" => {
            if !FPS_60.swap(true, Ordering::SeqCst) {
                apply_config_change();
            }
        }
        "rot_0" => {
            if ROTATE.swap(0, Ordering::SeqCst) != 0 {
                apply_config_change();
            }
        }
        "rot_90" => {
            if ROTATE.swap(1, Ordering::SeqCst) != 1 {
                apply_config_change();
            }
        }
        "rot_180" => {
            if ROTATE.swap(2, Ordering::SeqCst) != 2 {
                apply_config_change();
            }
        }
        "rot_270" => {
            if ROTATE.swap(3, Ordering::SeqCst) != 3 {
                apply_config_change();
            }
        }
        "mirror" => {
            let mirror = !MIRROR.load(Ordering::SeqCst);
            MIRROR.store(mirror, Ordering::SeqCst);
            log(if mirror {
                "Mirror (Flip Horizontal) aktif."
            } else {
                "Mirror (Flip Horizontal) nonaktif."
            });
        }
        "quit" => {
            EXIT.store(true, Ordering::SeqCst);
            RUNNING.store(false, Ordering::SeqCst);
            kill_children();
            log("Keluar dipilih.");
        }
        _ => {}
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() > 1 && args[1] == "front" {
        FRONT.store(true, Ordering::SeqCst);
    }

    unsafe {
        SetConsoleCtrlHandler(Some(ctrl_handler), 1);
    }

    if let Some(dir) = exe_dir() {
        let _ = std::fs::write(dir.join("cam_adb.log"), "");
    }

    let adb = match find_tool("adb.exe") {
        Some(path) => path,
        None => {
            show_error("adb.exe tidak ditemukan di folder aplikasi maupun PATH.");
            return;
        }
    };
    let scrcpy_server = match find_scrcpy_server() {
        Some(path) => path,
        None => {
            show_error("scrcpy-server tidak ditemukan di folder aplikasi maupun instalasi scrcpy.");
            return;
        }
    };
    let scrcpy_ver = detect_scrcpy_version(&scrcpy_server);

    let mutex_name = CString::new("UnityCapture_Mutx").unwrap();
    let event_want_name = CString::new("UnityCapture_Want").unwrap();
    let event_sent_name = CString::new("UnityCapture_Sent").unwrap();
    let mem_name = CString::new("UnityCapture_Data").unwrap();

    let (h_mutex, h_want, h_sent, h_map, view, sm) = unsafe {
        let h_mutex: HANDLE = CreateMutexA(ptr::null(), 0, mutex_name.as_ptr() as *const u8);
        let h_want: HANDLE = CreateEventA(ptr::null(), 0, 0, event_want_name.as_ptr() as *const u8);
        let h_sent: HANDLE = CreateEventA(ptr::null(), 0, 0, event_sent_name.as_ptr() as *const u8);
        let h_map: HANDLE = CreateFileMappingA(
            INVALID_HANDLE_VALUE,
            ptr::null(),
            PAGE_READWRITE,
            (MAP_SIZE >> 32) as u32,
            MAP_SIZE as u32,
            mem_name.as_ptr() as *const u8,
        );

        if h_mutex == 0 || h_want == 0 || h_sent == 0 || h_map == 0 {
            show_error("Gagal membuat objek Shared Memory UnityCapture.");
            if h_mutex != 0 { CloseHandle(h_mutex); }
            if h_want != 0 { CloseHandle(h_want); }
            if h_sent != 0 { CloseHandle(h_sent); }
            if h_map != 0 { CloseHandle(h_map); }
            return;
        }

        let view: MEMORY_MAPPED_VIEW_ADDRESS =
            MapViewOfFile(h_map, FILE_MAP_ALL_ACCESS, 0, 0, MAP_SIZE);
        if view.Value.is_null() {
            show_error("Gagal memetakan Shared Memory.");
            CloseHandle(h_map);
            CloseHandle(h_want);
            CloseHandle(h_sent);
            CloseHandle(h_mutex);
            return;
        }

        let base_ptr = view.Value as *mut u8;
        let header = base_ptr as *mut SharedMemHeader;
        let pixel_buf = base_ptr.add(DATA_OFFSET);
        let sm = SharedMem {
            header: header as usize,
            pixels: pixel_buf as usize,
            h_mutex,
            h_want,
            h_sent,
        };
        (h_mutex, h_want, h_sent, h_map, view, sm)
    };

    let no_accel = None::<Accelerator>;
    let toggle_item = MenuItem::with_id(
        "toggle",
        if RUNNING.load(Ordering::SeqCst) { "Stop" } else { "Start" },
        true,
        no_accel,
    );
    let back_item = CheckMenuItem::with_id(
        "cam_back",
        "Belakang",
        true,
        !FRONT.load(Ordering::SeqCst),
        no_accel,
    );
    let front_item = CheckMenuItem::with_id(
        "cam_front",
        "Depan",
        true,
        FRONT.load(Ordering::SeqCst),
        no_accel,
    );
    let cam_menu = Submenu::with_items("Kamera", true, &[&back_item, &front_item]).unwrap();

    let res720_item = CheckMenuItem::with_id(
        "res_720",
        "720p",
        true,
        !RES_1080.load(Ordering::SeqCst),
        no_accel,
    );
    let res1080_item = CheckMenuItem::with_id(
        "res_1080",
        "1080p",
        true,
        RES_1080.load(Ordering::SeqCst),
        no_accel,
    );
    let res_menu = Submenu::with_items("Resolusi", true, &[&res720_item, &res1080_item]).unwrap();

    let fps30_item = CheckMenuItem::with_id(
        "fps_30",
        "30 FPS",
        true,
        !FPS_60.load(Ordering::SeqCst),
        no_accel,
    );
    let fps60_item = CheckMenuItem::with_id(
        "fps_60",
        "60 FPS",
        true,
        FPS_60.load(Ordering::SeqCst),
        no_accel,
    );
    let fps_menu = Submenu::with_items("FPS", true, &[&fps30_item, &fps60_item]).unwrap();

    let rot = ROTATE.load(Ordering::SeqCst);
    let rot0_item = CheckMenuItem::with_id("rot_0", "0°", true, rot == 0, no_accel);
    let rot90_item = CheckMenuItem::with_id("rot_90", "90°", true, rot == 1, no_accel);
    let rot180_item = CheckMenuItem::with_id("rot_180", "180°", true, rot == 2, no_accel);
    let rot270_item = CheckMenuItem::with_id("rot_270", "270°", true, rot == 3, no_accel);
    let rot_menu = Submenu::with_items(
        "Rotate",
        true,
        &[&rot0_item, &rot90_item, &rot180_item, &rot270_item],
    )
    .unwrap();

    let mirror_item = CheckMenuItem::with_id(
        "mirror",
        "Mirror (Flip Horizontal)",
        true,
        MIRROR.load(Ordering::SeqCst),
        no_accel,
    );

    let sep1 = PredefinedMenuItem::separator();
    let sep2 = PredefinedMenuItem::separator();
    let quit_item = MenuItem::with_id("quit", "Keluar", true, no_accel);

    let menu = Menu::new();
    menu.append_items(&[
        &toggle_item,
        &sep1,
        &cam_menu,
        &res_menu,
        &fps_menu,
        &rot_menu,
        &mirror_item,
        &sep2,
        &quit_item,
    ])
    .unwrap();

    let tray = match TrayIconBuilder::new()
        .with_tooltip("cam_adb - Unity Video Capture")
        .with_icon(load_tray_icon())
        .with_menu(Box::new(menu))
        .build()
    {
        Ok(tray) => tray,
        Err(e) => {
            show_error(&format!("Gagal membuat ikon System Tray: {e}"));
            unsafe {
                UnmapViewOfFile(view);
                CloseHandle(h_map);
                CloseHandle(h_want);
                CloseHandle(h_sent);
                CloseHandle(h_mutex);
            }
            return;
        }
    };

    THREAD_ID.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
    MenuEvent::set_event_handler(Some(Arc::new(|event: MenuEvent| {
        handle_menu_event(&event.id().0);
        unsafe {
            PostThreadMessageW(THREAD_ID.load(Ordering::SeqCst), WM_APP, 0, 0);
        }
    })));

    let worker = thread::spawn(move || run_worker(adb, scrcpy_server, scrcpy_ver, sm));

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        let ret = unsafe { GetMessageW(&mut msg, 0, 0, 0) };
        if ret <= 0 {
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let running = RUNNING.load(Ordering::SeqCst);
        toggle_item.set_text(if running { "Stop" } else { "Start" });
        let front = FRONT.load(Ordering::SeqCst);
        back_item.set_checked(!front);
        front_item.set_checked(front);
        let hd = RES_1080.load(Ordering::SeqCst);
        res720_item.set_checked(!hd);
        res1080_item.set_checked(hd);
        let f60 = FPS_60.load(Ordering::SeqCst);
        fps30_item.set_checked(!f60);
        fps60_item.set_checked(f60);
        let rot = ROTATE.load(Ordering::SeqCst);
        rot0_item.set_checked(rot == 0);
        rot90_item.set_checked(rot == 1);
        rot180_item.set_checked(rot == 2);
        rot270_item.set_checked(rot == 3);
        mirror_item.set_checked(MIRROR.load(Ordering::SeqCst));

        if EXIT.load(Ordering::SeqCst) {
            break;
        }
    }

    drop(tray);
    let _ = worker.join();

    unsafe {
        UnmapViewOfFile(view);
        CloseHandle(h_map);
        CloseHandle(h_want);
        CloseHandle(h_sent);
        CloseHandle(h_mutex);
    }
}
