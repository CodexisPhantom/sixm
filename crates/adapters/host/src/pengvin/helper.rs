//! The network of the client: a program beside the library, which PengVIn starts with the network
//! that the game is cut off from (ADR-0042). The session goes through the socket that is its input,
//! and it ends when that socket does, so also when the game is killed.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use sixm_client_core::bridge;
use sixm_client_core::visit::News;
use sixm_common::{Role, paths};
use sixm_telemetry::paths::known_servers_file;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::net::unix::pipe;
use tokio::time::timeout;

use super::ModLog;
use super::abi::{LOG_ERROR, PROGRAM_NETWORK, ProgramRun, ProgramStarted, ProgramsApi, Utf8};
use crate::launch::Launch;
use crate::session;

/// The file name of the helper in the folder of the mod.
pub const HELPER: &str = "sixm-net-helper";
/// Time for the last words of a helper that has ended.
const LAST_WORDS: Duration = Duration::from_millis(500);
/// Pieces of what a helper writes to its errors that reach our log. The rest is read and dropped.
const ERRORS_LOGGED: usize = 64;

/// How long a message over the game is shown.
const TOAST_MS: u32 = 8000;

/// PengVIn's short messages over the game, which tell the player what becomes of the server.
#[derive(Clone, Copy)]
pub(super) struct Toast {
    pub ctx: usize,
    pub toast: unsafe extern "C" fn(usize, Utf8, u32),
}

impl Toast {
    fn hear(self, news: &News) {
        let text = match news {
            News::Connecting => return,
            News::Connected => "SixM: connected to the server".to_owned(),
            News::Refused(trouble) => format!("SixM: not on the server: {}", trouble.message),
            News::Ended(trouble) => format!("SixM: left the server: {}", trouble.message),
        };
        // SAFETY: PengVIn's own function with its own context, and a text that outlives the call.
        unsafe { (self.toast)(self.ctx, Utf8::new(&text), TOAST_MS) };
    }
}

/// The session with the server, on the thread of the network.
pub(super) struct Connection {
    /// Ours end of the socket, to close it from another thread.
    socket: UnixStream,
    /// Set when the game ends: what the thread hears then is not news.
    stopping: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Connection {
    /// Joins the server of `launch` through a helper from `mod_dir`. `None` when that cannot begin:
    /// the status file says why.
    pub fn open(
        launch: Launch,
        programs: ProgramsApi,
        mod_dir: &Path,
        log: ModLog,
        toast: Toast,
    ) -> Option<Self> {
        let report = launch.report.clone();
        let pair = UnixStream::pair().and_then(|(ours, theirs)| {
            let socket = ours.try_clone()?;
            Ok((ours, theirs, socket))
        });
        let (ours, theirs, socket) = match pair {
            Ok(it) => it,
            Err(error) => {
                session::refused(&report, &error);
                return None;
            }
        };
        let stopping = Arc::new(AtomicBool::new(false));
        let program = mod_dir.join(HELPER);
        let is_stopping = Arc::clone(&stopping);
        let thread = session::join(launch, move |server, hello, joins, tell| {
            let errors = start(programs, &program, theirs).inspect_err(|error| {
                log.say(LOG_ERROR, &format!("SixM cannot join the server: {error}"));
            })?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(async {
                ours.set_nonblocking(true)?;
                let ours = tokio::net::UnixStream::from_std(ours)?;
                let errors = pipe::Receiver::from_owned_fd(errors)?;
                let errors = tokio::spawn(drain(errors));
                let ended = bridge::visit(
                    ours,
                    server,
                    hello,
                    &known_servers_file(),
                    &paths::data_dir(Role::Client),
                    joins,
                    |news| {
                        if !is_stopping.load(Ordering::Relaxed) {
                            toast.hear(&news);
                            tell(news);
                        }
                    },
                )
                .await;
                if let Some(why) = ended
                    && !is_stopping.load(Ordering::Relaxed)
                {
                    log.say(LOG_ERROR, &format!("SixM leaves the server: {why}"));
                    let _ = timeout(LAST_WORDS, errors).await;
                }
                Ok(())
            })
        })?;
        Some(Self {
            socket,
            stopping,
            thread,
        })
    }

    /// Leaves the server and ends the helper.
    pub fn close(self) {
        self.stopping.store(true, Ordering::Relaxed);
        if let Err(error) = self.socket.shutdown(std::net::Shutdown::Both) {
            tracing::debug!(%error, "the socket of the network helper");
        }
        let _ = self.thread.join();
    }
}

/// Starts `program` through PengVIn, with the network and `input` as its input. What is returned reads
/// what it writes to its errors.
fn start(programs: ProgramsApi, program: &Path, input: UnixStream) -> io::Result<OwnedFd> {
    let path = CString::new(program.as_os_str().as_bytes())?;
    let argv = [path.as_ptr()];
    let run = ProgramRun {
        size: size_of::<ProgramRun>() as u32,
        argc: 1,
        argv: argv.as_ptr(),
        input: input.as_raw_fd(),
        extra: 0,
        flags: PROGRAM_NETWORK,
    };
    let mut started = ProgramStarted {
        size: size_of::<ProgramStarted>() as u32,
        pid: 0,
        output: -1,
        errors: -1,
        extra: [-1; 8],
    };
    // SAFETY: PengVIn's own function with its own context. `run` and all it points to live for the
    // call, and `started` is writable and says its size.
    let errno = unsafe { (programs.run)(programs.ctx, &run, &mut started) };
    if errno != 0 {
        let error = io::Error::from_raw_os_error(errno);
        let why = format!("PengVIn did not start {}: {error}", program.display());
        return Err(io::Error::new(error.kind(), why));
    }
    let owned = |fd: i32| {
        // SAFETY: after a start the descriptors are open and ours to close, and nobody else has them.
        (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
    };
    // Nothing comes on the output: it is closed here.
    drop(owned(started.output));
    tracing::info!(pid = started.pid, "network helper started");
    // `input` is closed here: with it open the helper's end would never be seen to close.
    drop(input);
    owned(started.errors).ok_or_else(|| io::Error::other("PengVIn gave no errors of the helper"))
}

/// Keeps what the helper writes to its errors in our log. It is read to the end, so that the helper
/// never waits for us.
async fn drain(mut errors: impl AsyncRead + Unpin) {
    let mut buffer = [0; 1024];
    let mut left = ERRORS_LOGGED;
    while let Ok(len @ 1..) = errors.read(&mut buffer).await {
        if left > 0 {
            left -= 1;
            let text = String::from_utf8_lossy(&buffer[..len]);
            tracing::warn!(text = text.trim_end(), "network helper");
        }
    }
}
