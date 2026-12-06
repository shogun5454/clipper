//! Control socket between the CLI (`clipper save|status|quit`) and the daemon.
//!
//! Protocol (deliberately trivial): the client sends one line with the command name; the
//! daemon answers `ok` or `error` on the first line, then a human-readable message, and
//! closes the connection.

use anyhow::{Context, Result};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    Save,
    Status,
    Quit,
    Reload,
}

impl Request {
    pub fn as_str(self) -> &'static str {
        match self {
            Request::Save => "save",
            Request::Status => "status",
            Request::Quit => "quit",
            Request::Reload => "reload",
        }
    }

    pub fn parse(s: &str) -> Option<Request> {
        match s.trim() {
            "save" => Some(Request::Save),
            "status" => Some(Request::Status),
            "quit" => Some(Request::Quit),
            "reload" => Some(Request::Reload),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub ok: bool,
    pub message: String,
}

impl Reply {
    pub fn ok(message: impl Into<String>) -> Reply {
        Reply {
            ok: true,
            message: message.into(),
        }
    }

    pub fn err(message: impl Into<String>) -> Reply {
        Reply {
            ok: false,
            message: message.into(),
        }
    }

    pub fn encode(&self) -> String {
        format!(
            "{}\n{}\n",
            if self.ok { "ok" } else { "error" },
            self.message
        )
    }

    pub fn decode(text: &str) -> Reply {
        let (head, rest) = text.split_once('\n').unwrap_or((text, ""));
        Reply {
            ok: head.trim() == "ok",
            message: rest.trim_end().to_string(),
        }
    }
}

/// Write a reply to a client (best effort: the client may have gone away).
pub fn respond(mut stream: UnixStream, reply: &Reply) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = stream.write_all(reply.encode().as_bytes());
}

/// Bind the socket and accept clients on a background thread. Each valid request is
/// handed to `on_request` together with the connection, to be answered via [`respond`].
/// The caller must hold the instance lock: any existing socket file is stale and removed.
pub fn listen(
    path: &Path,
    on_request: impl Fn(Request, UnixStream) + Send + 'static,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::remove_file(path) {
        Ok(()) => log::debug!("removed stale socket {}", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("could not remove {}", path.display())),
    }
    let listener = UnixListener::bind(path)
        .with_context(|| format!("could not create control socket {}", path.display()))?;
    // Only this user may control the daemon (matters for the /tmp fallback location).
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("could not restrict {}", path.display()))?;

    std::thread::Builder::new()
        .name("ipc".into())
        .spawn(move || {
            for conn in listener.incoming() {
                let Ok(stream) = conn else { continue };
                match read_request(&stream) {
                    Ok(req) => on_request(req, stream),
                    Err(msg) => respond(stream, &Reply::err(msg)),
                }
            }
        })
        .context("could not start the IPC thread")?;
    Ok(())
}

fn read_request(stream: &UnixStream) -> Result<Request, String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut line = String::new();
    BufReader::new(stream.take(64))
        .read_line(&mut line)
        .map_err(|e| format!("could not read request: {e}"))?;
    Request::parse(&line).ok_or_else(|| format!("unknown request {:?}", line.trim()))
}

#[derive(Debug)]
pub enum ClientError {
    /// No daemon is listening.
    NotRunning,
    Other(anyhow::Error),
}

/// Send a request to the running daemon and wait for its reply.
pub fn send(path: &Path, req: Request) -> Result<Reply, ClientError> {
    let mut stream = match UnixStream::connect(path) {
        Ok(s) => s,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Err(ClientError::NotRunning)
        }
        Err(e) => {
            return Err(ClientError::Other(
                anyhow::Error::new(e).context(format!("could not connect to {}", path.display())),
            ))
        }
    };
    let io = |e: std::io::Error| ClientError::Other(e.into());
    stream
        .write_all(format!("{}\n", req.as_str()).as_bytes())
        .map_err(io)?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    // A save on a slow disk or a quit (stopping ffmpeg) can take a few seconds.
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .map_err(io)?;
    let mut text = String::new();
    stream.read_to_string(&mut text).map_err(io)?;
    if text.is_empty() {
        return Err(ClientError::Other(anyhow::anyhow!(
            "the daemon closed the connection without answering"
        )));
    }
    Ok(Reply::decode(&text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_roundtrip() {
        for r in [Request::Save, Request::Status, Request::Quit] {
            assert_eq!(Request::parse(&format!("{}\n", r.as_str())), Some(r));
        }
        assert_eq!(Request::parse("rm -rf"), None);
    }

    #[test]
    fn reply_roundtrip() {
        let r = Reply::ok("Saved clip.mp4\n(30 s)");
        assert_eq!(Reply::decode(&r.encode()), r);
        let e = Reply::err("not recording");
        assert_eq!(Reply::decode(&e.encode()), e);
        assert!(!Reply::decode("garbage").ok);
    }

    #[test]
    fn socket_end_to_end() {
        let path =
            std::env::temp_dir().join(format!("clipper-ipc-test-{}.sock", std::process::id()));
        std::fs::write(&path, b"stale").unwrap(); // stale file must be replaced
        listen(&path, |req, stream| {
            let reply = match req {
                Request::Status => Reply::ok("all good"),
                _ => Reply::err("nope"),
            };
            respond(stream, &reply);
        })
        .unwrap();
        assert_eq!(send(&path, Request::Status).unwrap(), Reply::ok("all good"));
        assert_eq!(send(&path, Request::Save).unwrap(), Reply::err("nope"));
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777
        };
        assert_eq!(mode, 0o600);

        // Raw garbage gets an error reply instead of hanging.
        let mut s = UnixStream::connect(&path).unwrap();
        s.write_all(b"bogus\n").unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("error\nunknown request"), "{out}");

        std::fs::remove_file(&path).unwrap();
        assert!(matches!(
            send(&path, Request::Status),
            Err(ClientError::NotRunning)
        ));
    }
}
