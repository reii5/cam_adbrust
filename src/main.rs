use std::env;
use std::ffi::CString;
use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingA, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
    MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};
use windows_sys::Win32::System::Threading::{
    CreateEventA, CreateMutexA, ReleaseMutex, SetEvent, WaitForSingleObject, INFINITE,
};

const PORT: u16 = 27183;
const DEFAULT_SERVER_VERSION: &str = "5.1";
const WIDTH: usize = 1280;
const HEIGHT: usize = 720;
const FRAME_BYTES: usize = WIDTH * 4 * HEIGHT;
const MAX_SHARED_IMAGE_SIZE: usize = 3840 * 2160 * 4 * 2;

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

static CHILDREN: Mutex<(Option<Child>, Option<Child>)> = Mutex::new((None, None));
static STOP: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn ctrl_handler(_ctrl_type: u32) -> i32 {
    STOP.store(true, Ordering::SeqCst);
    if let Ok(mut children) = CHILDREN.lock() {
        if let Some(child) = children.0.as_mut() {
            let _ = child.kill();
        }
        if let Some(child) = children.1.as_mut() {
            let _ = child.kill();
        }
    }
    1
}

fn pkill_scrcpy(adb: &Path, device: &str) {
    let _ = Command::new(adb)
        .args(["-s", device, "shell", "pkill -f '[s]crcpy'"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn stop_children(adb: &Path, device: &str) {
    let children = CHILDREN
        .lock()
        .map(|mut c| (c.0.take(), c.1.take()))
        .unwrap_or((None, None));
    if let Some(mut ffmpeg) = children.1 {
        let _ = ffmpeg.kill();
        let _ = ffmpeg.wait();
    }
    if let Some(mut server) = children.0 {
        let _ = server.kill();
        let _ = server.wait();
    }
    let _ = Command::new(adb)
        .args(["-s", device, "forward", "--remove", &format!("tcp:{PORT}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    pkill_scrcpy(adb, device);
}

fn sleep_interruptible(duration: Duration) {
    let deadline = Instant::now() + duration;
    while !STOP.load(Ordering::SeqCst) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(100)));
    }
}

fn wait_reconnect(attempt: &mut u32, wait_secs: u64) {
    *attempt += 1;
    eprintln!(
        "Reconnect dalam {wait_secs} detik (percobaan ke-{})...",
        *attempt
    );
    sleep_interruptible(Duration::from_secs(wait_secs));
}

fn exe_dir() -> Option<PathBuf> {
    env::current_exe().ok()?.parent().map(Path::to_path_buf)
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let out = Command::new("where").arg(name).output().ok()?;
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
        if let Ok(out) = Command::new(exe).arg("--version").output() {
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
    let out = Command::new(adb).args(["devices"]).output().ok()?;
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

fn connect_ready(port: u16, timeout: Duration) -> Option<(TcpStream, Vec<u8>)> {
    let deadline = Instant::now() + timeout;
    let mut last_err = String::from("timeout");
    while Instant::now() < deadline {
        if STOP.load(Ordering::SeqCst) {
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
    eprintln!("Gagal menerima stream kamera dari scrcpy-server (port {port}): {last_err}");
    None
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let facing = if args.len() > 1 { &args[1] } else { "back" };

    let adb = match find_tool("adb.exe") {
        Some(path) => path,
        None => {
            eprintln!("adb.exe tidak ditemukan di folder aplikasi maupun PATH.");
            return;
        }
    };
    let ffmpeg_path = match find_tool("ffmpeg.exe") {
        Some(path) => path,
        None => {
            eprintln!("ffmpeg.exe tidak ditemukan di folder aplikasi maupun PATH.");
            return;
        }
    };
    let scrcpy_server = match find_scrcpy_server() {
        Some(path) => path,
        None => {
            eprintln!("scrcpy-server tidak ditemukan di folder aplikasi maupun instalasi scrcpy.");
            return;
        }
    };
    let scrcpy_ver = detect_scrcpy_version(&scrcpy_server);

    unsafe {
        SetConsoleCtrlHandler(Some(ctrl_handler), 1);
    }

    let mutex_name = CString::new("UnityCapture_Mutx").unwrap();
    let event_want_name = CString::new("UnityCapture_Want").unwrap();
    let event_sent_name = CString::new("UnityCapture_Sent").unwrap();
    let mem_name = CString::new("UnityCapture_Data").unwrap();

    unsafe {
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
            eprintln!("Gagal membuat objek Shared Memory UnityCapture.");
            if h_mutex != 0 { CloseHandle(h_mutex); }
            if h_want != 0 { CloseHandle(h_want); }
            if h_sent != 0 { CloseHandle(h_sent); }
            if h_map != 0 { CloseHandle(h_map); }
            return;
        }

        let view: MEMORY_MAPPED_VIEW_ADDRESS =
            MapViewOfFile(h_map, FILE_MAP_ALL_ACCESS, 0, 0, MAP_SIZE);
        if view.Value.is_null() {
            eprintln!("Gagal memetakan Shared Memory.");
            CloseHandle(h_map);
            CloseHandle(h_want);
            CloseHandle(h_sent);
            CloseHandle(h_mutex);
            return;
        }

        let base_ptr = view.Value as *mut u8;
        let header = base_ptr as *mut SharedMemHeader;
        let pixel_buf = base_ptr.add(DATA_OFFSET);

        println!(
            "Mode Headless Direct TCP | scrcpy {} | UnityCapture ({}x{}).",
            scrcpy_ver, WIDTH, HEIGHT
        );

        let mut attempt: u32 = 0;
        let mut active_device: Option<String> = None;
        let mut frame = vec![0u8; FRAME_BYTES];

        while !STOP.load(Ordering::SeqCst) {
            let device = match detect_device(&adb) {
                Some(serial) => serial,
                None => {
                    attempt += 1;
                    eprintln!(
                        "Tidak ada perangkat ADB berstatus 'device' (percobaan ke-{attempt}). \
                        Aktifkan USB Debugging dan hubungkan HP."
                    );
                    eprintln!("Reconnect dalam 3 detik...");
                    sleep_interruptible(Duration::from_secs(3));
                    continue;
                }
            };
            println!("Perangkat ADB terdeteksi: {device}");
            active_device = Some(device.clone());

            pkill_scrcpy(&adb, &device);

            // 1. Push scrcpy-server ke HP & setup ADB forward
            let push_ok = Command::new(&adb)
                .args([
                    "-s",
                    device.as_str(),
                    "push",
                    &scrcpy_server.to_string_lossy(),
                    "/data/local/tmp/scrcpy-server.jar",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);

            if !push_ok {
                eprintln!("Gagal push scrcpy-server ke HP.");
                stop_children(&adb, &device);
                wait_reconnect(&mut attempt, 2);
                continue;
            }

            let _ = Command::new(&adb)
                .args([
                    "-s",
                    device.as_str(),
                    "forward",
                    &format!("tcp:{PORT}"),
                    "localabstract:scrcpy",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .status();

            // 2. Jalankan scrcpy-server langsung di HP (tanpa jendela di PC, raw H.264 stream)
            let server_cmd = format!(
                "CLASSPATH=/data/local/tmp/scrcpy-server.jar app_process / com.genymobile.scrcpy.Server {} \
                video_source=camera camera_facing={} max_size={} max_fps=30 \
                video_bit_rate=4000000 audio=false control=false raw_stream=true tunnel_forward=true send_dummy_byte=false",
                scrcpy_ver, facing, WIDTH
            );

            let server = match Command::new(&adb)
                .args(["-s", device.as_str(), "shell", &server_cmd])
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .spawn()
            {
                Ok(child) => child,
                Err(e) => {
                    eprintln!("Gagal menjalankan scrcpy-server di HP: {e}");
                    stop_children(&adb, &device);
                    wait_reconnect(&mut attempt, 2);
                    continue;
                }
            };
            CHILDREN.lock().unwrap().0 = Some(server);

            println!("Menghubungkan ke stream kamera HP (kamera: {})...", facing);
            let (mut tcp_stream, initial_bytes) = match connect_ready(PORT, Duration::from_secs(30)) {
                Some(v) => v,
                None => {
                    stop_children(&adb, &device);
                    wait_reconnect(&mut attempt, 2);
                    continue;
                }
            };

            // 3. Jalankan FFmpeg untuk decode raw H.264 dari stdin ke rawvideo RGBA
            let vf = format!("scale={}:{},format=rgba,vflip", WIDTH, HEIGHT);
            let mut ffmpeg = match Command::new(&ffmpeg_path)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "warning",
                    "-nostats",
                    "-flags",
                    "low_delay",
                    "-analyzeduration",
                    "1000000",
                    "-probesize",
                    "1000000",
                    "-f",
                    "h264",
                    "-i",
                    "pipe:0",
                    "-vf",
                    &vf,
                    "-pix_fmt",
                    "rgba",
                    "-f",
                    "rawvideo",
                    "pipe:1",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
            {
                Ok(child) => child,
                Err(e) => {
                    eprintln!("Gagal menjalankan ffmpeg: {e}");
                    stop_children(&adb, &device);
                    wait_reconnect(&mut attempt, 2);
                    continue;
                }
            };

            let mut ffmpeg_in = ffmpeg.stdin.take().expect("Gagal membuka stdin FFmpeg");
            let mut ffmpeg_out = ffmpeg.stdout.take().expect("Gagal membuka stdout FFmpeg");
            CHILDREN.lock().unwrap().1 = Some(ffmpeg);

            // Thread terpisah: pompa raw H.264 dari TCP socket langsung ke stdin FFmpeg
            thread::spawn(move || {
                let initial_len = initial_bytes.len();
                if let Err(e) = ffmpeg_in.write_all(&initial_bytes) {
                    eprintln!("TCP -> FFmpeg gagal mengirim {} byte awal: {e}", initial_len);
                    return;
                }
                match io::copy(&mut tcp_stream, &mut ffmpeg_in) {
                    Ok(n) => eprintln!(
                        "TCP -> FFmpeg selesai, total byte terkirim: {}",
                        initial_len as u64 + n
                    ),
                    Err(e) => eprintln!("TCP -> FFmpeg error: {e}"),
                }
            });

            let mut frame_count: u64 = 0;
            let started = Instant::now();

            println!("Streaming aktif (Headless Direct TCP)! Cek WhatsApp Web ('Unity Video Capture').");
            println!("Tekan Ctrl+C di terminal ini untuk berhenti.");

            // 4. Kirim frame ke Shared Memory UnityCapture
            while !STOP.load(Ordering::SeqCst) {
                match ffmpeg_out.read_exact(&mut frame) {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
                        eprintln!("FFmpeg berhenti: stdout EOF (stream H.264 terputus).");
                        break;
                    }
                    Err(e) => {
                        eprintln!("FFmpeg berhenti: gagal membaca frame: {e}");
                        break;
                    }
                }
                if STOP.load(Ordering::SeqCst) {
                    break;
                }
                if frame_count == 0 {
                    attempt = 0;
                }

                WaitForSingleObject(h_mutex, INFINITE);

                (*header).max_size = MAX_SHARED_IMAGE_SIZE as u32;
                (*header).width = WIDTH as i32;
                (*header).height = HEIGHT as i32;
                (*header).stride = WIDTH as i32;
                (*header).format = 0; // RGBA32
                (*header).resize_mode = 1; // 1 = RESIZEMODE_LINEAR (auto-resize mengikuti permintaan browser)
                (*header).mirror_mode = 0;
                (*header).timeout = 1000;

                ptr::copy_nonoverlapping(frame.as_ptr(), pixel_buf, FRAME_BYTES);

                ReleaseMutex(h_mutex);
                SetEvent(h_sent);
                WaitForSingleObject(h_want, 0);

                frame_count += 1;
                if frame_count == 1 {
                    println!("Frame pertama berhasil dikirim ke Unity Video Capture!");
                } else if frame_count % 60 == 0 {
                    let secs = started.elapsed().as_secs_f64().max(0.001);
                    println!(
                        "Frame ke-{} terkirim ({:.1} fps).",
                        frame_count,
                        frame_count as f64 / secs
                    );
                }
            }

            if STOP.load(Ordering::SeqCst) {
                break;
            }

            eprintln!("Stream berhenti.");
            stop_children(&adb, &device);
            wait_reconnect(&mut attempt, 2);
        }

        if STOP.load(Ordering::SeqCst) {
            eprintln!("Dihentikan oleh Ctrl+C.");
        }

        if let Some(device) = active_device.as_deref() {
            stop_children(&adb, device);
        }

        UnmapViewOfFile(view);
        CloseHandle(h_map);
        CloseHandle(h_want);
        CloseHandle(h_sent);
        CloseHandle(h_mutex);
    }
}