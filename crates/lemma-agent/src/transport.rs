//! MCP socket transport: Unix socket on Unix, loopback TCP + port file on Windows.

use std::io;
use std::path::Path;

#[cfg(windows)]
pub(crate) use std::net::{TcpListener as Listener, TcpStream as Stream};
#[cfg(unix)]
pub(crate) use std::os::unix::net::{UnixListener as Listener, UnixStream as Stream};
#[cfg(windows)]
pub(crate) use windows::{bind_new, read_address};

pub(crate) fn connect(socket: &Path) -> io::Result<Stream> {
    #[cfg(unix)]
    {
        Stream::connect(socket)
    }
    #[cfg(windows)]
    {
        Stream::connect_timeout(
            &windows::read_address(socket)?,
            std::time::Duration::from_secs(2),
        )
    }
}

#[cfg(windows)]
mod windows {
    use std::io::{self, Read, Write};
    use std::net::{Ipv4Addr, SocketAddr, TcpListener};
    use std::{fs, path::Path};

    pub(crate) fn bind_new(socket: &Path) -> io::Result<TcpListener> {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(socket)?;
        if let Err(e) = f.write_all(l.local_addr()?.to_string().as_bytes()) {
            drop(f);
            let _ = fs::remove_file(socket);
            return Err(e);
        }
        Ok(l)
    }

    pub(crate) fn read_address(socket: &Path) -> io::Result<SocketAddr> {
        let bad = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} does not name an MCP port", socket.display()),
            )
        };
        let mut text = String::new();
        fs::File::open(socket)?
            .take(64)
            .read_to_string(&mut text)
            .map_err(|_| bad())?;
        text.trim()
            .parse::<SocketAddr>()
            .ok()
            .filter(|a| a.ip().is_loopback())
            .ok_or_else(bad)
    }
}

#[cfg(test)]
pub(crate) fn pair() -> io::Result<(Stream, Stream)> {
    #[cfg(unix)]
    {
        Stream::pair()
    }
    #[cfg(windows)]
    {
        let l = Listener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        let c = Stream::connect(l.local_addr()?)?;
        Ok((l.accept()?.0, c))
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    #[test]
    fn a_port_file_names_the_listener() {
        let dir = tempfile::tempdir().unwrap();
        let s = dir.path().join("mcp.sock");
        let l = bind_new(&s).unwrap();
        assert_eq!(read_address(&s).unwrap(), l.local_addr().unwrap());
        let _c = connect(&s).unwrap();
        assert_eq!(
            bind_new(&s).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        std::fs::write(&s, "example.com:80").unwrap();
        assert_eq!(
            read_address(&s).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
