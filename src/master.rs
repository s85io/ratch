//! Layer 3: the master, the process that owns a session.
//!
//! It holds the pty the program runs on, keeps the recent output in a ring,
//! and serves any number of clients from it. One thread, one poll loop.
//!
//! The rule everything here follows: the program is never made to wait for a
//! client. Each client is a cursor into the ring; a client that cannot keep
//! up loses output, and nobody else notices.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::fs::OFlags;

use crate::proto::{
    Attach, ClientMsg, Decoder, Exit, Redraw, Replay, ServerMsg, MAX_PAYLOAD, VERSION,
    VERSION_PARKED, VERSION_SETTLED,
};
use crate::ring::Ring;
use crate::session::{Info, Lock, Names, Probe, Session, SockId};
use crate::sys::{self, signal, PollFd, PollFlags, Signals, Winsize};
use crate::vt::{input, repaint, Filter, Modes, Parser, Token};

/// Output kept in memory. Independent of the log: a session without a log
/// still has history to show.
pub const RING_SIZE: usize = 4 << 20;
/// History shown to a client that does not ask for a specific amount.
pub const REPLAY_DEFAULT: u64 = 128 * 1024;
/// Upper bound on bytes scanned back for `-n <lines>` on interactive attach
/// when a program moves the cursor without newlines.
const REPLAY_LINES_CAP: u64 = 512 * 1024;
/// Keyboard input waiting for the program to read it.
const INPUT_MAX: usize = 64 * 1024;
const MAX_CLIENTS: usize = 64;
/// Encoded output a client may have waiting before we stop preparing more.
const OUT_HIGH: usize = 16 * 1024;
/// How long the creator of a session has to attach before the program is
/// allowed to run ahead without it.
const FIRST_ATTACH: Duration = Duration::from_secs(5);
/// How long clients get to read the last output after the program is gone.
const DRAIN: Duration = Duration::from_secs(2);
/// A repaint by window change may go through a size one column narrower
/// (see [`Nudge`]); the real size comes back once the program has answered
/// and gone quiet for a moment, within these bounds.
const NUDGE_MIN: Duration = Duration::from_millis(80);
const NUDGE_MAX: Duration = Duration::from_millis(700);
/// Then, the same for the repaint at the real size; an attaching terminal
/// is kept still until it is over.
const REPAINT_MIN: Duration = Duration::from_millis(30);
const REPAINT_MAX: Duration = Duration::from_millis(500);
/// Silence that says the program has finished drawing.
const QUIET: Duration = Duration::from_millis(40);
/// Coalesce rapid live window resizes (window drag, mobile keyboard) so a
/// TUI program repaints once for the final size instead of ten times.
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(100);
/// Silence that ends a non-synchronized `CSI 3J` repaint burst.
const COLLECT_QUIET: Duration = Duration::from_millis(35);
/// Upper bounds on holding output while collecting a `CSI 3J` repaint.
const COLLECT_MAX_TIME: Duration = Duration::from_millis(800);
const COLLECT_MAX_BYTES: u64 = 2 << 20;
/// How long an attaching client waits to see if the program answers SIGWINCH
/// with its own `CSI 3J` repaint before falling back to replaying history.
const WAIT_REPAINT_MAX: Duration = Duration::from_millis(150);

pub struct Config {
    pub names: Names,
    pub argv: Vec<OsString>,
    /// Hold the program's output until the first client attaches.
    pub wait_attach: bool,
    pub redraw: Redraw,
    /// Size limit of the log file; 0 means no log.
    pub log_cap: u64,
    /// Print `ok` once the session is up, for a parent that is waiting.
    pub announce: bool,
}

/// The log file: raw output, appended, trimmed when it outgrows its cap.
struct Log {
    file: File,
    size: u64,
    cap: u64,
}

impl Log {
    fn open(session: &Session, cap: u64) -> Option<Log> {
        if cap == 0 {
            return None;
        }
        let file = session
            .open_file(".log", OFlags::RDWR | OFlags::CREATE | OFlags::APPEND)
            .ok()?;
        let size = file.metadata().ok()?.len();
        let mut log = Log { file, size, cap };
        if size > cap {
            log.trim(session);
        }
        Some(log)
    }

    /// The last `max` bytes of the log.
    fn tail(&mut self, max: u64) -> Vec<u8> {
        let mut tail = Vec::new();
        let start = self.size.saturating_sub(max);
        if self.file.seek(SeekFrom::Start(start)).is_ok() {
            let _ = (&self.file).take(max).read_to_end(&mut tail);
        }
        tail
    }

    /// Cut the file down to its cap by writing the tail to a new file and
    /// renaming it into place, so a crash leaves one whole log or the other.
    fn trim(&mut self, session: &Session) -> bool {
        let tail = self.tail(self.cap);
        if session.replace_file(".log", &tail).is_err() {
            return false;
        }
        match session.open_file(".log", OFlags::RDWR | OFlags::APPEND) {
            Ok(file) => {
                self.file = file;
                self.size = tail.len() as u64;
                true
            }
            Err(_) => false,
        }
    }

    /// Returns false when the log has failed and should be given up on.
    fn append(&mut self, session: &Session, data: &[u8]) -> bool {
        if self.file.write_all(data).is_err() {
            return false;
        }
        self.size += data.len() as u64;
        // Let it overshoot before trimming, or every write would copy it.
        if self.size >= self.cap + self.cap / 4 + 4096 {
            return self.trim(session);
        }
        true
    }

    fn truncate(&mut self) {
        if self.file.set_len(0).is_ok() {
            self.size = 0;
        }
    }
}

/// A completed primary-screen `CSI 3J` repaint stored in the ring.
#[derive(Clone, Copy, Debug)]
struct RepaintSpan {
    start: u64,
    end: u64,
}

/// A primary-screen `CSI 3J` repaint currently being written by the program.
struct Collecting {
    start: u64,
    /// Wrapped in synchronized output (`?2026h`); ends on `?2026l`.
    in_sync: bool,
    since: Instant,
    last_data: Instant,
}

impl Collecting {
    fn due(&self) -> Instant {
        let cap = self.since + COLLECT_MAX_TIME;
        if self.in_sync {
            cap
        } else {
            (self.last_data + COLLECT_QUIET).min(cap)
        }
    }
}

enum Phase {
    /// Connected, not receiving output.
    Idle,
    /// Attached, but paused while another terminal of a different size owns
    /// the window.
    Parked,
    /// Waiting for a same-size `Nudge` (`cols - 1`) to finish so the
    /// throwaway narrower repaint is not sent to this client.
    WaitNudge {
        replay_start: u64,
        replay_end: u64,
    },
    /// Waiting briefly after attach to see if the program answers SIGWINCH
    /// with a `CSI 3J` full repaint (which would immediately wipe replayed
    /// history).
    WaitRepaint {
        replay_start: u64,
        replay_end: u64,
        live_start: u64,
        deadline: Instant,
    },
    /// Receiving history up to `end`, with terminal queries removed, then
    /// resuming live output at `resume_at`.
    Replay {
        end: u64,
        resume_at: u64,
        filter: Filter,
    },
    Live,
}

