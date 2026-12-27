use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream},
    time::Duration,
};

pub(crate) fn run_if_requested() -> bool {
    if std::env::args_os().nth(1).as_deref() != Some("--luma-acp-stdio".as_ref()) {
        return false;
    }
    // This subprocess runs under the agent's environment. Never start the
    // desktop, initialize logging, or interpret extra arguments on failure.
    if std::env::args_os().count() != 2 || relay().is_err() {
        std::process::exit(1);
    }
    true
}

fn relay() -> io::Result<()> {
    let value = std::env::var("LUMA_ACP_PAIR").map_err(|_| io::ErrorKind::InvalidInput)?;
    let (port, pair) = value.split_once('/').ok_or(io::ErrorKind::InvalidInput)?;
    let port = port
        .parse::<u16>()
        .map_err(|_| io::ErrorKind::InvalidInput)?;
    if port == 0 || pair.len() != 64 || !pair.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let (host, client) = pair.split_at(32);
    let timeout = Duration::from_secs(5);
    let mut stream =
        TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)), timeout)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(timeout))?;
    let mut hello = [0_u8; 32];
    stream.read_exact(&mut hello)?;
    if hello != host.as_bytes() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    stream.write_all(client.as_bytes())?;
    stream.read_exact(&mut hello[..1])?;
    if hello.first() != Some(&1) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    stream.set_read_timeout(None)?;
    let mut sink = stream.try_clone()?;
    std::thread::Builder::new()
        .name("MCP input".into())
        .spawn(move || {
            if io::copy(&mut io::stdin().lock(), &mut sink).is_err()
                || sink.shutdown(Shutdown::Write).is_err()
            {
                std::process::exit(1);
            }
        })?;
    io::copy(&mut stream, &mut io::stdout().lock())?;
    Ok(())
}
