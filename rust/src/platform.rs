//! What differs between systems: how the processes of one account find each other, and how files
//! are kept private. Everything else in this library is the same everywhere.

use std::{fs::OpenOptions, io, path::Path};

use tokio::io::AsyncReadExt;

/// Reserves a file for its owner. On Windows it inherits its rights from the folder: the default one
/// lies in the user's profile, which other users cannot read, but any other is as open as whoever
/// made it left it. The README says how to close one.
pub fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(options, 0o600);
    options
}

/// Creates the data folder, for its owner only. On Windows it gets the rights of the folder it is
/// in, see `private`: taking rights away from a folder somebody chose is left to that person.
pub fn private_dir(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    Ok(())
}

#[cfg(unix)]
mod local {
    use std::{io, os::unix::fs::PermissionsExt, path::Path};

    use tokio::net::{UnixListener, UnixStream};

    pub type Stream = UnixStream;

    pub struct Listener(UnixListener);

    impl Listener {
        /// Listens at `path`, where nothing may be left from before.
        pub fn bind(path: &Path) -> io::Result<Self> {
            let listener = UnixListener::bind(path)?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
            Ok(Self(listener))
        }

        pub async fn accept(&mut self) -> io::Result<Stream> {
            Ok(self.0.accept().await?.0)
        }
    }

    pub async fn connect(path: &Path) -> io::Result<Stream> {
        UnixStream::connect(path).await
    }

    /// Waits until the other side has read what was written, where closing would discard it.
    pub async fn delivered(_: Stream) {}
}

/// Named pipes. Their names are global, so anyone could take ours first and pose as the host.
/// Hence each host makes up a name nobody can guess and leaves it in a file in the data folder,
/// which stands where the socket does elsewhere.
#[cfg(windows)]
mod local {
    use std::{io, io::Write, path::Path, time::Duration};

    use tokio::{
        io::{AsyncRead, AsyncWrite},
        net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions},
        time::{sleep, timeout},
    };

    const ERROR_PIPE_BUSY: i32 = 231;

    pub trait Duplex: AsyncRead + AsyncWrite + Send + Unpin {}
    impl<T: AsyncRead + AsyncWrite + Send + Unpin> Duplex for T {}

    /// The two ends of a pipe are different types.
    pub type Stream = Box<dyn Duplex>;

    pub struct Listener {
        name: String,
        next: NamedPipeServer,
    }

    impl Listener {
        /// Listens under a new name, written to `path`, where nothing may be left from before.
        pub fn bind(path: &Path) -> io::Result<Self> {
            let secret = crate::session::random_hex().map_err(|e| io::Error::other(e.message))?;
            let name = format!(r"\\.\pipe\vena-{secret}");
            let next = ServerOptions::new().first_pipe_instance(true).create(&name)?;
            // Whole or not at all: a caller may look at any moment.
            let temporary = path.with_extension("new");
            let mut file = std::fs::File::create(&temporary)?;
            file.write_all(name.as_bytes())?;
            drop(file);
            std::fs::rename(temporary, path)?;
            Ok(Self { name, next })
        }

        pub async fn accept(&mut self) -> io::Result<Stream> {
            // A caller that left again already takes its instance with it, not the host.
            while self.next.connect().await.is_err() {
                self.next = ServerOptions::new().create(&self.name)?;
            }
            // There has to be a next one before this one is handed out, or callers find no pipe.
            let next = ServerOptions::new().create(&self.name)?;
            Ok(Box::new(std::mem::replace(&mut self.next, next)))
        }
    }

    pub async fn connect(path: &Path) -> io::Result<Stream> {
        let name = std::fs::read_to_string(path)?;
        if !name.starts_with(r"\\.\pipe\vena-") {
            return Err(io::ErrorKind::InvalidData.into());
        }
        loop {
            match ClientOptions::new().open(&name) {
                Ok(pipe) => return Ok(Box::new(pipe)),
                // Every instance is taken for the moment; the host is about to add one.
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    sleep(Duration::from_millis(5)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Waits until the other side has read what was written, where closing would discard it.
    pub async fn delivered(mut stream: Stream) {
        // The caller hangs up once it has its line.
        let _ = timeout(Duration::from_secs(10), super::hung_up(&mut stream)).await;
    }
}

/// Waits until a caller that has nothing more to say hangs up. Asking whether the stream is readable
/// is not enough: that may be answered with yes too early.
pub async fn hung_up(stream: &mut Stream) {
    let _ = stream.read(&mut [0; 1]).await;
}

pub use local::{Listener, Stream, connect, delivered};

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn many_callers_get_their_own_answers() {
        // Not the temporary folder's full path: a socket's may only be about 100 bytes long.
        let folder = std::env::temp_dir().join(format!("vena-ipc-{}", std::process::id()));
        private_dir(&folder).unwrap();
        let path = folder.join("host.sock");
        assert!(connect(&path).await.is_err());

        let mut listener = Listener::bind(&path).unwrap();
        let host = tokio::spawn(async move {
            while let Ok(stream) = listener.accept().await {
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    // Large enough to fill any buffer on the way.
                    let answer = format!("{}{}\n", line.trim(), "x".repeat(300_000));
                    let mut stream = stream.into_inner();
                    stream.write_all(answer.as_bytes()).await.unwrap();
                    delivered(stream).await;
                });
            }
        });
        let callers = (0..40).map(|n| {
            let path = path.clone();
            tokio::spawn(async move {
                let mut stream = connect(&path).await.unwrap();
                stream.write_all(format!("{n}:\n").as_bytes()).await.unwrap();
                let line = BufReader::new(stream).lines().next_line().await.unwrap().unwrap();
                assert!(line.starts_with(&format!("{n}:x")));
                assert_eq!(line.trim_end_matches('x'), format!("{n}:"));
                assert_eq!(line.len(), format!("{n}:").len() + 300_000);
            })
        });
        for caller in callers.collect::<Vec<_>>() {
            caller.await.unwrap();
        }
        host.abort();
        let _ = host.await;
        let _ = std::fs::remove_file(&path);

        // A caller that gives up is noticed, one that waits is not taken for it.
        let mut listener = Listener::bind(&path).unwrap();
        let (caller, served) = tokio::join!(connect(&path), listener.accept());
        let (caller, mut served) = (caller.unwrap(), served.unwrap());
        let moment = std::time::Duration::from_millis(100);
        assert!(tokio::time::timeout(moment, hung_up(&mut served)).await.is_err());
        drop(caller);
        tokio::time::timeout(moment * 50, hung_up(&mut served)).await.unwrap();
        drop((served, listener));
        assert!(connect(&path).await.is_err(), "nobody answers for a host that is gone");
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
