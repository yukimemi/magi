//! Separate storage access from execution. An independently owned cache may
//! write its own storage, but never receive a request to run a compiler.

use std::ffi::OsString;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::process::Command;
use std::sync::LazyLock;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};

pub(super) struct StorageGateway(JoinHandle<()>);

impl StorageGateway {
    pub(super) fn configure(command: &mut Command) -> io::Result<Option<Self>> {
        let opted_in = effective_env(command, "SCCACHE_CLIENT_SIDE").is_some_and(|v| {
            v.to_str().is_some_and(|v| {
                v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on")
            })
        });
        if opted_in {
            let upstream = match effective_env(command, "SCCACHE_SERVER_PORT") {
                Some(port) => port
                    .to_str()
                    .and_then(|port| port.parse::<u16>().ok())
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "invalid SCCACHE_SERVER_PORT for storage-only sccache",
                        )
                    })?,
                None => 4226,
            };
            if upstream != 0 {
                let (port, gateway) = Self::listen((Ipv4Addr::LOCALHOST, upstream).into())
                    .map_err(|error| {
                        io::Error::new(
                            error.kind(),
                            format!("start sccache storage gateway: {error}"),
                        )
                    })?;
                command.env("SCCACHE_SERVER_PORT", port.to_string());
                return Ok(Some(gateway));
            }
        }
        // A descendant might invoke sccache through Cargo configuration or
        // a shell script. Never let its default resolve to the shared daemon.
        command.env("SCCACHE_SERVER_PORT", "0");
        Ok(None)
    }

    fn listen(upstream: SocketAddr) -> io::Result<(u16, Self)> {
        // Even synchronous launchers can own a gateway. Share one reactor,
        // paid for only if an operator enables the independent service.
        static RUNTIME: LazyLock<io::Result<tokio::runtime::Runtime>> = LazyLock::new(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("sccache-storage-gateway")
                .enable_io()
                .build()
        });
        let runtime = RUNTIME
            .as_ref()
            .map_err(|e| io::Error::new(e.kind(), e.to_string()))?;
        let mut listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        if listener.local_addr()? == upstream {
            // The configured daemon is absent. Keep the first port occupied
            // while binding another so requests cannot loop back to us.
            listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        }
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let listener = {
            let _entered = runtime.enter();
            TcpListener::from_std(listener)?
        };
        Ok((port, Self(runtime.spawn(serve(listener, upstream)))))
    }
}

impl Drop for StorageGateway {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn effective_env(command: &Command, name: &str) -> Option<OsString> {
    command
        .get_envs()
        .find(|(key, _)| {
            key.to_str()
                .is_some_and(|key| key.eq_ignore_ascii_case(name))
        })
        .map_or_else(
            || std::env::var_os(name),
            |(_, value)| value.map(OsString::from),
        )
}

async fn serve(listener: TcpListener, upstream: SocketAddr) {
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            result = listener.accept() => {
                let Ok((client, _)) = result else { break };
                clients.spawn(relay(client, upstream));
            }
            _ = clients.join_next(), if !clients.is_empty() => {}
        }
    }
}

async fn relay(mut client: TcpStream, upstream: SocketAddr) -> io::Result<()> {
    // sccache's TCP protocol: big-endian frame length, then a bincode
    // request whose enum discriminant is a fixed little-endian u32.
    // See sccache src/protocol.rs (storage RPCs since v0.17). Allowlist
    // the storage and statistics operations, never Compile (4), even
    // after a successful storage request on the same connection.
    let mut daemon = None;
    let mut buffer = [0; 8192];
    loop {
        let len = client.read_u32().await?;
        if len < 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "short sccache request",
            ));
        }
        let operation = client.read_u32_le().await?;
        if !matches!(operation, 1 | 5..=11) {
            tracing::warn!(
                operation,
                "refusing non-storage request to shared sccache; enable client-side mode with a compatible client and no server-side fallback"
            );
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if daemon.is_none() {
            daemon = Some(TcpStream::connect(upstream).await?);
        }
        let daemon = daemon.as_mut().unwrap();
        daemon.write_u32(len).await?;
        daemon.write_u32_le(operation).await?;
        copy_payload(&mut client, daemon, len - 4, &mut buffer).await?;

        // The allowed requests each return exactly one reply frame.
        let reply_len = daemon.read_u32().await?;
        client.write_u32(reply_len).await?;
        copy_payload(daemon, &mut client, reply_len, &mut buffer).await?;
    }
}

async fn copy_payload(
    reader: &mut TcpStream,
    writer: &mut TcpStream,
    mut remaining: u32,
    buffer: &mut [u8; 8192],
) -> io::Result<()> {
    while remaining > 0 {
        let chunk = remaining.min(buffer.len() as u32);
        let bytes = &mut buffer[..chunk as usize];
        reader.read_exact(bytes).await?;
        writer.write_all(bytes).await?;
        remaining -= chunk;
    }
    Ok(())
}