struct Client {
    id: u64,
    stream: UnixStream,
    decoder: Decoder,
    /// The protocol version it greeted us with.
    version: u16,
    /// Its terminal's size, as last heard.
    size: Option<Winsize>,
    /// When someone last used it: attached, typed, clicked.
    active: Instant,
    /// Owed a word that the program has repainted for it.
    settle: bool,
    /// Encoded frames not yet written, from `out_at` on.
    out: Vec<u8>,
    out_at: usize,
    /// Next byte of the ring this client is owed.
    pos: u64,
    phase: Phase,
    greeted: bool,
    readonly: bool,
    /// Wants the bytes only, with no terminal set-up around them.
    dump: bool,
    /// Client asked not to trim oversized `CSI 3J` repaints.
    full: bool,
    /// Replay setting from the latest attach, used to size the initial
    /// trimmed repaint (`-n 0` / `-n N` / default).
    replay_pref: Replay,
    /// Redraw preference from the latest attach, reused when unparking.
    redraw_pref: Redraw,
    /// True until the initial attach repaint has been delivered or settled.
    attach_repaint: bool,
    /// Its input did not fit; not read again until the program catches up.
    paused: bool,
    /// The other side hung up; kept only until its last frames are handled.
    eof: bool,
    /// To be dropped once `out` has been written.
    closing: bool,
    dead: bool,
}

impl Client {
    fn new(id: u64, stream: UnixStream) -> Client {
        Client {
            id,
            stream,
            decoder: Decoder::new(),
            version: 0,
            size: None,
            active: Instant::now(),
            settle: false,
            out: Vec::new(),
            out_at: 0,
            pos: 0,
            phase: Phase::Idle,
            greeted: false,
            readonly: false,
            dump: false,
            full: false,
            replay_pref: Replay::Default,
            redraw_pref: Redraw::Unspec,
            attach_repaint: false,
            paused: false,
            eof: false,
            closing: false,
            dead: false,
        }
    }

    fn send(&mut self, msg: ServerMsg<'_>) {
        msg.encode(&mut self.out);
    }

    fn has_output(&self) -> bool {
        self.out_at < self.out.len()
    }

    fn attached(&self) -> bool {
        !matches!(self.phase, Phase::Idle)
    }

    /// Can it be the terminal whose size the window has?
    fn may_size(&self) -> bool {
        self.attached() && !self.readonly && !self.dump && self.size.is_some()
    }

    /// Can this client be parked while another terminal owns a different size?
    fn can_park(&self) -> bool {
        self.may_size() && self.version >= VERSION_PARKED
    }

    /// Write as much pending output as the socket takes.
    fn flush(&mut self) {
        while self.has_output() {
            match self.stream.write(&self.out[self.out_at..]) {
                Ok(0) => {
                    self.dead = true;
                    return;
                }
                Ok(n) => self.out_at += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    self.dead = true;
                    return;
                }
            }
        }
        self.out.clear();
        self.out_at = 0;
    }

    fn trim_limits(&self) -> repaint::Limits {
        let rows = self.size.map_or(24, |s| s.ws_row);
        if self.attach_repaint {
            match self.replay_pref {
                Replay::None => repaint::Limits::viewport_only(rows),
                Replay::Lines(n) => repaint::Limits::for_lines(rows, n),
                Replay::Default => repaint::Limits::for_rows(rows),
            }
        } else {
            repaint::Limits::for_rows(rows)
        }
    }

    /// This client fell off the back of the ring. Move it to a point where
    /// the stream can be picked up, and say what happened.
    fn skip(&mut self, ring: &Ring, modes: &Modes, ground: bool, repaints: &VecDeque<RepaintSpan>) {
        // If a recent complete primary-screen repaint is still in the ring,
        // land on it rather than jumping past the bottom of the screen.
        let latest_repaint = (!self.dump && !modes.alt_screen())
            .then(|| {
                repaints.back().copied().filter(|s| {
                    s.start >= ring.oldest() && ring.total().saturating_sub(s.end) <= REPLAY_DEFAULT
                })
            })
            .flatten();
        self.pos = if let Some(span) = latest_repaint {
            span.start
        } else if ground {
            ring.total()
        } else {
            ring.last_mark()
                .filter(|&m| m >= ring.oldest())
                .unwrap_or(ring.total())
        };
        // Its terminal may be in the middle of a sequence we never finished:
        // CAN cancels one, ST ends a string, and both are harmless otherwise.
        // Likewise a synchronized update whose end it will never see.
        let mut resume = b"\x18\x1b\\\x1b[?2026l".to_vec();
        if !self.dump {
            self.send(ServerMsg::Output(&resume));
        }
        self.send(ServerMsg::Skipped);
        if !self.dump {
            resume.clear();
            modes.restore(&mut resume);
            self.send(ServerMsg::Output(&resume));
        }
        if matches!(self.phase, Phase::Replay { .. }) {
            self.send(ServerMsg::ReplayEnd);
        }
        self.phase = Phase::Live;
    }

    /// Turn ring bytes this client is owed into frames, up to a limit.
    fn fill(
        &mut self,
        ring: &Ring,
        modes: &Modes,
        ground: bool,
        live_limit: u64,
        repaints: &VecDeque<RepaintSpan>,
    ) {
        // Record whether the socket was already backed up *before* this pass
        // encodes new frames, so fast clients are never mistaken for slow ones.
        let was_backlogged = self.has_output();
        while self.out.len() - self.out_at < OUT_HIGH {
            let limit = match &self.phase {
                Phase::Idle
                | Phase::Parked
                | Phase::WaitNudge { .. }
                | Phase::WaitRepaint { .. } => return,
                Phase::Replay { end, .. } => *end,
                Phase::Live => {
                    if self.dump {
                        ring.total()
                    } else {
                        live_limit
                    }
                }
            };
            if self.pos >= limit {
                let Phase::Replay {
                    resume_at, filter, ..
                } = &mut self.phase
                else {
                    return;
                };
                let resume_at = *resume_at;
                // History is done. Release what the filter held back, bring
                // the terminal into the program's modes, and go live.
                let mut tail = Vec::new();
                filter.finish(&mut tail);
                if !self.dump {
                    modes.restore(&mut tail);
                }
                self.send(ServerMsg::Output(&tail));
                self.send(ServerMsg::ReplayEnd);
                self.pos = resume_at;
                self.phase = Phase::Live;
                continue;
            }
            if ring.read(self.pos).is_none() {
                self.skip(ring, modes, ground, repaints);
                continue;
            }

            // If this interactive client has fallen behind multiple complete
            // `CSI 3J` repaints, jump straight to the latest one: everything
            // earlier would be wiped as soon as it arrived anyway.
            if !self.dump && !self.full && !modes.alt_screen() && matches!(self.phase, Phase::Live)
            {
                let mut count = 0usize;
                let mut latest = None;
                for &s in repaints {
                    if s.start > self.pos && s.end <= limit {
                        count += 1;
                        latest = Some(s);
                    }
                }
                if let Some(latest) = latest {
                    if count >= 2 || (was_backlogged && latest.start - self.pos > OUT_HIGH as u64) {
                        // Close any half-sent sequence or synchronized update
                        // and restore terminal modes before jumping over
                        // superseded frames.
                        let mut resume = b"\x18\x1b\\\x1b[?2026l".to_vec();
                        modes.restore(&mut resume);
                        self.send(ServerMsg::Output(&resume));
                        self.pos = latest.start;
                    }
                }
            }

            // When positioned at the start of a completed `CSI 3J` repaint,
            // deliver a trimmed tail unless the client asked for `--full`.
            if !self.dump && !self.full {
                if let Some(span) = repaints
                    .iter()
                    .copied()
                    .find(|s| s.start == self.pos && s.end <= limit)
                {
                    if let Some(raw) = ring.read_range(span.start, span.end) {
                        if let Some(trimmed) = repaint::trim(&raw, self.trim_limits()) {
                            self.pos = span.end;
                            self.attach_repaint = false;
                            if let Phase::Replay { filter, .. } = &mut self.phase {
                                let mut kept = Vec::with_capacity(trimmed.len());
                                filter.feed(&trimmed, &mut kept);
                                ServerMsg::Output(&kept).encode(&mut self.out);
                            } else {
                                ServerMsg::Output(&trimmed).encode(&mut self.out);
                            }
                            continue;
                        }
                    }
                }
            }

            let Some(chunk) = ring.read(self.pos) else {
                self.skip(ring, modes, ground, repaints);
                continue;
            };
            // Stop at the start of an upcoming completed repaint so the next
            // iteration can consider trimming it cleanly.
            let next_repaint = (!self.dump && !self.full)
                .then(|| {
                    repaints
                        .iter()
                        .find(|s| s.start > self.pos && s.end <= limit)
                        .map(|s| s.start)
                })
                .flatten();
            let stop = next_repaint.map_or(limit, |s| limit.min(s));
            let len = chunk.len().min((stop - self.pos) as usize).min(MAX_PAYLOAD);
            let chunk = &chunk[..len];
            self.pos += len as u64;
            if let Phase::Replay { filter, .. } = &mut self.phase {
                let mut kept = Vec::with_capacity(len);
                filter.feed(chunk, &mut kept);
                ServerMsg::Output(&kept).encode(&mut self.out);
            } else {
                ServerMsg::Output(chunk).encode(&mut self.out);
            }
        }
    }
}

