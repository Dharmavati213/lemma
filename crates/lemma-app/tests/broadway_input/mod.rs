//! Real key events for GTK tests (WP2.9a; the technique of `tests/gtk_keys.rs`, WP2.10).
//!
//! GTK cannot inject events, so a test starts a private `gtk4-broadwayd` (its own display and
//! loopback port, so no other test window can receive the keys), runs its own binary again as a
//! child on that display, and the child sends key events through the daemon's browser protocol
//! (a WebSocket on 127.0.0.1). They take GDK's real path: application accelerators, the capture
//! phase from the window down (Lemma's key layer, Vim's controller), the text view, its input
//! method and its commit. Nothing leaves the machine.

#![allow(dead_code)]

use glib::translate::IntoGlib;
use gtk::gdk;
use gtk::prelude::*;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Set (to the daemon's port) in the child process.
pub const CHILD_PORT_ENV: &str = "LEMMA_TEST_BROADWAY_PORT";

/// True in the child process (which then runs only the real-input tests).
pub fn is_child() -> bool {
    std::env::var_os(CHILD_PORT_ENV).is_some()
}

/// A private `gtk4-broadwayd`, stopped (and its socket removed) on drop.
struct Daemon {
    child: Child,
    display: u32,
    port: u16,
    socket: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Ok(pid) = i32::try_from(self.child.id()) {
            // SAFETY: kill(2) on our own child process, which has not been reaped yet.
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// Starts a daemon on a free display and loopback port; `None` when `gtk4-broadwayd` is not
/// installed.
fn start_daemon(salt: u32) -> Option<Daemon> {
    let runtime =
        std::env::var_os("XDG_RUNTIME_DIR").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
    let pid = std::process::id();
    for attempt in 0..8 {
        let display = 300 + (pid.wrapping_mul(13) + salt * 101 + attempt * 37) % 600;
        // broadwayd listens on `broadway<display + 1>.socket`.
        let socket = runtime.join(format!("broadway{}.socket", display + 1));
        if socket.exists() {
            continue;
        }
        let port = TcpListener::bind(("127.0.0.1", 0))
            .and_then(|l| l.local_addr())
            .expect("a free loopback port")
            .port();
        let spawned = Command::new("gtk4-broadwayd")
            .args([
                format!(":{display}"),
                "--address".into(),
                "127.0.0.1".into(),
                "--port".into(),
                port.to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let Ok(child) = spawned else {
            println!("    (gtk4-broadwayd is not installed: the real-input tests are skipped)");
            return None;
        };
        let mut daemon = Daemon {
            child,
            display,
            port,
            socket,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = daemon.child.try_wait() {
                break;
            }
            if daemon.socket.exists() && TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return Some(daemon);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    panic!("could not start a private gtk4-broadwayd");
}

/// Runs the test `child_test` of this binary as a child process on a private daemon and fails
/// when it fails (printing its output). The child selects it by name (the usual filter).
/// Retries once with a fresh daemon if GTK hits a transient Broadway server socket EOF.
pub fn run_child(child_test: &str, salt: u32) {
    for attempt in 0..2u32 {
        let Some(daemon) = start_daemon(salt.wrapping_add(attempt)) else {
            return;
        };
        let mut child = Command::new(std::env::current_exe().unwrap())
            .arg(child_test)
            .env(CHILD_PORT_ENV, daemon.port.to_string())
            .env("GDK_BACKEND", "broadway")
            .env("BROADWAY_DISPLAY", format!(":{}", daemon.display))
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .env_remove("GSK_RENDERER")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run the child");
        let mut out = child.stdout.take().unwrap();
        let mut err = child.stderr.take().unwrap();
        let readers = (
            std::thread::spawn(move || {
                let mut s = String::new();
                let _ = out.read_to_string(&mut s);
                s
            }),
            std::thread::spawn(move || {
                let mut s = String::new();
                let _ = err.read_to_string(&mut s);
                s
            }),
        );
        let deadline = Instant::now() + Duration::from_secs(300);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let (out, err) = (readers.0.join().unwrap(), readers.1.join().unwrap());
        drop(daemon);
        let passed = status.is_some_and(|s| s.success())
            && out.contains(&format!("test {child_test} ... ok"));
        let broadway_flake = |s: &str| {
            s.contains("Unable to read from broadway server")
                || s.contains("Unable to write to server")
                || s.contains("Connection reset by peer")
        };
        if !passed && attempt == 0 && (broadway_flake(&err) || broadway_flake(&out)) {
            println!("    (retrying {child_test} once after transient broadway server drop)");
            continue;
        }
        if !passed || std::env::var_os("LEMMA_TEST_TRACE").is_some() {
            println!("---- child stdout ----\n{out}\n---- child stderr ----\n{err}");
        }
        assert!(
            passed,
            "the real-input child {child_test} failed ({status:?})"
        );
        return;
    }
}

/// A WebSocket client of the Broadway daemon speaking its browser protocol: each input message
/// is a binary frame of big-endian `i32`s `[type, serial, time, args…]`; a key is
/// `[keysym, modifier state]` and goes to the focused window.
///
/// **Frames.** GDK's Broadway backend waits for the browser to answer a roundtrip request
/// after each frame (up to a long timeout). [`Browser::connect`] never answers, like the harness
/// of `gtk_keys.rs`: frames nearly stop (one every few seconds), which keeps the tests
/// deterministic (nothing is laid out or drawn behind their back, spell checking never starts
/// after a first frame). [`Browser::connect_drawing`] answers them as the browser page does, so
/// frames run at full speed, for tests that need layout.
#[derive(Default)]
struct SurfaceTable {
    /// Known surfaces: `id -> (x, y, width, height)`.
    rects: HashMap<i32, (i32, i32, i32, i32)>,
    /// Surfaces currently hidden by Broadway op 4.
    hidden: HashSet<i32>,
}

pub struct Browser {
    writer: Option<Arc<Mutex<TcpStream>>>,
    port: u16,
    surfaces: Arc<Mutex<SurfaceTable>>,
    time: i32,
    /// How long the main loop runs after each key.
    pub settle: Duration,
}

const ENTER: i32 = 0;
const POINTER_MOVE: i32 = 2;
const BUTTON_PRESS: i32 = 3;
const BUTTON_RELEASE: i32 = 4;
const KEY_PRESS: i32 = 7;
const KEY_RELEASE: i32 = 8;
const ROUNDTRIP_NOTIFY: i32 = 14;
const BUTTON1_MASK: i32 = 1 << 8;
// GDK modifier bits, as the browser client sends them.
pub const SHIFT: i32 = 1;
pub const CONTROL: i32 = 4;
pub const ALT: i32 = 8;

impl Browser {
    /// Connects to the daemon of this child process (frames nearly stop; see [`Browser`]).
    pub fn connect() -> Self {
        Self::connect_with(false)
    }

    /// Connects and answers the daemon's roundtrips, so frames are drawn (see [`Browser`]).
    pub fn connect_drawing() -> Self {
        Self::connect_with(true)
    }

    /// Sends each key over a short-lived WebSocket connection instead of holding one open across
    /// frames. Pair with [`Browser::with_drawing`] around steps that need Broadway frames to draw
    /// (working around an upstream GTK 4.24.2 `broadway-output.c:458` assertion when a single
    /// browser session spans consecutive `AdwDialog` + `GtkListView` frames).
    pub fn connect_keys_drawing() -> Self {
        let port: u16 = std::env::var(CHILD_PORT_ENV)
            .expect("in the child")
            .parse()
            .unwrap();
        Self {
            writer: None,
            port,
            surfaces: Arc::default(),
            time: 1000,
            settle: Duration::from_millis(1),
        }
    }

    /// Connects a temporary drawing WebSocket for the duration of `f`, answering roundtrips so
    /// GTK completes frames, then disconnects cleanly so `gtk4-broadwayd` resets its per-output
    /// node diff table.
    pub fn with_drawing<T>(&mut self, f: impl FnOnce() -> T) -> T {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = stop.clone();
        let port = self.port;
        let handle = std::thread::spawn(move || {
            let mut stream = Self::handshake(port);
            let _ = stream.set_read_timeout(Some(Duration::from_millis(10)));
            while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
                match read_message(&mut stream) {
                    Ok(message) => {
                        for command in display_commands(&message) {
                            if let DisplayCommand::Roundtrip(id, tag) = command {
                                write_frame(&mut stream, &[ROUNDTRIP_NOTIFY, 0, 0, id, tag]);
                                let _ = stream.flush();
                            }
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => break,
                }
            }
            let _ = stream.write_all(&[0x88, 0x80, 0x5a, 0x17, 0xc3, 0x08]);
            let _ = stream.flush();
            let _ = stream.shutdown(std::net::Shutdown::Write);
            let mut drain = [0u8; 4096];
            while matches!(stream.read(&mut drain), Ok(n) if n > 0) {}
        });
        let result = f();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = handle.join();
        result
    }

    fn handshake(port: u16) -> TcpStream {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        write!(
            stream,
            "GET /socket HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: broadway\r\n\
             Origin: http://127.0.0.1:{port}\r\n\r\n"
        )
        .unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).expect("handshake");
            head.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&head);
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        stream
    }

    fn connect_with(draw: bool) -> Self {
        let port: u16 = std::env::var(CHILD_PORT_ENV)
            .expect("in the child")
            .parse()
            .unwrap();
        let stream = Self::handshake(port);
        let writer = Arc::new(Mutex::new(stream.try_clone().unwrap()));
        let surfaces: Arc<Mutex<SurfaceTable>> = Arc::default();
        // The daemon streams the display to its browser: track surface geometry (and answer its
        // roundtrips when `draw`).
        let (answers, known) = (writer.clone(), surfaces.clone());
        std::thread::spawn(move || {
            let mut reader = stream;
            while let Ok(message) = read_message(&mut reader) {
                for command in display_commands(&message) {
                    match command {
                        DisplayCommand::Roundtrip(id, tag) => {
                            if draw {
                                send(&answers, &[ROUNDTRIP_NOTIFY, 0, 0, id, tag]);
                            }
                        }
                        DisplayCommand::NewSurface(id, x, y, w, h) => {
                            let mut table = known.lock().unwrap();
                            table.rects.insert(id, (x, y, w, h));
                            table.hidden.remove(&id);
                        }
                        DisplayCommand::ShowSurface(id) => {
                            known.lock().unwrap().hidden.remove(&id);
                        }
                        DisplayCommand::HideSurface(id) => {
                            known.lock().unwrap().hidden.insert(id);
                        }
                        DisplayCommand::DestroySurface(id) => {
                            let mut table = known.lock().unwrap();
                            table.rects.remove(&id);
                            table.hidden.remove(&id);
                        }
                        DisplayCommand::MoveResize(id, pos, size) => {
                            let mut table = known.lock().unwrap();
                            if let Some(rect) = table.rects.get_mut(&id) {
                                if let Some((x, y)) = pos {
                                    (rect.0, rect.1) = (x, y);
                                }
                                if let Some((w, h)) = size {
                                    (rect.2, rect.3) = (w, h);
                                }
                            }
                        }
                    }
                }
            }
        });
        Self {
            writer: Some(writer),
            port,
            surfaces,
            time: 1000,
            settle: Duration::from_millis(1),
        }
    }

    /// Presses and releases `key` with the modifier bits `mods`, then runs the main loop.
    pub fn key(&mut self, key: gdk::Key, mods: i32) {
        // Real browsers and Wayland/X11 keymaps emit the shifted keysym when Shift is held
        // (e.g. `Z` for Ctrl+Shift+Z); GTK 4.24+'s `gdk_key_event_matches` uppercases the
        // shortcut's keyval on Shift before comparing against `event->keyval`.
        let key = if mods & SHIFT != 0 {
            key.to_upper()
        } else {
            key
        };
        let keysym = i32::try_from(key.into_glib()).unwrap();
        self.time += 20;
        let press = [KEY_PRESS, 0, self.time, keysym, mods];
        let release = [KEY_RELEASE, 0, self.time + 5, keysym, mods];
        if let Some(writer) = &self.writer {
            send(writer, &press);
            send(writer, &release);
        } else {
            let mut stream = Self::handshake(self.port);
            write_frame(&mut stream, &press);
            write_frame(&mut stream, &release);
            let _ = stream.flush();
            // Answer any pending roundtrip the daemon sends before detaching this short-lived
            // WebSocket so GTK's frame clock never stalls waiting for a reply.
            let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
            while let Ok(message) = read_message(&mut stream) {
                for command in display_commands(&message) {
                    if let DisplayCommand::Roundtrip(id, tag) = command {
                        write_frame(&mut stream, &[ROUNDTRIP_NOTIFY, 0, 0, id, tag]);
                        let _ = stream.flush();
                    }
                }
            }
            let _ = stream.write_all(&[0x88, 0x80, 0x5a, 0x17, 0xc3, 0x08]);
            let _ = stream.flush();
            let _ = stream.shutdown(std::net::Shutdown::Write);
            let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
            let mut drain = [0u8; 4096];
            while matches!(stream.read(&mut drain), Ok(n) if n > 0) {}
        }
        crate::common::pump_for(self.settle);
    }

    /// Types `text` character by character (`\n` is Return, `\t` Tab).
    pub fn text(&mut self, text: &str) {
        for c in text.chars() {
            match c {
                '\n' => self.key(gdk::Key::Return, 0),
                '\t' => self.key(gdk::Key::Tab, 0),
                c => {
                    let mods = if c.is_uppercase() { SHIFT } else { 0 };
                    self.key(keyval(c), mods);
                }
            }
        }
    }

    /// Ctrl + the key of `c`.
    pub fn ctrl(&mut self, c: char) {
        self.key(keyval(c), CONTROL);
    }

    /// The largest visible surface (the window): `(id, x, y)`.
    pub fn window_surface(&self) -> Option<(i32, i32, i32)> {
        let table = self.surfaces.lock().unwrap();
        table
            .rects
            .iter()
            .filter(|(id, _)| !table.hidden.contains(id))
            .max_by_key(|(_, (_, _, w, h))| w * h)
            .map(|(&id, &(x, y, _, _))| (id, x, y))
    }

    /// Clicks button 1 at surface-local `(x, y)` on `surface` (enter, move, press, release).
    pub fn click(&mut self, surface: i32, x: i32, y: i32) {
        let (sx, sy) = self
            .surfaces
            .lock()
            .unwrap()
            .rects
            .get(&surface)
            .map_or((0, 0), |&(sx, sy, _, _)| (sx, sy));
        let (rx, ry) = (sx + x, sy + y);
        let writer = self
            .writer
            .as_ref()
            .expect("click requires a connected Browser");
        let mut event = |kind: i32, state: i32, extra: &[i32]| {
            self.time += 20;
            let mut words = vec![kind, 0, self.time, surface, surface, rx, ry, x, y, state];
            words.extend_from_slice(extra);
            send(writer, &words);
            crate::common::pump_for(Duration::from_millis(30));
        };
        event(ENTER, 0, &[0]);
        event(POINTER_MOVE, 0, &[]);
        event(BUTTON_PRESS, BUTTON1_MASK, &[1]);
        event(BUTTON_RELEASE, 0, &[1]);
        crate::common::pump_for(Duration::from_millis(100));
    }

    /// Clicks button 1 on the middle of `widget` inside `root` (its window).
    pub fn click_widget(&mut self, widget: &impl IsA<gtk::Widget>, root: &impl IsA<gtk::Widget>) {
        let widget = widget.as_ref();
        let root = root.as_ref();
        let middle =
            gtk::graphene::Point::new(widget.width() as f32 / 2.0, widget.height() as f32 / 2.0);
        let point = widget
            .compute_point(root, &middle)
            .expect("the widget is in the window");
        let (dx, dy) = root.native().unwrap().surface_transform();
        let (x, y) = (
            (f64::from(point.x()) + dx).round() as i32,
            (f64::from(point.y()) + dy).round() as i32,
        );
        let (id, _, _) = self.window_surface().expect("the window's surface");
        self.click(id, x, y);
    }
}

/// Sends one input message: a masked binary WebSocket frame of big-endian `i32`s.
fn write_frame(stream: &mut TcpStream, words: &[i32]) {
    let payload: Vec<u8> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
    let mask = [0x5a, 0x17, 0xc3, 0x08];
    let mut frame = vec![0x82, 0x80 | u8::try_from(payload.len()).unwrap()];
    frame.extend_from_slice(&mask);
    frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    let _ = stream.write_all(&frame);
}

/// Sends one input message on a shared writer.
fn send(writer: &Mutex<TcpStream>, words: &[i32]) {
    if let Ok(mut stream) = writer.lock() {
        write_frame(&mut stream, words);
    }
}

/// Reads one WebSocket message (joining continuation frames; control frames are skipped).
fn read_message(reader: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut message = Vec::new();
    loop {
        let mut head = [0u8; 2];
        reader.read_exact(&mut head)?;
        let (fin, opcode) = (head[0] & 0x80 != 0, head[0] & 0x0f);
        let mut len = u64::from(head[1] & 0x7f);
        if len == 126 {
            let mut ext = [0u8; 2];
            reader.read_exact(&mut ext)?;
            len = u64::from(u16::from_be_bytes(ext));
        } else if len == 127 {
            let mut ext = [0u8; 8];
            reader.read_exact(&mut ext)?;
            len = u64::from_be_bytes(ext);
        }
        let mut mask = [0u8; 4];
        if head[1] & 0x80 != 0 {
            reader.read_exact(&mut mask)?;
        }
        let mut payload = vec![0u8; usize::try_from(len).unwrap_or(0)];
        reader.read_exact(&mut payload)?;
        if head[1] & 0x80 != 0 {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
        }
        if opcode == 0x8 {
            return Err(std::io::ErrorKind::ConnectionAborted.into());
        }
        if opcode >= 0x8 {
            continue; // ping/pong
        }
        message.extend_from_slice(&payload);
        if fin {
            return Ok(message);
        }
    }
}

enum DisplayCommand {
    Roundtrip(i32, i32),
    NewSurface(i32, i32, i32, i32, i32),
    ShowSurface(i32),
    HideSurface(i32),
    DestroySurface(i32),
    MoveResize(i32, Option<(i32, i32)>, Option<(i32, i32)>),
}

/// The commands of a display-stream message this client cares about (the browser page's
/// `handleCommands`: `u8` op, `u32` serial, then the op's arguments, little-endian).
fn display_commands(message: &[u8]) -> Vec<DisplayCommand> {
    let mut found = Vec::new();
    let mut pos = 0usize;
    let u16_at = |p: usize| {
        message
            .get(p..p + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
    };
    let i16_at = |p: usize| u16_at(p).map(|v| i32::from(v as i16));
    let u32_at = |p: usize| {
        message
            .get(p..p + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    while pos + 5 <= message.len() {
        let op = message[pos];
        pos += 5;
        let size = match op {
            0 => 3,      // grab pointer: id, owner events
            1 | 10 => 0, // ungrab pointer, disconnected
            2 => {
                // new surface: id, x, y, w, h
                if let (Some(id), Some(x), Some(y), Some(w), Some(h)) = (
                    u16_at(pos),
                    i16_at(pos + 2),
                    i16_at(pos + 4),
                    u16_at(pos + 6),
                    u16_at(pos + 8),
                ) {
                    found.push(DisplayCommand::NewSurface(
                        i32::from(id),
                        x,
                        y,
                        i32::from(w),
                        i32::from(h),
                    ));
                }
                10
            }
            3 => {
                // show surface: id
                if let Some(id) = u16_at(pos) {
                    found.push(DisplayCommand::ShowSurface(i32::from(id)));
                }
                2
            }
            4 => {
                // hide surface: id
                if let Some(id) = u16_at(pos) {
                    found.push(DisplayCommand::HideSurface(i32::from(id)));
                }
                2
            }
            7 => {
                // destroy surface: id
                if let Some(id) = u16_at(pos) {
                    found.push(DisplayCommand::DestroySurface(i32::from(id)));
                }
                2
            }
            5 | 6 | 12 => 2, // raise, lower, show keyboard
            9 => 4,          // transient for: id, parent
            8 => {
                // move/resize: id, flags, [x, y], [w, h]
                let (Some(id), Some(&flags)) = (u16_at(pos), message.get(pos + 2)) else {
                    break;
                };
                let mut at = pos + 3;
                let mut position = None;
                let mut size = None;
                if flags & 1 != 0 {
                    position = i16_at(at).zip(i16_at(at + 2));
                    at += 4;
                }
                if flags & 2 != 0 {
                    size = u16_at(at)
                        .zip(u16_at(at + 2))
                        .map(|(w, h)| (i32::from(w), i32::from(h)));
                }
                found.push(DisplayCommand::MoveResize(i32::from(id), position, size));
                3 + if flags & 1 != 0 { 4 } else { 0 } + if flags & 2 != 0 { 4 } else { 0 }
            }
            13 => match u32_at(pos + 4) {
                Some(n) => 8 + n as usize, // upload texture: id, size, data
                None => break,
            },
            14 => 4, // release texture: id
            15 => match u32_at(pos + 2) {
                Some(n) => 6 + 4 * n as usize, // set nodes: id, length, nodes
                None => break,
            },
            16 => {
                // roundtrip: id, tag
                if let (Some(id), Some(tag)) = (u16_at(pos), u32_at(pos + 2)) {
                    found.push(DisplayCommand::Roundtrip(i32::from(id), tag as i32));
                }
                6
            }
            _ => break,
        };
        pos += size;
    }
    found
}

/// The keyval of character `c`.
pub fn keyval(c: char) -> gdk::Key {
    // `gdk::Key` has no safe constructor from a keyval; it is a `u32` GValue.
    gdk::unicode_to_keyval(u32::from(c))
        .to_value()
        .get::<gdk::Key>()
        .expect("a keyval")
}
