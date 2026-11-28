//! One Flood per user. Opening a .torrent or magnet link while Flood runs
//! starts a second process; it hands its arguments to the first over a named
//! pipe and exits.

use std::io;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
use tokio::runtime::Runtime;

// The pipe namespace is machine-wide, so include the user name.
fn pipe_name() -> String {
    let user = std::env::var("USERNAME").unwrap_or_default();
    let user: String = user.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    format!(r"\\.\pipe\flood-{user}")
}

pub enum Role {
    Primary(Option<NamedPipeServer>),
    /// Another instance took the arguments.
    Secondary,
}

/// Become the primary instance, or forward `args` to the running one.
pub fn claim(rt: &Runtime, args: &[String]) -> Role {
    let _guard = rt.enter();
    match ServerOptions::new().first_pipe_instance(true).create(pipe_name()) {
        Ok(server) => Role::Primary(Some(server)),
        Err(_) => {
            if rt.block_on(forward(args)).is_ok() {
                Role::Secondary
            } else {
                // The other instance isn't answering; run on our own rather
                // than not at all.
                Role::Primary(None)
            }
        }
    }
}

async fn forward(args: &[String]) -> io::Result<()> {
    // Let the primary bring its window to the front; Windows only allows
    // that for the process the user just interacted with, which is us.
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(windows_sys::Win32::UI::WindowsAndMessaging::ASFW_ANY);
    }
    let name = pipe_name();
    let mut tries = 0;
    let mut client = loop {
        match ClientOptions::new().open(&name) {
            Ok(c) => break c,
            // All server instances busy: several files opened at once.
            Err(e) if e.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_PIPE_BUSY as i32) && tries < 50 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => return Err(e),
        }
    };
    client.write_all(args.join("\n").as_bytes()).await?;
    client.shutdown().await
}

/// Accept forwarded arguments for the life of the app. An empty list means
/// "just show the window".
pub fn serve(rt: &Runtime, mut server: NamedPipeServer, on_message: impl Fn(Vec<String>) + Send + Sync + 'static) {
    let on_message = std::sync::Arc::new(on_message);
    rt.spawn(async move {
        loop {
            if server.connect().await.is_err() {
                continue;
            }
            // Open the next instance before reading, so a burst of launches
            // always finds one waiting.
            let next = match ServerOptions::new().create(pipe_name()) {
                Ok(n) => n,
                Err(_) => return,
            };
            let mut conn = std::mem::replace(&mut server, next);
            let on_message = on_message.clone();
            tokio::spawn(async move {
                let mut buf = String::new();
                let read = tokio::time::timeout(Duration::from_secs(5), conn.read_to_string(&mut buf)).await;
                if matches!(read, Ok(Ok(_))) {
                    on_message(buf.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect());
                }
            });
        }
    });
}