/// The second half of a repaint by window change.
///
/// Many programs repaint on SIGWINCH only if the size really changed: all
/// that run on Node or Bun (Claude Code, omp and other agents), and others
/// that compare. For a terminal of the size the program already has, the
/// window is made one column narrower first, and the real size put back
/// once the program has had time to see it; each change is a real one.
struct Nudge {
    size: Winsize,
    watch: Watch,
}

/// Waiting for the program to answer a window change: it is done when it has
/// written and then gone quiet, or when it has had long enough.
struct Watch {
    since: Instant,
    /// When the program last wrote since then.
    heard: Option<Instant>,
    min: Duration,
    max: Duration,
}

impl Watch {
    fn new(min: Duration, max: Duration) -> Watch {
        Watch {
            since: Instant::now(),
            heard: None,
            min,
            max,
        }
    }

    fn due(&self) -> Instant {
        let after = self.heard.map_or(self.since + self.max, |t| t + QUIET);
        after.max(self.since + self.min).min(self.since + self.max)
    }
}

/// A client message, detached from the buffer it was decoded from.
enum Cmd {
    Hello(u16),
    /// Someone is using this client's terminal.
    Active,
    /// A parked client is taking over the window.
    TakeOver,
    Attach(Attach),
    Detach,
    Resize(Winsize),
    Redraw(Redraw, u16, u16),
    Signal(u8),
    Clear,
    Rename(std::ffi::OsString),
    Bad(String),
}

struct Master<'a> {
    session: Session,
    cfg: &'a Config,
    listener: UnixListener,
    sock_id: SockId,
    pty: OwnedFd,
    pty_open: bool,
    child: Child,
    status: Option<ExitStatus>,
    ring: Ring,
    parser: Parser,
    modes: Modes,
    /// Offset of the next byte the parser will turn into a token.
    parsed: u64,
    input: VecDeque<u8>,
    clients: Vec<Client>,
    log: Option<Log>,
    info: Info,
    redraw: Redraw,
    nudge: Option<Nudge>,
    /// Waiting for the program to repaint at the size it now has.
    repaint: Option<Watch>,
    /// A live resize waiting for rapid changes to settle before sending SIGWINCH.
    pending_resize: Option<(Winsize, Instant)>,
    /// Offset of the last primary-screen scrollback clear (`CSI 3J` / `ESC c`).
    clear_floor: u64,
    /// Whether the program is currently inside a synchronized update (`?2026h`).
    sync_open: bool,
    /// Start offset of a contiguous wipe header (`?2026h` / `2J` / `3J` / `H`).
    wipe_prefix_start: Option<u64>,
    /// In-progress `CSI 3J` repaint being held briefly before trimming.
    collecting: Option<Collecting>,
    /// Completed `CSI 3J` repaints still present in `ring`.
    repaints: VecDeque<RepaintSpan>,
    /// The client whose terminal's size the window has: the one used last.
    owner: Option<u64>,
    next_id: u64,
    first_attach: Option<Instant>,
    attached_bit: bool,
    drain_until: Option<Instant>,
    signals: Signals,
}

fn valid_size(ws: &Winsize) -> bool {
    ws.ws_row > 0 && ws.ws_col > 0
}

