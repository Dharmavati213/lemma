//! `lemma-mcp`: std-only stdio <-> socket bridge for the editor's MCP server.

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::Shutdown;
#[cfg(windows)]
use std::net::TcpStream as Socket;
#[cfg(unix)]
use std::os::unix::net::UnixStream as Socket;
use std::process::ExitCode;
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::{thread, time::Duration};

const DRAIN_GRACE: Duration = Duration::from_secs(2);
const RETRIES: u32 = 6;
const FIRST_RETRY_WAIT: Duration = Duration::from_millis(50);
const MAX_RESEND: usize = 1 << 20;

enum Closed {
    Client,
    Editor,
}
struct Upstream {
    socket: Socket,
    unanswered: Option<Vec<u8>>,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("lemma-mcp: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let env = |k| std::env::var(k).map_err(|e| format!("{k}: {e}"));
    let (socket, token) = (env("LEMMA_MCP_SOCKET")?, env("LEMMA_MCP_TOKEN")?);
    let handshake = handshake_line(&token).into_bytes();
    let mut retries = 0;
    let first = connect_retry(&socket, &handshake, &mut retries, false)
        .map_err(|e| format!("cannot connect to {socket}: {e}"))?;
    let upstream = Arc::new(Mutex::new(Upstream {
        socket: first,
        unanswered: Some(handshake),
    }));
    let answered = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    from_editor(&lock(&upstream).socket, &answered, tx.clone())?;
    let (up, ans, ctx) = (Arc::clone(&upstream), Arc::clone(&answered), tx.clone());
    thread::spawn(move || {
        let _ = copy_chunks(io::stdin().lock(), |chunk| {
            let u = &mut *lock(&up);
            if ans.load(Ordering::SeqCst)
                || u.unanswered
                    .as_ref()
                    .is_some_and(|k| k.len() + chunk.len() > MAX_RESEND)
            {
                u.unanswered = None;
            }
            let res = u.socket.write_all(chunk).and_then(|()| u.socket.flush());
            match &mut u.unanswered {
                Some(kept) => {
                    kept.extend_from_slice(chunk);
                    Ok(())
                }
                None => res,
            }
        });
        let _ = ctx.send(Closed::Client);
    });
    loop {
        match rx.recv() {
            Ok(Closed::Editor) if !answered.load(Ordering::SeqCst) => {
                let mut up = lock(&upstream);
                let Some(resend) = up.unanswered.clone() else {
                    return Ok(());
                };
                let Ok(stream) = connect_retry(&socket, &resend, &mut retries, true) else {
                    return Ok(());
                };
                up.socket = stream;
                from_editor(&up.socket, &answered, tx.clone())?;
            }
            Ok(Closed::Client) => {
                let _ = lock(&upstream).socket.shutdown(Shutdown::Write);
                let _ = rx.recv_timeout(DRAIN_GRACE);
                return Ok(());
            }
            Ok(Closed::Editor) | Err(_) => return Ok(()),
        }
    }
}

fn connect_retry(
    socket: &str,
    bytes: &[u8],
    retries: &mut u32,
    mut wait: bool,
) -> io::Result<Socket> {
    loop {
        if wait {
            if *retries >= RETRIES {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "retries exhausted"));
            }
            thread::sleep(FIRST_RETRY_WAIT * 2u32.pow(*retries));
            *retries += 1;
        }
        wait = true;
        match connect(socket).and_then(|mut s| s.write_all(bytes).map(|()| s)) {
            Ok(s) => return Ok(s),
            Err(e) if e.kind() == io::ErrorKind::NotFound || *retries >= RETRIES => return Err(e),
            Err(_) => {}
        }
    }
}

fn from_editor(
    socket: &Socket,
    answered: &Arc<AtomicBool>,
    closed: mpsc::Sender<Closed>,
) -> Result<(), String> {
    let (from, ans) = (
        socket
            .try_clone()
            .map_err(|e| format!("cannot clone the socket: {e}"))?,
        Arc::clone(answered),
    );
    thread::spawn(move || {
        let _ = pump(from, io::stdout().lock(), &ans);
        let _ = closed.send(Closed::Editor);
    });
    Ok(())
}

fn copy_chunks(
    mut from: impl Read,
    mut on_chunk: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut buf = [0u8; 8192];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => on_chunk(&buf[..n])?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn pump(from: impl Read, mut to: impl Write, copied: &AtomicBool) -> io::Result<()> {
    copy_chunks(from, |chunk| {
        copied.store(true, Ordering::SeqCst);
        to.write_all(chunk)?;
        to.flush()
    })
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(unix)]
fn connect(socket: &str) -> io::Result<Socket> {
    Socket::connect(socket)
}

#[cfg(windows)]
fn connect(socket: &str) -> io::Result<Socket> {
    match std::fs::read_to_string(socket)?
        .trim()
        .parse::<std::net::SocketAddr>()
    {
        Ok(addr) if addr.ip().is_loopback() => {
            Socket::connect_timeout(&addr, Duration::from_secs(2))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the file does not name the editor's MCP port",
        )),
    }
}

fn handshake_line(token: &str) -> String {
    let mut out = String::from("{\"lemma_token\":\"");
    for c in token.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push_str("\"}\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handshake_and_pump() {
        assert_eq!(
            handshake_line("0123456789abcdef0123456789abcdef"),
            "{\"lemma_token\":\"0123456789abcdef0123456789abcdef\"}\n"
        );
        assert_eq!(
            handshake_line("a\"b\\c\nd"),
            "{\"lemma_token\":\"a\\\"b\\\\c\\u000ad\"}\n"
        );
        let (input, mut out, copied, empty) = (
            "{\"id\":1}\n".repeat(5000),
            Vec::new(),
            AtomicBool::new(false),
            AtomicBool::new(false),
        );
        pump(input.as_bytes(), &mut out, &copied).unwrap();
        assert!(out == input.as_bytes() && copied.load(Ordering::SeqCst));
        pump(&b""[..], &mut out, &empty).unwrap();
        assert!(!empty.load(Ordering::SeqCst));
    }
}