/// Do the two have the same rows and columns?
fn same_cells(a: Option<Winsize>, b: Option<Winsize>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => (a.ws_row, a.ws_col) == (b.ws_row, b.ws_col),
        _ => false,
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `1d 2h 3m 4s`, leaving out the leading zero units.
pub fn format_age(secs: u64) -> String {
    let (d, h, m, s) = (
        secs / 86400,
        secs % 86400 / 3600,
        secs % 3600 / 60,
        secs % 60,
    );
    if d > 0 {
        format!("{d}d {h}h {m}m {s}s")
    } else if h > 0 {
        format!("{h}h {m}m {s}s")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

/// Take the name: under the lock, make sure nobody live has it, clear away a
/// dead socket, and bind.
fn claim(session: &Session, names: &Names) -> Result<(UnixListener, SockId, Lock), String> {
    let fail = |e: &io::Error| {
        format!(
            "{}: {}: {}",
            names.progname,
            session.sock.display(),
            sys::describe(e)
        )
    };
    let lock = session.lock().map_err(|e| fail(&e))?;
    match session.probe() {
        Probe::Live(_) => {
            return Err(format!(
                "{}: session '{}' is already running",
                names.progname,
                session.name()
            ))
        }
        Probe::Stale => {
            session.remove_stale_socket();
        }
        Probe::Missing => {}
        Probe::NotASocket => {
            return Err(fail(&io::Error::from(io::ErrorKind::AlreadyExists)));
        }
        Probe::Failed(e) => return Err(fail(&e)),
    }
    let (listener, id) = session.bind().map_err(|e| fail(&e))?;
    Ok((listener, id, lock))
}

/// The environment the program gets: the chain of sessions it is nested in,
/// by socket path and, in step with it, by session id.
fn session_env(names: &Names, session: &Session, id: u64) -> Vec<(OsString, OsString)> {
    let chain = |var: String, value: OsString| {
        let mut full = std::env::var_os(&var)
            .filter(|v| !v.is_empty())
            .unwrap_or_default();
        if !full.is_empty() {
            full.push(":");
        }
        full.push(value);
        (OsString::from(var), full)
    };
    let var = names.session_var();
    vec![
        chain(names.id_var(), format!("{id:016x}").into()),
        chain(var, session.sock.clone().into_os_string()),
    ]
}

/// Run a session's master in this process until the session ends.
///
/// Setup failures are printed to stdout and return 1. Once the session is
/// up, `ok` is printed, stdio is pointed at `/dev/null`, and the return value
/// is the program's exit code.
pub fn run(session: Session, cfg: &Config) -> i32 {
    let names = &cfg.names;
    // Ours is the terminal the session is created from; the program starts
    // with its settings. Look before we let go of it.
    let termios = sys::termios_of(io::stdin());
    let size = sys::winsize_of(io::stdin());
    sys::new_session();

    let (listener, sock_id, lock) = match claim(&session, names) {
        Ok(claimed) => claimed,
        Err(message) => {
            let _ = writeln!(io::stdout(), "{message}");
            return 1;
        }
    };
    let id = sys::random_u64();
    let abandon = |message: String| {
        let _ = writeln!(io::stdout(), "{message}");
        session.remove_socket(sock_id);
        1
    };

    let mut log = Log::open(&session, cfg.log_cap);
    let (pty, slave) = match sys::open_pty(termios.as_ref(), size) {
        Ok(pair) => pair,
        Err(e) => {
            return abandon(format!(
                "{}: init_pty: {}",
                names.progname,
                sys::describe(&e)
            ))
        }
    };
    let child = match sys::spawn_on_pty(slave, &cfg.argv, &session_env(names, &session, id)) {
        Ok(child) => child,
        Err(e) => {
            return abandon(format!(
                "{}: could not execute {}: {}",
                names.progname,
                cfg.argv[0].to_string_lossy(),
                sys::describe(&e)
            ))
        }
    };
    let signals = match Signals::new(&[
        signal::SIGCHLD,
        signal::SIGTERM,
        signal::SIGINT,
        // Caught so that they do not kill us; nothing acts on them.
        signal::SIGHUP,
        signal::SIGTTIN,
        signal::SIGTTOU,
        signal::SIGXFSZ,
    ]) {
        Ok(signals) => signals,
        Err(e) => {
            return abandon(format!(
                "{}: signals: {}",
                names.progname,
                sys::describe(&e)
            ))
        }
    };
    let _ = sys::set_nonblocking(&pty);

    let info = Info {
        id,
        pid: std::process::id(),
        child: child.id(),
        started: unix_now(),
        command: cfg
            .argv
            .iter()
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" "),
        ..Info::default()
    };
    let _ = info.write(&session);

    // History from an earlier session of the same name is still history.
    let mut ring = Ring::new(RING_SIZE);
    if let Some(log) = log.as_mut() {
        preload(&mut ring, &log.tail(RING_SIZE as u64));
    }
    let parsed = ring.total();

    if cfg.announce {
        let _ = writeln!(io::stdout(), "ok");
        let _ = io::stdout().flush();
    }
    let _ = sys::detach_stdio();
    drop(lock);

    let mut master = Master {
        session,
        cfg,
        listener,
        sock_id,
        pty,
        pty_open: true,
        child,
        status: None,
        ring,
        parser: Parser::new(),
        modes: Modes::new(),
        parsed,
        input: VecDeque::new(),
        clients: Vec::new(),
        log,
        info,
        redraw: match cfg.redraw {
            Redraw::Unspec => Redraw::Winch,
            other => other,
        },
        nudge: None,
        repaint: None,
        pending_resize: None,
        clear_floor: 0,
        sync_open: false,
        wipe_prefix_start: None,
        collecting: None,
        repaints: VecDeque::new(),
        owner: None,
        next_id: 0,
        first_attach: cfg.wait_attach.then(|| Instant::now() + FIRST_ATTACH),
        attached_bit: false,
        drain_until: None,
        signals,
    };
    let killed = master.serve();
    master.finish(killed)
}

/// Load old output into the ring, marking the line starts so that replay has
/// somewhere safe to begin.
fn preload(ring: &mut Ring, old: &[u8]) {
    let mut parser = Parser::new();
    for chunk in old.chunks(4096) {
        let base = ring.total();
        ring.push(chunk);
        if let Some(mark) = safe_cut(&mut parser, chunk, base) {
            ring.mark(mark);
        }
    }
}

/// Feed `chunk`, which starts at offset `base`, to `parser` and return the
/// last offset in it where the stream may be cut: after a newline in plain
/// text, or at the very end if no sequence or character is left open.
fn safe_cut(parser: &mut Parser, chunk: &[u8], base: u64) -> Option<u64> {
    let mut at = base - parser.pending() as u64;
    let mut cut = None;
    parser.feed(chunk, |token| {
        if let Token::Text(text) = token {
            if let Some(i) = text.iter().rposition(|&b| b == b'\n') {
                cut = Some(at + i as u64 + 1);
            }
        }
        at += token.raw().len() as u64;
    });
    if parser.is_ground() {
        cut = Some(base + chunk.len() as u64);
    }
    cut
}

impl Master<'_> {
    /// The poll loop. Returns true if a signal told us to stop.
    fn serve(&mut self) -> bool {
        loop {
            self.watch_repaint();
            self.advance_clients();
            self.update_attached_bit();
            if self.finished() {
                return false;
            }

            if self.first_attach.is_some_and(|t| Instant::now() >= t) {
                self.first_attach = None;
            }
            let reading = self.pty_open && self.first_attach.is_none();
            let mut pty_events = PollFlags::empty();
            if reading {
                pty_events |= PollFlags::IN;
            }
            if self.pty_open && !self.input.is_empty() {
                pty_events |= PollFlags::OUT;
            }
            let nudge = self.nudge.as_ref().map(|n| n.watch.due());
            let repaint = self.repaint.as_ref().map(Watch::due);
            let pending_resize = self.pending_resize.map(|(_, due)| due);
            let collecting = self.collecting.as_ref().map(Collecting::due);
            let wait_repaint = self
                .clients
                .iter()
                .filter_map(|c| match c.phase {
                    Phase::WaitRepaint {
                        live_start,
                        deadline,
                        ..
                    } if !self
                        .collecting
                        .as_ref()
                        .is_some_and(|col| col.start >= live_start) =>
                    {
                        Some(deadline)
                    }
                    _ => None,
                })
                .min();
            let timeout = [
                self.first_attach,
                self.drain_until,
                nudge,
                repaint,
                pending_resize,
                collecting,
                wait_repaint,
            ]
            .into_iter()
            .flatten()
            .map(|t| t.saturating_duration_since(Instant::now()).as_millis() as u32 + 1)
            .min();

            let mut fds = Vec::with_capacity(self.clients.len() + 3);
            fds.push(PollFd::from_borrowed_fd(self.signals.fd(), PollFlags::IN));
            fds.push(PollFd::new(&self.listener, PollFlags::IN));
            fds.push(PollFd::new(&self.pty, pty_events));
            for client in &self.clients {
                let mut events = PollFlags::empty();
                if !client.paused && !client.eof && !client.closing {
                    events |= PollFlags::IN;
                }
                if client.has_output() {
                    events |= PollFlags::OUT;
                }
                fds.push(PollFd::new(&client.stream, events));
            }
            if sys::poll(&mut fds, timeout).is_err() {
                return true;
            }
            let ready: Vec<PollFlags> = fds.iter().map(|fd| fd.revents()).collect();
            drop(fds);

            if !ready[0].is_empty() {
                self.signals.drain();
                if self.signals.take(signal::SIGTERM) || self.signals.take(signal::SIGINT) {
                    return true;
                }
            }
            // Asked about on every turn, not only when the doorbell rang:
            // it is cheap, and a missed child is a session that never ends.
            if self.status.is_none() {
                if let Ok(Some(status)) = self.child.try_wait() {
                    self.status = Some(status);
                }
            }
            if !ready[1].is_empty() {
                self.accept();
            }
            let bad = PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL;
            if ready[2].intersects(PollFlags::OUT) {
                self.write_input();
            }
            if reading && ready[2].intersects(PollFlags::IN | bad) {
                self.read_pty();
            }
            for (i, events) in ready[3..].iter().enumerate() {
                if events.intersects(PollFlags::IN | bad) {
                    self.read_client(i);
                }
                if events.intersects(PollFlags::OUT) {
                    self.clients[i].flush();
                }
            }
            self.drop_dead();
        }
    }

    /// Release any clients waiting for a same-size nudge to finish so they
    /// start live output after the throwaway narrower repaint.
    fn release_nudge_waiters(&mut self, now: Instant) {
        let live_start = self.ring.total();
        let alt = self.modes.alt_screen();
        let pty_open = self.pty_open;
        for client in &mut self.clients {
            let Phase::WaitNudge {
                replay_start,
                replay_end,
            } = client.phase
            else {
                continue;
            };
            if pty_open && !alt && replay_start < replay_end {
                client.phase = Phase::WaitRepaint {
                    replay_start,
                    replay_end,
                    live_start,
                    deadline: now + WAIT_REPAINT_MAX,
                };
            } else {
                client.pos = replay_start;
                client.phase = Phase::Replay {
                    end: replay_end,
                    // If the program already exited during a nudge, do not skip
                    // its parting output.
                    resume_at: if pty_open { live_start } else { replay_end },
                    filter: Filter::queries(),
                };
            }
        }
    }

    /// Move a repaint along: fire debounced resizes, put the real size back
    /// after a nudge, finalize collected `CSI 3J` repaints, and see whether
    /// the program has finished drawing.
    fn watch_repaint(&mut self) {
        let now = Instant::now();
        if self.pending_resize.is_some_and(|(_, due)| now >= due) {
            if let Some((size, _)) = self.pending_resize.take() {
                self.sync_parking(Some(size));
                if self.nudge.is_some() || !same_cells(Some(size), sys::winsize_of(&self.pty)) {
                    self.resize(size);
                    self.repaint = Some(Watch::new(REPAINT_MIN, REPAINT_MAX));
                }
            }
        }
        if !self.pty_open {
            if let Some(c) = self.collecting.take() {
                if !c.in_sync {
                    let end = self.ring.total();
                    if end > c.start {
                        self.repaints.push_back(RepaintSpan {
                            start: c.start,
                            end,
                        });
                    }
                }
            }
            self.nudge = None;
            self.repaint = None;
            self.pending_resize = None;
            self.release_nudge_waiters(now);
            return;
        }
        if let Some(c) = &self.collecting {
            if now >= c.since + COLLECT_MAX_TIME {
                // Too slow to be a single repaint (e.g. `clear && cmd`): drop
                // collection and let raw bytes flow without further delay.
                self.collecting = None;
            } else if !c.in_sync && now >= c.last_data + COLLECT_QUIET {
                let start = c.start;
                self.collecting = None;
                let end = self.ring.total();
                if end > start {
                    self.repaints.push_back(RepaintSpan { start, end });
                }
            }
        }
        if self.nudge.as_ref().is_some_and(|n| now >= n.watch.due()) {
            if let Some(nudge) = self.nudge.take() {
                // Finalize a completed non-sync nudge repaint (never a partial
                // sync frame) before asking for the real-size repaint.
                if let Some(c) = self.collecting.take() {
                    if !c.in_sync {
                        let end = self.ring.total();
                        if end > c.start {
                            self.repaints.push_back(RepaintSpan {
                                start: c.start,
                                end,
                            });
                        }
                    }
                }
                let _ = sys::set_winsize(&self.pty, nudge.size);
                self.repaint = Some(Watch::new(REPAINT_MIN, REPAINT_MAX));
                self.release_nudge_waiters(now);
            }
        }
        if self.repaint.as_ref().is_some_and(|w| now >= w.due()) {
            self.repaint = None;
        }
    }

    fn drop_dead(&mut self) {
        self.clients.retain(|c| !c.dead);
        self.find_owner();
    }

    /// The size the window has, or will have once a pending resize or nudge is over.
    fn window(&self) -> Option<Winsize> {
        if let Some((size, _)) = self.pending_resize {
            return Some(size);
        }
        match &self.nudge {
            Some(nudge) => Some(nudge.size),
            None => sys::winsize_of(&self.pty),
        }
    }

    fn owner_size(&self) -> Option<Winsize> {
        let owner = self.owner?;
        self.clients
            .iter()
            .find(|c| c.id == owner && c.may_size())
            .and_then(|c| c.size)
    }

    /// Compute the replay range for `self.clients[i]` and put it in the right
    /// streaming phase (`WaitNudge`, `WaitRepaint`, or `Replay`).
    fn begin_stream(&mut self, i: usize, fresh: bool) {
        let dump = self.clients[i].dump;
        let replay = self.clients[i].replay_pref;
        // For interactive attaches, anchor replay before any in-progress
        // `CSI 3J` repaint so we never stream half of it raw or inject
        // `modes.restore()` mid-frame.
        let total = if dump {
            self.ring.total()
        } else {
            self.collecting
                .as_ref()
                .map_or(self.ring.total(), |c| c.start)
        };
        let start = if dump {
            match replay {
                Replay::None => total,
                Replay::Lines(n) => self.ring.lines_back(n),
                Replay::Default => {
                    let want = self
                        .ring
                        .history_start()
                        .max(total.saturating_sub(REPLAY_DEFAULT));
                    self.ring.mark_from(want).unwrap_or(total)
                }
            }
        } else if self.modes.alt_screen() {
            // A full-screen program repaints; old output would only flash by
            // underneath it.
            total
        } else {
            match replay {
                Replay::None => total,
                Replay::Lines(n) => {
                    let cap = u64::from(n)
                        .saturating_mul(1024)
                        .clamp(REPLAY_DEFAULT, REPLAY_LINES_CAP);
                    self.ring
                        .lines_back_bounded(n, self.clear_floor, cap)
                        .min(total)
                }
                Replay::Default => {
                    // If the latest `CSI 3J` repaint is still in the ring and
                    // not followed by more than REPLAY_DEFAULT of extra output,
                    // start right at it so `fill` can trim it cleanly even when
                    // redraw is off.
                    let latest_repaint = self.repaints.back().copied().filter(|s| {
                        s.start >= self.ring.history_start()
                            && s.start >= self.clear_floor
                            && s.end <= total
                            && s.end.saturating_sub(s.start) <= COLLECT_MAX_BYTES
                            && total.saturating_sub(s.end) <= REPLAY_DEFAULT
                    });
                    if let Some(span) = latest_repaint {
                        span.start
                    } else {
                        let want = self
                            .ring
                            .history_start()
                            .max(self.clear_floor)
                            .max(total.saturating_sub(REPLAY_DEFAULT))
                            .min(total);
                        if want == self.clear_floor && want >= self.ring.oldest() {
                            // `clear_floor` is already a token boundary.
                            want
                        } else {
                            self.ring.mark_from(want).unwrap_or(total).min(total)
                        }
                    }
                }
            }
        };
        let client = &mut self.clients[i];
        client.attach_repaint = !dump;
        client.settle = !dump && client.version >= VERSION_SETTLED;
        if !dump && !fresh {
            if self.nudge.is_some() {
                // Do not stream the throwaway `cols - 1` repaint to this
                // client; wait until the real size is restored.
                client.phase = Phase::WaitNudge {
                    replay_start: start,
                    replay_end: total,
                };
                return;
            }
            if start < total && self.repaint.is_some() && !self.modes.alt_screen() {
                // Give the program a brief window to answer SIGWINCH with its
                // own `CSI 3J` repaint before replaying stale history that
                // would be wiped immediately anyway.
                client.phase = Phase::WaitRepaint {
                    replay_start: start,
                    replay_end: total,
                    live_start: total,
                    deadline: Instant::now() + WAIT_REPAINT_MAX,
                };
                return;
            }
        }
        client.pos = start;
        client.phase = Phase::Replay {
            end: total,
            resume_at: total,
            filter: Filter::queries(),
        };
    }

    fn unpark_client(&mut self, i: usize, trigger_redraw: bool) {
        let size = self.clients[i].size;
        let redraw_pref = self.clients[i].redraw_pref;
        self.clients[i].send(ServerMsg::Resumed);
        if trigger_redraw {
            if self.redraw_method(redraw_pref) == Redraw::None {
                if let Some(sz) = size.filter(|s| !same_cells(Some(*s), self.window())) {
                    self.resize(sz);
                }
            } else {
                self.do_redraw(redraw_pref, size);
            }
        }
        self.begin_stream(i, false);
    }

    /// Park non-owner clients whose size differs from the active terminal's,
    /// and unpark any whose size now matches.
    fn sync_parking(&mut self, owner_size: Option<Winsize>) {
        let Some(target) = owner_size
            .filter(valid_size)
            .or_else(|| self.owner_size())
            .or_else(|| self.window().filter(valid_size))
        else {
            return;
        };
        for j in 0..self.clients.len() {
            if Some(self.clients[j].id) == self.owner || !self.clients[j].can_park() {
                continue;
            }
            if !same_cells(self.clients[j].size, Some(target)) {
                if !matches!(self.clients[j].phase, Phase::Parked) {
                    let client = &mut self.clients[j];
                    client.phase = Phase::Parked;
                    client.settle = false;
                    client.attach_repaint = false;
                    client.send(ServerMsg::Parked {
                        rows: target.ws_row,
                        cols: target.ws_col,
                    });
                }
            } else if matches!(self.clients[j].phase, Phase::Parked) {
                self.unpark_client(j, false);
            }
        }
    }

    /// When the terminal whose size the window has goes, the window takes
    /// the size of the one used most recently of those still attached.
    fn find_owner(&mut self) {
        if self
            .clients
            .iter()
            .any(|c| Some(c.id) == self.owner && c.may_size())
        {
            return;
        }
        let next = self
            .clients
            .iter()
            .enumerate()
            .filter(|(_, c)| c.may_size())
            .max_by_key(|(_, c)| c.active)
            .map(|(idx, c)| (idx, c.id, c.size));
        self.owner = next.map(|(_, id, _)| id);
        if let Some((idx, _, Some(size))) = next {
            self.sync_parking(Some(size));
            if matches!(self.clients[idx].phase, Phase::Parked) {
                self.unpark_client(idx, true);
            } else if !same_cells(Some(size), self.window()) {
                self.resize(size);
            }
        }
    }

    /// Handle what clients have sent and prepare what they are owed.
    fn advance_clients(&mut self) {
        if self.input.len() < INPUT_MAX / 2 {
            for client in &mut self.clients {
                client.paused = false;
            }
        }
        for i in 0..self.clients.len() {
            self.handle_frames(i);
        }
        let ground = self.parser.is_ground();
        let now = Instant::now();
        let total = self.ring.total();
        let live_limit = self.collecting.as_ref().map_or(total, |c| c.start);
        let still = self.nudge.is_none()
            && self.repaint.is_none()
            && self.collecting.is_none()
            && self.pending_resize.is_none();
        for client in &mut self.clients {
            // Decide whether a client waiting on an attach repaint can skip
            // redundant history (the program already wiped screen & scrollback)
            // or should proceed with normal history replay.
            if let Phase::WaitRepaint {
                replay_start,
                replay_end,
                live_start,
                deadline,
            } = client.phase
            {
                let fresh_wipe = self
                    .repaints
                    .iter()
                    .copied()
                    .find(|s| s.start >= live_start);
                if let Some(span) = fresh_wipe {
                    // Program cleared scrollback itself; skip stale replay and
                    // land straight on the new (trimmed) repaint.
                    client.pos = span.start;
                    client.phase = Phase::Replay {
                        end: span.start,
                        resume_at: span.start,
                        filter: Filter::queries(),
                    };
                } else {
                    let collecting_fresh = self
                        .collecting
                        .as_ref()
                        .is_some_and(|c| c.start >= live_start);
                    if !collecting_fresh
                        && (!self.pty_open || now >= deadline || self.repaint.is_none())
                    {
                        client.pos = replay_start;
                        client.phase = Phase::Replay {
                            end: replay_end,
                            resume_at: live_start,
                            filter: Filter::queries(),
                        };
                    }
                }
            }
            // Prepare and write in turns until the client is caught up or
            // its socket is full; stopping earlier would leave it waiting
            // for an event that is not coming.
            loop {
                client.fill(&self.ring, &self.modes, ground, live_limit, &self.repaints);
                if !client.has_output() {
                    break;
                }
                client.flush();
                if client.has_output() || client.dead {
                    break;
                }
            }
            // The program has drawn, and the terminal has been sent it all.
            if still && matches!(client.phase, Phase::Live) && client.pos >= total {
                client.attach_repaint = false;
                if client.settle {
                    client.settle = false;
                    client.send(ServerMsg::Settled);
                    client.flush();
                }
            }
            if client.closing && !client.has_output() {
                client.dead = true;
            }
        }
        self.drop_dead();
    }

    fn update_attached_bit(&mut self) {
        let attached = self.clients.iter().any(|c| c.attached() && !c.readonly);
        if attached != self.attached_bit {
            self.session.set_attached(attached);
            self.attached_bit = attached;
        }
    }

    /// The session is over when the pty has closed, the program has been
    /// reaped, and attached clients have read what there was to read.
    fn finished(&mut self) -> bool {
        if self.pty_open || self.status.is_none() {
            return false;
        }
        let total = self.ring.total();
        let caught_up = |c: &Client| {
            !c.attached() || matches!(c.phase, Phase::Parked) || (c.pos >= total && !c.has_output())
        };
        let until = *self
            .drain_until
            .get_or_insert_with(|| Instant::now() + DRAIN);
        self.clients.iter().all(caught_up) || Instant::now() >= until
    }

    fn accept(&mut self) {
        while let Ok((stream, _)) = self.listener.accept() {
            if self.clients.len() >= MAX_CLIENTS || !sys::peer_is_us(&stream) {
                continue;
            }
            if stream.set_nonblocking(true).is_ok() {
                self.next_id += 1;
                self.clients.push(Client::new(self.next_id, stream));
            }
        }
    }

    fn read_pty(&mut self) {
        let mut buf = [0u8; 8192];
        match rustix::io::read(&self.pty, &mut buf) {
            Ok(0) => self.pty_open = false,
            Ok(n) => self.on_output(&buf[..n]),
            Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => {}
            // Linux reports the end of a pty as an I/O error.
            Err(_) => self.pty_open = false,
        }
    }

    fn on_output(&mut self, data: &[u8]) {
        let base = self.ring.total();
        let now = Instant::now();
        debug_assert_eq!(self.parsed + self.parser.pending() as u64, base);
        self.ring.push(data);

        let Master {
            parser,
            modes,
            parsed,
            clear_floor,
            sync_open,
            wipe_prefix_start,
            collecting,
            repaints,
            ..
        } = self;
        let mut at = *parsed;
        let mut cut = None;
        parser.feed(data, |token| {
            let tok_start = at;
            let tok_end = at + token.raw().len() as u64;
            modes.apply(&token);

            if let Token::Esc {
                inter: [],
                fin: b'c',
                ..
            } = token
            {
                *sync_open = false;
                if !modes.alt_screen() {
                    *clear_floor = (*clear_floor).max(tok_start);
                }
            }

            if let Token::Csi(csi) = token {
                if csi.private == b'?' && csi.inter == 0 && csi.fin == b'h' {
                    if csi.params().any(|p| p == 2026) {
                        *sync_open = true;
                        // `agy` sends `2J 3J H` immediately before `?2026h`.
                        if let Some(c) = collecting.as_mut() {
                            if wipe_prefix_start.is_some() {
                                c.in_sync = true;
                            }
                        }
                    }
                } else if csi.private == b'?'
                    && csi.inter == 0
                    && csi.fin == b'l'
                    && csi.params().any(|p| p == 2026)
                {
                    *sync_open = false;
                    if collecting.as_ref().is_some_and(|c| c.in_sync) {
                        if let Some(c) = collecting.take() {
                            if tok_end > c.start {
                                repaints.push_back(RepaintSpan {
                                    start: c.start,
                                    end: tok_end,
                                });
                            }
                        }
                    }
                }
            }

            if modes.alt_screen() {
                *collecting = None;
            } else if repaint::is_erase_scrollback(&token) {
                // Only include an earlier wipe header if no live client could
                // already have consumed past it (i.e. it arrived in this read).
                let span_start = wipe_prefix_start
                    .filter(|&p| p >= base)
                    .unwrap_or(tok_start);
                match collecting.as_mut() {
                    // Already inside a synchronized repaint: keep its original
                    // start (`?2026h`) and `clear_floor` since `trim()` slices
                    // from the last `3J`.
                    Some(prev) if prev.in_sync => {
                        prev.last_data = now;
                    }
                    Some(prev) => {
                        *clear_floor = (*clear_floor).max(span_start);
                        let prev_start = prev.start;
                        if span_start > prev_start {
                            repaints.push_back(RepaintSpan {
                                start: prev_start,
                                end: span_start,
                            });
                        }
                        *collecting = Some(Collecting {
                            start: span_start,
                            in_sync: *sync_open,
                            since: now,
                            last_data: now,
                        });
                    }
                    None => {
                        *clear_floor = (*clear_floor).max(span_start);
                        *collecting = Some(Collecting {
                            start: span_start,
                            in_sync: *sync_open,
                            since: now,
                            last_data: now,
                        });
                    }
                }
            }

            if repaint::is_wipe_header(&token) {
                if wipe_prefix_start.is_none_or(|p| p < base) {
                    *wipe_prefix_start = Some(tok_start);
                }
            } else {
                *wipe_prefix_start = None;
            }

            if let Token::Text(text) = token {
                if let Some(i) = text.iter().rposition(|&b| b == b'\n') {
                    cut = Some(at + i as u64 + 1);
                }
            }
            at = tok_end;
        });
        *parsed = at;
        if let Some(c) = self.collecting.as_mut() {
            c.last_data = now;
            if self.ring.total().saturating_sub(c.start) > COLLECT_MAX_BYTES {
                self.collecting = None;
            }
        }
        let oldest = self.ring.oldest();
        while self.repaints.front().is_some_and(|s| s.start < oldest) {
            self.repaints.pop_front();
        }
        if let Some(cut) = cut {
            self.ring.mark(cut);
        }
        if self.parser.is_ground() {
            self.ring.mark(self.ring.total());
        }

        if let Some(nudge) = self.nudge.as_mut() {
            nudge.watch.heard = Some(now);
        }
        if let Some(repaint) = self.repaint.as_mut() {
            repaint.heard = Some(now);
        }
        if let Some(log) = self.log.as_mut() {
            if !log.append(&self.session, data) {
                // A full disk costs the log, not the session.
                self.log = None;
            }
        }
    }

    fn write_input(&mut self) {
        while !self.input.is_empty() {
            let (front, _) = self.input.as_slices();
            match rustix::io::write(&self.pty, front) {
                Ok(0) => return,
                Ok(n) => {
                    self.input.drain(..n);
                }
                Err(rustix::io::Errno::AGAIN) => return,
                Err(rustix::io::Errno::INTR) => {}
                Err(_) => {
                    // The program is not there to read it.
                    self.input.clear();
                    return;
                }
            }
        }
    }

    fn read_client(&mut self, i: usize) {
        let client = &mut self.clients[i];
        let mut buf = [0u8; 8192];
        match client.stream.read(&mut buf) {
            Ok(0) => client.eof = true,
            Ok(n) => client.decoder.extend(&buf[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => client.dead = true,
        }
    }

    fn handle_frames(&mut self, i: usize) {
        loop {
            let client = &mut self.clients[i];
            if client.paused || client.closing || client.dead {
                return;
            }
            let cmd = match client.decoder.next() {
                Ok(None) => {
                    // Nothing more will come; a partial frame is abandoned.
                    client.dead |= client.eof;
                    return;
                }
                Err(e) => Cmd::Bad(e.to_string()),
                Ok(Some(frame)) => match ClientMsg::decode(&frame) {
                    Err(e) => Cmd::Bad(e.to_string()),
                    Ok(msg) if !client.greeted && !matches!(msg, ClientMsg::Hello { .. }) => {
                        Cmd::Bad("expected a greeting".into())
                    }
                    Ok(ClientMsg::Input(data)) => {
                        if client.readonly {
                            continue;
                        }
                        let scan = input::scan(data);
                        if matches!(client.phase, Phase::Parked) {
                            if scan.active {
                                Cmd::TakeOver
                            } else {
                                continue;
                            }
                        } else {
                            // A terminal that does not own the window must not
                            // forward query replies, focus-out, or passive hover.
                            let mut kept = 0;
                            if self.owner != Some(client.id) {
                                for cut in &scan.non_owner_drop {
                                    self.input.extend(&data[kept..cut.start]);
                                    kept = cut.end;
                                }
                            }
                            self.input.extend(&data[kept..]);
                            client.paused = self.input.len() >= INPUT_MAX;
                            if scan.active {
                                client.active = Instant::now();
                            }
                            if !scan.active || self.owner == Some(client.id) {
                                continue;
                            }
                            Cmd::Active
                        }
                    }
                    Ok(ClientMsg::Hello { version }) => Cmd::Hello(version),
                    Ok(ClientMsg::Attach(attach)) => Cmd::Attach(attach),
                    Ok(ClientMsg::Detach) => Cmd::Detach,
                    Ok(ClientMsg::Resize {
                        rows,
                        cols,
                        xpixel,
                        ypixel,
                    }) => Cmd::Resize(Winsize {
                        ws_row: rows,
                        ws_col: cols,
                        ws_xpixel: xpixel,
                        ws_ypixel: ypixel,
                    }),
                    Ok(ClientMsg::Redraw { method, rows, cols }) => Cmd::Redraw(method, rows, cols),
                    Ok(ClientMsg::Signal(sig)) => Cmd::Signal(sig),
                    Ok(ClientMsg::Clear) => Cmd::Clear,
                    Ok(ClientMsg::Rename(name)) => {
                        use std::os::unix::ffi::OsStrExt;
                        Cmd::Rename(std::ffi::OsStr::from_bytes(name).to_owned())
                    }
                    Ok(ClientMsg::TakeOver) => Cmd::TakeOver,
                },
            };
            self.apply(i, cmd);
        }
    }

    fn apply(&mut self, i: usize, cmd: Cmd) {
        match cmd {
            Cmd::Hello(version) => {
                let client = &mut self.clients[i];
                client.greeted = true;
                client.version = version;
                client.send(ServerMsg::HelloAck {
                    version: VERSION,
                    session: self.info.id,
                });
            }
            Cmd::Attach(attach) => {
                let size = Winsize {
                    ws_row: attach.rows,
                    ws_col: attach.cols,
                    ws_xpixel: attach.xpixel,
                    ws_ypixel: attach.ypixel,
                };
                let valid = Some(size).filter(valid_size);
                let client = &mut self.clients[i];
                client.readonly = attach.readonly;
                client.dump = attach.dump;
                client.full = attach.full;
                client.replay_pref = attach.replay;
                client.redraw_pref = attach.redraw;
                client.size = valid;
                client.active = Instant::now();
                let client_id = client.id;
                if attach.dump {
                    self.begin_stream(i, false);
                    return;
                }
                if !attach.readonly && valid.is_some() {
                    self.owner = Some(client_id);
                    // Park mismatched terminals before resizing the pty so they
                    // never receive output formatted for the new size.
                    self.sync_parking(valid);
                }
                // The creator of a session, attaching while the program's
                // output is held for it, sees all of it; nothing to repaint.
                let fresh = !attach.readonly && self.first_attach.take().is_some();
                if fresh {
                    self.resize(size);
                } else if attach.readonly {
                    // A watcher does not get to set the size, or to type a
                    // ^L, but the program can still be made to repaint.
                    if self.redraw_method(attach.redraw) == Redraw::Winch {
                        self.do_redraw(Redraw::Winch, None);
                    }
                } else {
                    self.do_redraw(attach.redraw, valid);
                }
                self.begin_stream(i, fresh);
            }
            Cmd::Detach => {
                let client = &mut self.clients[i];
                client.phase = Phase::Idle;
                client.settle = false;
                client.attach_repaint = false;
                self.find_owner();
            }
            Cmd::Resize(size) => {
                let client = &mut self.clients[i];
                if client.readonly || !valid_size(&size) {
                    return;
                }
                client.size = Some(size);
                // Only the terminal in use sets the size; the others are
                // remembered for when they are used. Coalesce rapid live
                // resizes (window drag, mobile keyboard) to avoid repaint storms.
                let is_owner = client.attached() && self.owner.is_none_or(|id| id == client.id);
                if is_owner {
                    self.owner = Some(client.id);
                    if !same_cells(Some(size), self.window()) || self.pending_resize.is_some() {
                        self.pending_resize = Some((size, Instant::now() + RESIZE_DEBOUNCE));
                    } else {
                        self.sync_parking(Some(size));
                    }
                } else if self.pending_resize.is_none() {
                    self.sync_parking(None);
                }
            }
            Cmd::Active => {
                let client = &self.clients[i];
                if client.may_size() {
                    self.owner = Some(client.id);
                    if let Some(size) = client.size {
                        self.sync_parking(Some(size));
                        if !same_cells(Some(size), self.window()) {
                            if self.repaint.is_some()
                                || self.nudge.is_some()
                                || self.pending_resize.is_some()
                            {
                                self.pending_resize =
                                    Some((size, Instant::now() + RESIZE_DEBOUNCE));
                            } else {
                                self.resize(size);
                            }
                        }
                    }
                }
            }
            Cmd::TakeOver => {
                if !self.clients[i].may_size() {
                    return;
                }
                let Some(size) = self.clients[i].size else {
                    return;
                };
                let was_parked = matches!(self.clients[i].phase, Phase::Parked);
                self.clients[i].active = Instant::now();
                self.owner = Some(self.clients[i].id);
                self.sync_parking(Some(size));
                if was_parked {
                    self.unpark_client(i, true);
                } else if !same_cells(Some(size), self.window()) {
                    if self.repaint.is_some()
                        || self.nudge.is_some()
                        || self.pending_resize.is_some()
                    {
                        self.pending_resize = Some((size, Instant::now() + RESIZE_DEBOUNCE));
                    } else {
                        self.resize(size);
                    }
                }
            }
            Cmd::Redraw(method, rows, cols) => {
                if !self.clients[i].readonly {
                    let size = Winsize {
                        ws_row: rows,
                        ws_col: cols,
                        ws_xpixel: 0,
                        ws_ypixel: 0,
                    };
                    self.do_redraw(method, Some(size));
                }
            }
            Cmd::Signal(number) => {
                if let Some(sig) = sys::signal_from_number(number) {
                    let _ = sys::signal_foreground(self.pty.as_fd(), sys::pid_of(&self.child), sig);
                }
            }
            Cmd::Clear => {
                self.ring.clear_history();
                self.clear_floor = self.ring.total();
                self.repaints.clear();
                self.collecting = None;
                if let Some(log) = self.log.as_mut() {
                    log.truncate();
                }
                self.clients[i].send(ServerMsg::Ack);
            }
            Cmd::Rename(name) => {
                let renamed = match self.session.lock() {
                    Ok(_lock) => self.session.rename(&name),
                    Err(e) => Err(sys::describe(&e)),
                };
                match renamed {
                    Ok(()) => {
                        let _ = self.info.write(&self.session);
                        self.clients[i].send(ServerMsg::Ack);
                    }
                    Err(why) => self.clients[i].send(ServerMsg::Error(&why)),
                }
            }
            Cmd::Bad(why) => {
                let client = &mut self.clients[i];
                client.send(ServerMsg::Error(&why));
                client.closing = true;
            }
        }
    }

    /// Set the window size. A real change makes the kernel send SIGWINCH.
    fn resize(&mut self, size: Winsize) {
        if size.ws_row > 0 && size.ws_col > 0 {
            // A size asked for outright replaces one still to be put back.
            self.pending_resize = None;
            let had_nudge = self.nudge.take().is_some();
            if had_nudge {
                self.release_nudge_waiters(Instant::now());
            }
            let _ = sys::set_winsize(&self.pty, size);
        }
    }

    fn redraw_method(&self, method: Redraw) -> Redraw {
        if method == Redraw::Unspec {
            self.redraw
        } else {
            method
        }
    }

    /// Get the program to repaint for a terminal that has just attached, at
    /// `size`, or at the size it has when that is not given.
    fn do_redraw(&mut self, method: Redraw, size: Option<Winsize>) {
        let method = self.redraw_method(method);
        if method == Redraw::None {
            return;
        }
        let settled = self.window().filter(valid_size);
        let Some(size) = size.filter(valid_size).or(settled) else {
            return;
        };
        let same = same_cells(settled, Some(size));
        match method {
            Redraw::None => {}
            Redraw::CtrlL => {
                self.resize(size);
                if sys::pty_is_cbreak(&self.pty) {
                    self.input.push_back(0x0c);
                }
                self.repaint = Some(Watch::new(REPAINT_MIN, REPAINT_MAX));
            }
            // A different size is a window change already.
            Redraw::Winch | Redraw::Unspec if !same => {
                self.resize(size);
                self.repaint = Some(Watch::new(REPAINT_MIN, REPAINT_MAX));
            }
            Redraw::Winch | Redraw::Unspec => {
                self.pending_resize = None;
                let narrower = Winsize {
                    ws_col: if size.ws_col > 1 {
                        size.ws_col - 1
                    } else {
                        size.ws_col + 1
                    },
                    ..size
                };
                let _ = sys::set_winsize(&self.pty, narrower);
                self.repaint = None;
                self.nudge = Some(Nudge {
                    size,
                    watch: Watch::new(NUDGE_MIN, NUDGE_MAX),
                });
            }
        }
    }

    /// Say goodbye, record how it ended, and remove the socket.
    fn finish(mut self, killed: bool) -> i32 {
        let exit = self
            .status
            .filter(|_| !killed)
            .map(|status| match status.signal() {
                Some(sig) => Exit::Signal(sig as u8),
                None => Exit::Code(status.code().unwrap_or(1) as u8),
            });
        for client in &mut self.clients {
            if !client.greeted {
                continue;
            }
            if let Some(exit) = exit {
                client.send(ServerMsg::Exit(exit));
            }
            // One last blocking push, briefly; the client may be gone.
            let _ = client.stream.set_nonblocking(false);
            let _ = client
                .stream
                .set_write_timeout(Some(Duration::from_millis(500)));
            let _ = client.stream.write_all(&client.out[client.out_at..]);
        }

        let now = unix_now();
        if let Some(log) = self.log.as_mut() {
            let marker = format!(
                "\r\n[{}: session '{}' ended after {}]\r\n",
                self.cfg.names.progname,
                self.session.name(),
                format_age(now.saturating_sub(self.info.started))
            );
            log.append(&self.session, marker.as_bytes());
        }
        self.info.ended = Some(now);
        match exit {
            Some(Exit::Code(code)) => self.info.exit = Some(code),
            Some(Exit::Signal(sig)) => self.info.signal = Some(sig),
            None => {}
        }
        let _ = self.info.write(&self.session);
        if let Ok(_lock) = self.session.lock() {
            self.session.remove_socket(self.sock_id);
        }
        match exit {
            Some(Exit::Code(code)) => i32::from(code),
            _ => 1,
        }
    }
}
