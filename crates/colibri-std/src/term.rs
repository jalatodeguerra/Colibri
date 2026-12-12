//! `term`: the terminal. Whether standard input and output are one, its size, raw mode, and the
//! keys, pastes, focus changes and resizes that arrive from it as events.
//!
//! Input is the process's standard input, read by the one reader thread that `io.read_line`
//! uses (see `io`): `read_event` takes bytes from the same buffer, decodes them
//! ([`decode`]), and suspends only the coroutine that calls it. Nothing here starts a second
//! reader of descriptor 0. Raw mode, the sequences that switch the terminal's reporting on and
//! off, and what undoes them are the process's state: [`Mode`].
//!
//! The mode is given back when the last guard is let go of or `restore`d, when the program
//! ends (`exit`, and `main` returning: an `atexit` hook, and [`restore_terminal`] for a host
//! that ends the process another way), and, where this process owns its termination signals
//! (`colibri run`: see `signals`), before a SIGTERM, SIGHUP or SIGINT that ends it.

mod decode;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as sys;
#[cfg(windows)]
use windows as sys;

use std::any::TypeId;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, Once, PoisonError};
use std::time::{Duration, Instant};

use colibri_runtime::{
    Callback, Cap, Ctx, EnumVariantDesc, Error, FromColibri, HostType, IntoColibri, TypeBuilder,
    TypeDesc, TypeRegistry, TypedError, Value, Vm,
};

use crate::errors::error_kind;
use crate::feed::{self, Fail, Step};
use crate::io::{InputPause, Want, pause_input, process_input};
use crate::needs;
use decode::{Event, Key, KeyCode, Next, Reply, decode_with};

error_kind!(
    "term",
    /// Why a `term` function failed (`term.Error.NotATerminal`).
    Kind {
        /// Standard input (or, for `size`, every standard stream) is not a terminal.
        NotATerminal,
        /// Standard input ended: nothing more will come.
        EndOfInput,
        /// A toggle was asked for while the terminal is not in raw mode.
        NotRaw,
        Other,
    }
);

/// How long a lone `Esc` waits for the rest of a sequence that may follow it. A terminal sends
/// a sequence in one write, so it arrives together or within a few milliseconds; a person
/// cannot press a second key that fast.
const ESC_WAIT: Duration = Duration::from_millis(50);

/// One of the three standard streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stream {
    Stdin,
    Stdout,
    Stderr,
}

impl IntoColibri for Stream {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        reg.define_enum_of(
            TypeId::of::<Stream>(),
            "Stream",
            &["Stdin", "Stdout", "Stderr"],
        )
    }

    fn into_colibri(self, cx: &mut Ctx<'_>) -> Value {
        cx.new_variant_of(TypeId::of::<Stream>(), "Stream", self as u32)
    }
}

impl FromColibri for Stream {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        <Self as IntoColibri>::ty(reg)
    }

    fn from_colibri(value: &Value, _cx: &mut Ctx<'_>) -> Result<Self, Error> {
        match value.variant_index() {
            Some(0) => Ok(Stream::Stdin),
            Some(1) => Ok(Stream::Stdout),
            Some(2) => Ok(Stream::Stderr),
            _ => Err(Error::Convert("expected a `Stream` value".to_string())),
        }
    }
}

/// The variants of `KeyCode`, in the order of the interface: a name and the payload it has.
fn key_code_variants(reg: &mut TypeRegistry) -> Vec<EnumVariantDesc> {
    let mut v = vec![EnumVariantDesc::positional(
        "Char",
        vec![<char as IntoColibri>::ty(reg)],
    )];
    for name in [
        "Enter",
        "Tab",
        "Backspace",
        "Esc",
        "Up",
        "Down",
        "Left",
        "Right",
        "Home",
        "End",
        "PageUp",
        "PageDown",
        "Insert",
        "Delete",
    ] {
        v.push(EnumVariantDesc::unit(name));
    }
    v.push(EnumVariantDesc::positional(
        "F",
        vec![<i64 as IntoColibri>::ty(reg)],
    ));
    v
}

impl IntoColibri for KeyCode {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        let variants = key_code_variants(reg);
        reg.define_data_enum_of(TypeId::of::<KeyCode>(), "KeyCode", variants)
    }

    fn into_colibri(self, cx: &mut Ctx<'_>) -> Value {
        let (index, payload) = match self {
            KeyCode::Char(c) => (0, vec![c.into_colibri(cx)]),
            KeyCode::Enter => (1, Vec::new()),
            KeyCode::Tab => (2, Vec::new()),
            KeyCode::Backspace => (3, Vec::new()),
            KeyCode::Esc => (4, Vec::new()),
            KeyCode::Up => (5, Vec::new()),
            KeyCode::Down => (6, Vec::new()),
            KeyCode::Left => (7, Vec::new()),
            KeyCode::Right => (8, Vec::new()),
            KeyCode::Home => (9, Vec::new()),
            KeyCode::End => (10, Vec::new()),
            KeyCode::PageUp => (11, Vec::new()),
            KeyCode::PageDown => (12, Vec::new()),
            KeyCode::Insert => (13, Vec::new()),
            KeyCode::Delete => (14, Vec::new()),
            KeyCode::F(n) => (15, vec![n.into_colibri(cx)]),
        };
        cx.new_variant_payload_of(TypeId::of::<KeyCode>(), "KeyCode", index, payload)
    }
}

impl IntoColibri for Key {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        let code = <KeyCode as IntoColibri>::ty(reg);
        let flag = <bool as IntoColibri>::ty(reg);
        reg.define_struct_of(
            TypeId::of::<Key>(),
            "Key",
            vec![
                ("code", code),
                ("shift", flag.clone()),
                ("alt", flag.clone()),
                ("ctrl", flag),
            ],
        )
    }

    fn into_colibri(self, cx: &mut Ctx<'_>) -> Value {
        let fields = vec![
            self.code.into_colibri(cx),
            self.shift.into_colibri(cx),
            self.alt.into_colibri(cx),
            self.ctrl.into_colibri(cx),
        ];
        cx.new_struct_of(TypeId::of::<Key>(), "Key", fields)
    }
}

impl IntoColibri for Reply {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        let text = <String as IntoColibri>::ty(reg);
        let int = <i64 as IntoColibri>::ty(reg);
        let ints = <Vec<i64> as IntoColibri>::ty(reg);
        reg.define_data_enum_of(
            TypeId::of::<Reply>(),
            "Reply",
            vec![
                EnumVariantDesc::positional("Mode", vec![int.clone(), int.clone()]),
                EnumVariantDesc::positional("KittyFlags", vec![int.clone()]),
                EnumVariantDesc::positional("DeviceAttributes", vec![ints]),
                EnumVariantDesc::positional("CursorPosition", vec![int.clone(), int.clone()]),
                EnumVariantDesc::positional("Osc", vec![int, text.clone()]),
                EnumVariantDesc::positional("Other", vec![text]),
            ],
        )
    }

    fn into_colibri(self, cx: &mut Ctx<'_>) -> Value {
        let (index, payload) = match self {
            Reply::Mode(mode, value) => (0, vec![mode.into_colibri(cx), value.into_colibri(cx)]),
            Reply::KittyFlags(flags) => (1, vec![flags.into_colibri(cx)]),
            Reply::DeviceAttributes(list) => (2, vec![list.into_colibri(cx)]),
            Reply::CursorPosition(row, col) => {
                (3, vec![row.into_colibri(cx), col.into_colibri(cx)])
            }
            Reply::Osc(code, text) => (4, vec![code.into_colibri(cx), text.into_colibri(cx)]),
            Reply::Other(text) => (5, vec![text.into_colibri(cx)]),
        };
        cx.new_variant_payload_of(TypeId::of::<Reply>(), "Reply", index, payload)
    }
}

impl IntoColibri for Event {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        let key = <Key as IntoColibri>::ty(reg);
        let reply = <Reply as IntoColibri>::ty(reg);
        let text = <String as IntoColibri>::ty(reg);
        let int = <i64 as IntoColibri>::ty(reg);
        let flag = <bool as IntoColibri>::ty(reg);
        reg.define_data_enum_of(
            TypeId::of::<Event>(),
            "Event",
            vec![
                EnumVariantDesc::positional("Key", vec![key]),
                EnumVariantDesc::positional("Paste", vec![text]),
                EnumVariantDesc::positional("Resize", vec![int.clone(), int]),
                EnumVariantDesc::positional("Focus", vec![flag]),
                EnumVariantDesc::positional("Reply", vec![reply]),
                EnumVariantDesc::unit("Resumed"),
            ],
        )
    }

    fn into_colibri(self, cx: &mut Ctx<'_>) -> Value {
        let (index, payload) = match self {
            Event::Key(key) => (0, vec![key.into_colibri(cx)]),
            Event::Paste(text) => (1, vec![text.into_colibri(cx)]),
            Event::Resize(cols, rows) => (2, vec![cols.into_colibri(cx), rows.into_colibri(cx)]),
            Event::Focus(gained) => (3, vec![gained.into_colibri(cx)]),
            Event::Reply(reply) => (4, vec![reply.into_colibri(cx)]),
            Event::Resumed => (5, Vec::new()),
        };
        cx.new_variant_payload_of(TypeId::of::<Event>(), "Event", index, payload)
    }
}

// --- the mode ---------------------------------------------------------------------------------

/// What this process has changed in the terminal.
struct Mode {
    /// How many guards hold raw mode; the one that brings it to 0 gives the mode back.
    depth: usize,
    /// Changes when the mode is given back whatever the guards say, so that a guard that is let
    /// go of later does not undo a mode that a later `raw()` set.
    epoch: u64,
    saved: Option<sys::Saved>,
    /// Whether this holds a watch on resizes (see `sys::watch_resizes`).
    watching: bool,
    paste: bool,
    focus: bool,
    kitty: bool,
    /// How many things have given the terminal back for a while (a `hand_over`, a stop): while
    /// it is more than 0 the mode and the switches are off, though the flags above say what
    /// the program wants, and they are taken again when it is 0.
    away: usize,
    /// Whether this holds a watch on SIGTSTP and SIGCONT (see `sys::watch_job_control`).
    job: bool,
    /// The terminal was given back for a stop (SIGTSTP) and not taken again yet.
    stopped: bool,
    /// The size of the terminal when it was stopped.
    stop_size: Option<(u32, u32)>,
    /// How many stops the thread of the signals has seen (given back for or not).
    #[cfg(unix)]
    stops: u64,
    /// A `suspend` waits for the continue of the stop it asked for: the number of stops seen
    /// when it asked. Only a continue after a later stop is its own: that one goes to it, and
    /// is no `Event.Resumed`.
    #[cfg(unix)]
    suspending: Option<u64>,
    /// How many times the wait of a `suspend` ended: its continue came (in the foreground or
    /// not), or the mode was given back for good meanwhile.
    #[cfg(unix)]
    suspends_over: u64,
    /// Whether the process was in the foreground when the wait of the last `suspend` ended.
    #[cfg(unix)]
    suspend_front: bool,
}

impl Mode {
    const fn new() -> Mode {
        Mode {
            depth: 0,
            epoch: 0,
            saved: None,
            watching: false,
            paste: false,
            focus: false,
            kitty: false,
            away: 0,
            job: false,
            stopped: false,
            stop_size: None,
            #[cfg(unix)]
            stops: 0,
            #[cfg(unix)]
            suspending: None,
            #[cfg(unix)]
            suspends_over: 0,
            #[cfg(unix)]
            suspend_front: true,
        }
    }
}

static MODE: Mutex<Mode> = Mutex::new(Mode::new());

/// The lock of the mode. SIGTSTP is held back on the thread while it holds the lock (or waits
/// for it): its handler waits for the thread of the signals to give the terminal back, which
/// takes the lock, so it must not run on the thread that holds it. A stop that comes meanwhile
/// goes to another thread, or waits until the lock is let go of: it is not lost.
struct ModeGuard {
    // Dropped in this order: the lock first, then the signal may come.
    guard: MutexGuard<'static, Mode>,
    _stops: sys::StopsHeldBack,
}

fn mode() -> ModeGuard {
    let stops = sys::hold_back_stops();
    let guard = MODE.lock().unwrap_or_else(PoisonError::into_inner);
    ModeGuard {
        guard,
        _stops: stops,
    }
}

impl std::ops::Deref for ModeGuard {
    type Target = Mode;

    fn deref(&self) -> &Mode {
        &self.guard
    }
}

impl std::ops::DerefMut for ModeGuard {
    fn deref_mut(&mut self) -> &mut Mode {
        &mut self.guard
    }
}

/// The sequences that switch reporting on and off.
const PASTE_ON: &[u8] = b"\x1b[?2004h";
const PASTE_OFF: &[u8] = b"\x1b[?2004l";
const FOCUS_ON: &[u8] = b"\x1b[?1004h";
const FOCUS_OFF: &[u8] = b"\x1b[?1004l";
/// Pushes the Kitty keyboard protocol's flags: 1, "disambiguate escape codes".
const KITTY_ON: &[u8] = b"\x1b[>1u";
/// Pops them: the flags the terminal had before are back.
const KITTY_OFF: &[u8] = b"\x1b[<u";

impl Mode {
    /// The sequences that put the switches that are on back, and the ones that take them off.
    fn switches(&self, on: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if self.paste {
            out.extend_from_slice(if on { PASTE_ON } else { PASTE_OFF });
        }
        if self.focus {
            out.extend_from_slice(if on { FOCUS_ON } else { FOCUS_OFF });
        }
        if self.kitty {
            out.extend_from_slice(if on { KITTY_ON } else { KITTY_OFF });
        }
        out
    }

    /// Gives the terminal back as it was before raw mode, for a while: the flags stay, so that
    /// [`Mode::take_back`] puts everything as the program has it.
    fn give_back(&mut self) {
        let mut off = Vec::new();
        // The reverse of the order they were switched on in.
        if self.kitty {
            off.extend_from_slice(KITTY_OFF);
        }
        if self.focus {
            off.extend_from_slice(FOCUS_OFF);
        }
        if self.paste {
            off.extend_from_slice(PASTE_OFF);
        }
        if !off.is_empty() {
            let _ = sys::write_tty(&off);
        }
        if let Some(saved) = &self.saved {
            sys::restore(saved);
        }
    }

    /// Raw mode and the switches again. The mode that was saved at the first `raw()` stays the
    /// one to give back at the end: what a program that had the terminal meanwhile left is not.
    fn take_back(&mut self) {
        // A terminal that is gone is not an error worth anything.
        let _again = sys::enter_raw();
        let on = self.switches(true);
        if !on.is_empty() {
            let _ = sys::write_tty(&on);
        }
    }

    /// Switches off what was switched on and gives the terminal its mode back.
    fn finish(&mut self) {
        // The terminal was given back already (`give_back`) and is not the program's now: it is
        // a program's that `hand_over` runs, or this one was stopped and continued in the
        // background, where a change of the mode would stop it again (SIGTTOU) on its way out.
        // Nothing is written or set again: what was switched on is off, and the mode is the
        // saved one.
        let given_back = std::mem::take(&mut self.away) > 0;
        self.stopped = false;
        self.stop_size = None;
        // A `suspend` that waits has no terminal to take again: it goes on.
        #[cfg(unix)]
        if self.suspending.take().is_some() {
            self.suspends_over += 1;
            self.suspend_front = sys::in_foreground();
        }
        if std::mem::take(&mut self.job) {
            sys::unwatch_job_control();
        }
        if given_back {
            self.kitty = false;
            self.focus = false;
            self.paste = false;
            self.saved = None;
            if std::mem::take(&mut self.watching) {
                sys::unwatch_resizes();
            }
            return;
        }
        let mut off = Vec::new();
        if std::mem::take(&mut self.kitty) {
            off.extend_from_slice(KITTY_OFF);
        }
        if std::mem::take(&mut self.focus) {
            off.extend_from_slice(FOCUS_OFF);
        }
        if std::mem::take(&mut self.paste) {
            off.extend_from_slice(PASTE_OFF);
        }
        if !off.is_empty() {
            let _ = sys::write_tty(&off);
        }
        if let Some(saved) = self.saved.take() {
            sys::restore(&saved);
        }
        if std::mem::take(&mut self.watching) {
            sys::unwatch_resizes();
        }
    }
}

/// Gives the terminal back as it was before `raw`, whatever guards are alive: for the end of the
/// program, a signal that ends it and a host that ends the process without running the
/// script's `Drop`s. Does nothing when raw mode is not on.
pub fn restore_terminal() {
    let mut m = mode();
    if m.depth > 0 || m.saved.is_some() {
        m.depth = 0;
        m.epoch += 1;
        m.finish();
    }
}

extern "C" fn at_exit() {
    restore_terminal();
}

/// Hooks that give the mode back when the process ends, installed with the first raw mode.
fn install_hooks() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        sys::at_exit(at_exit);
        // `colibri run` owns its termination signals: a SIGTERM, SIGHUP or SIGINT that ends it
        // gives the terminal back first. A host keeps its signals, and its own hooks.
        if crate::signals::owned() {
            crate::signals::ensure_installed();
            crate::signals::ensure_hangup();
        }
    });
}

/// Raw mode on, for one more guard. Returns the epoch the guard belongs to.
fn enter() -> Result<u64, TypedError> {
    if !sys::is_tty(Stream::Stdin) {
        return Err(
            Kind::NotATerminal.error("cannot use raw mode: standard input is not a terminal")
        );
    }
    // Before the mode changes, and never with `MODE` held (the signal thread takes it to give
    // the mode back). The mode is then changed under one hold of the lock: a second `raw()`
    // that came in between would find depth 0 and save the raw mode as the one to give back.
    install_hooks();
    let mut m = mode();
    if m.depth == 0 {
        let saved = sys::enter_raw().map_err(|e| {
            Kind::Other.error(format!(
                "cannot put the terminal in raw mode: {}",
                crate::fs::reason(&e)
            ))
        })?;
        m.saved = Some(saved);
        PENDING.store(0, Ordering::SeqCst);
        m.watching = sys::watch_resizes();
        m.job = sys::watch_job_control();
    }
    m.depth += 1;
    Ok(m.epoch)
}

/// A guard of `epoch` is let go of.
fn leave(epoch: u64) {
    let mut m = mode();
    if m.epoch != epoch || m.depth == 0 {
        return;
    }
    m.depth -= 1;
    if m.depth == 0 {
        m.epoch += 1;
        m.finish();
    }
}

#[derive(Clone, Copy)]
enum Toggle {
    Paste,
    Focus,
    Kitty,
}

fn toggle(cx: &mut Ctx, which: Toggle, on: bool, name: &str) -> Result<(), TypedError> {
    let mut m = mode();
    if m.depth == 0 {
        return Err(Kind::NotRaw.error(format!(
            "term.{name}: the terminal is not in raw mode (call term.raw() first)"
        )));
    }
    let (flag, sequence) = match (which, on) {
        (Toggle::Paste, true) => (&mut m.paste, PASTE_ON),
        (Toggle::Paste, false) => (&mut m.paste, PASTE_OFF),
        (Toggle::Focus, true) => (&mut m.focus, FOCUS_ON),
        (Toggle::Focus, false) => (&mut m.focus, FOCUS_OFF),
        (Toggle::Kitty, true) => (&mut m.kitty, KITTY_ON),
        (Toggle::Kitty, false) => (&mut m.kitty, KITTY_OFF),
    };
    if *flag == on {
        return Ok(());
    }
    // What the program printed comes before the switch.
    cx.flush_stdout();
    sys::write_tty(sequence).map_err(|e| {
        Kind::NotATerminal.error(format!(
            "term.{name}: cannot write to the terminal: {}",
            crate::fs::reason(&e)
        ))
    })?;
    *flag = on;
    Ok(())
}

/// Raw mode, held until it is let go of. Dropping it (the script lets go of the last reference)
/// gives the terminal its mode back when it is the outermost.
pub(crate) struct Raw {
    epoch: u64,
    released: AtomicBool,
}

impl Raw {
    fn release(&self) {
        if !self.released.swap(true, Ordering::SeqCst) {
            leave(self.epoch);
        }
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        self.release();
    }
}

impl HostType for Raw {
    const NAME: &'static str = "Raw";

    fn describe(d: &mut TypeBuilder<Self>) {
        d.show(|_| "<Raw>".to_string());
        // Lets go of raw mode now: the terminal has its mode back when no other guard holds it.
        // Doing it twice is fine.
        d.method("restore", [], |this: &Raw| this.release());
    }
}

// --- handing the terminal over --------------------------------------------------------------

/// The terminal is given to something else while this lives: input is not read, and when raw
/// mode is held it and the switches are given back; `Drop` takes them again (also when the
/// work panicked), and tells of a resize that happened meanwhile.
struct HandOver {
    /// The epoch of the raw mode that was given back, if it was.
    epoch: Option<u64>,
    size: Option<(u32, u32)>,
    _pause: InputPause,
}

impl HandOver {
    fn begin() -> HandOver {
        // Before the mode changes: no read of the input is under way once the program starts.
        let pause = pause_input();
        let mut m = mode();
        let mut epoch = None;
        let mut size = None;
        if m.depth > 0 {
            epoch = Some(m.epoch);
            m.away += 1;
            if m.away == 1 {
                size = sys::size();
                m.give_back();
            }
        }
        HandOver {
            epoch,
            size,
            _pause: pause,
        }
    }
}

impl Drop for HandOver {
    fn drop(&mut self) {
        let Some(epoch) = self.epoch else { return };
        let mut m = mode();
        // The mode was given back for good meanwhile (the last guard was let go of): nothing to
        // take again.
        if m.epoch != epoch || m.away == 0 {
            return;
        }
        m.away -= 1;
        if m.away > 0 {
            return;
        }
        m.take_back();
        drop(m);
        if let Some(before) = self.size
            && sys::size() != Some(before)
        {
            on_resize();
        }
    }
}

/// `term.hand_over(f)`: runs `f` with the terminal given back, then takes it again.
fn hand_over(cx: &mut Ctx, f: Callback<(), Value>) -> Value {
    // What the program wrote and has not ended with a newline is on the screen before.
    cx.flush_stdout();
    let away = HandOver::begin();
    let result = f.call(cx, ());
    // The terminal is the program's again before anything of the outcome is looked at.
    drop(away);
    match result {
        Ok(value) => value,
        Err(Error::Panic { message, .. }) => cx.raise(message),
        // A cancel or a limit: the run ends as this function returns, whatever it returns.
        Err(_) => ().into_colibri(cx),
    }
}

// --- resizes ----------------------------------------------------------------------------------

/// A resize that no read has told yet: the columns and rows, packed; 0 for none.
static PENDING: AtomicU64 = AtomicU64::new(0);

/// A `query` that asked for the cursor's position is waiting: a `CSI 1 ; n R` is then its
/// reply and not F3 (see `decode`).
static CPR_EXPECTED: AtomicBool = AtomicBool::new(false);

fn expect_cpr() -> bool {
    CPR_EXPECTED.load(Ordering::SeqCst)
}

/// The terminal's size changed (called by the thread that watches for it): remembers it, and
/// makes a coroutine that waits for an event look again.
pub(crate) fn on_resize() {
    if let Some((cols, rows)) = sys::size() {
        PENDING.store((u64::from(cols) << 32) | u64::from(rows), Ordering::SeqCst);
        if let Some(pump) = crate::io::started_pump() {
            pump.feed.nudge();
        }
    }
}

/// The size the program has not been told yet, as it is now.
fn take_resize() -> Option<(i64, i64)> {
    if PENDING.swap(0, Ordering::SeqCst) == 0 {
        return None;
    }
    let (cols, rows) = sys::size()?;
    Some((i64::from(cols), i64::from(rows)))
}

/// Resizes are watched for as long as this lives.
struct Watching(bool);

impl Watching {
    fn new() -> Watching {
        Watching(sys::watch_resizes())
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        if self.0 {
            sys::unwatch_resizes();
        }
    }
}

// --- stopping and continuing ------------------------------------------------------------------

/// The program was continued and has its terminal again: no read has told yet.
static RESUMED: AtomicBool = AtomicBool::new(false);

/// What the thread of the signals does for a continue that finds the terminal to take again.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
struct Continued {
    /// Raw mode and the switches are put back (nothing else, such as a `hand_over`, holds the
    /// terminal, and raw mode is still on).
    take_back: bool,
    /// A read tells `Event.Resumed`: not for the continue of a `suspend`, which returns instead.
    tell: bool,
}

#[cfg(unix)]
impl Mode {
    /// A SIGTSTP is about to stop the process: whether the terminal is to be given back now.
    fn stopping(&mut self) -> bool {
        self.stops += 1;
        if self.depth == 0 || self.stopped {
            return false;
        }
        self.stopped = true;
        self.away += 1;
        self.away == 1
    }

    /// The process was continued (SIGCONT, or a stop that the system dropped); `front`: it is
    /// in the terminal's foreground. `None` when the terminal is not taken again: no stop gave
    /// it back, or the process goes on in the background (a change of its modes would be one
    /// of the foreground job's, and the system would stop the process for it: the `fg` that
    /// brings it to the front sends SIGCONT again).
    ///
    /// The first continue after the stop that a `suspend` asked for is that `suspend`'s, in
    /// the foreground or not: it ends its wait, and tells no event. That wait ends on this and
    /// on nothing else, never on what the terminal's foreground group is meanwhile: a shell
    /// takes the terminal when it sees the job stop, and on macOS that can be before every
    /// thread of the job has stopped, so that a thread that looks then sees the program in the
    /// background though it is not continued yet.
    fn continued(&mut self, front: bool) -> Option<Continued> {
        if !self.stopped {
            return None;
        }
        let own = self.suspending.is_some_and(|asked| self.stops > asked);
        if own {
            self.suspending = None;
            self.suspends_over += 1;
            self.suspend_front = front;
        }
        if !front {
            return None;
        }
        self.stopped = false;
        self.away = self.away.saturating_sub(1);
        let take_back = self.away == 0 && self.depth > 0;
        Some(Continued {
            take_back,
            tell: take_back && !own,
        })
    }

    /// A `suspend` is about to stop the process: the first continue after a stop that comes
    /// from now on is its own. Returns the count of `suspends_over` that its wait waits to
    /// change.
    fn suspend_asked(&mut self) -> u64 {
        if self.suspending.is_none() {
            self.suspending = Some(self.stops);
        }
        self.suspends_over
    }

    /// Whether the wait of a `suspend` that [`Mode::suspend_asked`] gave `since` is over.
    fn suspend_over(&self, since: u64) -> bool {
        self.suspends_over != since
    }

    /// Whether the continue that ended the last wait of a `suspend` found the process in the
    /// foreground: the terminal is the program's (taken again), or it is not (`bg`).
    fn suspend_in_front(&self) -> bool {
        self.suspend_front
    }
}

/// A SIGTSTP is about to stop the process (called by the thread that watches for signals):
/// the terminal is given back first.
#[cfg(unix)]
pub(crate) fn on_stop() {
    let mut m = mode();
    if m.stopping() {
        m.stop_size = sys::size();
        m.give_back();
    }
}

/// The process was continued (SIGCONT): the terminal is taken again, when this gave it back for
/// a stop and the process is in the foreground (see [`Mode::continued`]).
#[cfg(unix)]
pub(crate) fn on_continue() {
    let mut m = mode();
    let front = sys::in_foreground();
    let Some(done) = m.continued(front) else {
        return;
    };
    if done.take_back {
        m.take_back();
    }
    let before = m.stop_size.take();
    drop(m);
    if done.take_back {
        if done.tell {
            RESUMED.store(true, Ordering::SeqCst);
        }
        if let Some(before) = before
            && sys::size() != Some(before)
        {
            on_resize();
        }
    }
    if let Some(pump) = crate::io::started_pump() {
        pump.feed.nudge();
    }
}

/// `term.suspend()`: stops the process as Ctrl-Z does and returns when it has been continued:
/// whether that was in the foreground, where the terminal is the program's again.
#[cfg(unix)]
fn suspend(cx: &mut Ctx) -> Result<bool, TypedError> {
    // What the program wrote and has not ended with a newline is on the screen before.
    cx.flush_stdout();
    // Asked before the lock is taken: it may start the reader's thread, which must not be
    // started with SIGTSTP held back.
    let own_terminal = process_input(cx).is_some();
    let waiting = {
        let mut m = mode();
        if m.depth > 0 && !m.job {
            // The process was started with SIGTSTP ignored (a background job of a script that
            // has no job control): no stop can come, and there is nothing to wait for.
            return Ok(own_terminal && sys::foreground().unwrap_or(false));
        }
        // The caller redraws as this returns: a continue that no read has told yet is no
        // event for it either.
        (m.depth > 0).then(|| {
            RESUMED.store(false, Ordering::SeqCst);
            m.suspend_asked()
        })
    };
    sys::stop_process_group(waiting.is_some());
    if let Some(since) = waiting {
        // The handler (on some thread) gives the terminal back and stops the process; when it
        // goes on, the thread of the signals takes the terminal again, or leaves it if the
        // process was continued in the background, and either way ends this wait.
        for _ in 0..5000 {
            {
                let m = mode();
                if m.suspend_over(since) {
                    return Ok(m.suspend_in_front() && own_terminal);
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        // No stop came for so long: a later continue is not this one's.
        let mut m = mode();
        if !m.suspend_over(since) {
            m.suspending = None;
        }
        // Whatever the terminal looks like now.
        return Ok(own_terminal && sys::foreground().unwrap_or(false));
    }
    // Outside raw mode nothing waits for the continue: the signal's own stop returned.
    Ok(own_terminal && sys::foreground().unwrap_or(false))
}

#[cfg(windows)]
fn suspend(_cx: &mut Ctx) -> Result<bool, TypedError> {
    Err(Kind::Other
        .error("term.suspend: suspend is not supported on Windows (it has no job control)"))
}

/// `term.is_foreground()`: whether this process's group owns the terminal. `false` when the
/// program has no terminal of its own (standard input is not one, or was given by the host);
/// on Windows, which has no job control, whether it has one.
fn is_foreground(cx: &mut Ctx) -> bool {
    let own_terminal = process_input(cx).is_some();
    #[cfg(unix)]
    {
        own_terminal && sys::foreground().unwrap_or(false)
    }
    #[cfg(windows)]
    {
        own_terminal && sys::is_tty(Stream::Stdin)
    }
}

/// `term.discard_input()`: drops what was typed and has not been given to the program as an
/// event: in the kernel's queue of the terminal, and what the reader of standard input has
/// taken from it (the bytes that wait to be decoded, a half key sequence, the input events a
/// `query` read ahead).
fn discard_input(cx: &mut Ctx) {
    // Not the process's input when the host gave the program its own: nothing of the
    // terminal's is the program's then.
    let Some(pump) = process_input(cx) else {
        return;
    };
    // The reader is out of its read while this lives, so that nothing it took from the
    // terminal before the flush is put in the feed after it.
    let _paused = pause_input();
    // From the background the terminal's queue holds the keys of the job in front, and a
    // flush is a change of the terminal that the system stops this process for (SIGTTOU).
    #[cfg(unix)]
    if sys::in_foreground() {
        sys::flush_input();
    }
    #[cfg(windows)]
    sys::flush_input();
    pump.feed.discard_unread();
    // Only input: a resize or a continue that a query read ahead is no key, and is still told.
    queue().retain(|event| matches!(event, Event::Resize(..) | Event::Resumed));
}

// --- events -----------------------------------------------------------------------------------

/// What one look at the input found.
enum Got {
    /// An event, and whether it is the device attributes reply to a query that gave up on it
    /// (see [`OWED`]).
    Event(Event, bool),
    /// The input starts a sequence that may be a key press by itself: wait a moment.
    Short,
    /// It starts one that is not: wait for the rest as long as it takes.
    Long,
}

/// Events that were read while a `query` waited for its replies, and are for the next reads.
static QUEUE: Mutex<VecDeque<Event>> = Mutex::new(VecDeque::new());

fn queue() -> MutexGuard<'static, VecDeque<Event>> {
    QUEUE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read_event(cx: &mut Ctx) -> Result<Event, TypedError> {
    // A prompt written without a newline must be on the screen before the program waits.
    cx.flush_stdout();
    let Some(pump) = process_input(cx) else {
        return Err(Kind::NotATerminal.error(
            "term.read_event: this program has no terminal input of its own (its input was given by the host)",
        ));
    };
    let _watching = Watching::new();
    match next_event(cx, pump, None, false)? {
        Some((event, _)) => Ok(event),
        None => Err(Kind::Other.error("term.read_event: the wait ended with no event")),
    }
}

/// The next event, or `None` when `deadline` comes first; with it, whether it is the reply to
/// the device attributes query of an earlier `query` that gave up on it. `querying`: this is
/// the read of the `query` that waits. Any other read waits while a query does: the replies
/// are the query's.
fn next_event(
    cx: &mut Ctx,
    pump: &'static crate::io::Pump,
    deadline: Option<Instant>,
    querying: bool,
) -> Result<Option<(Event, bool)>, TypedError> {
    let past = || deadline.is_some_and(|d| Instant::now() >= d);
    // How long a wait for the input may take at most: until the deadline.
    let overall = || deadline.map(|d| (d.saturating_duration_since(Instant::now()), d));
    let timed_out = std::cell::Cell::new(false);
    let map = |fail: Fail| match fail {
        Fail::Closed => Kind::EndOfInput.error("standard input ended"),
        Fail::TimedOut(_) => {
            timed_out.set(true);
            Kind::Other.error("the wait for the rest of a key sequence is over")
        }
        Fail::Broken(cut) => Kind::Other.error(format!("cannot read standard input: {}", cut.why)),
        Fail::Wait(why) => Kind::Other.error(format!("cannot read standard input: {why}")),
        _ => Kind::Other.error("cannot read standard input"),
    };
    // `short`: a sequence that may be a key press by itself waits (this read has a deadline);
    // `over`: that wait is over, and such a sequence is not waited for any more.
    let step = |g: &mut feed::Inner, short: bool, over: bool| -> Result<Step<Got>, Fail> {
        // The query that waits reads everything until it ends (and then nudges the feed).
        if !querying && QUERYING.load(Ordering::SeqCst) {
            return Ok(Step::Wait);
        }
        // What a `query` read ahead of the program comes first. Not for a query: they are
        // older than it (replies to an earlier one among them).
        if !querying && let Some(event) = queue().pop_front() {
            return Ok(Step::Done(Got::Event(event, false)));
        }
        if RESUMED.swap(false, Ordering::SeqCst) {
            return Ok(Step::Done(Got::Event(Event::Resumed, false)));
        }
        if let Some((cols, rows)) = take_resize() {
            return Ok(Step::Done(Got::Event(Event::Resize(cols, rows), false)));
        }
        // At the end of the input what is left is read as it is.
        let mut flush = g.is_ended();
        loop {
            match decode_with(g.available(), flush, expect_cpr()) {
                Next::Event(n, event) => {
                    g.take(n);
                    let stale = matches!(event, Event::Reply(Reply::DeviceAttributes(_)))
                        && OWED
                            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                            .is_ok();
                    return Ok(Step::Done(Got::Event(event, stale)));
                }
                Next::Skip(n) => {
                    g.take(n);
                }
                Next::Need(need) => {
                    if g.is_ended() {
                        // Nothing is left to decode: the input is over (a later read may find
                        // more, as with a terminal's Ctrl-D, which is why the end is taken).
                        return Err(match g.take_end() {
                            Some(cut) => Fail::Broken(cut),
                            None => Fail::Closed,
                        });
                    }
                    if need.resolves_alone && over && !flush {
                        flush = true;
                        continue;
                    }
                    return Ok(match (need.resolves_alone, short) {
                        (true, false) => Step::Done(Got::Short),
                        (false, true) => Step::Done(Got::Long),
                        _ => {
                            pump.ask(g, Want::Chunk);
                            Step::Wait
                        }
                    });
                }
            }
        }
    };
    let mut short = false;
    loop {
        let esc = short.then(|| {
            let at = Instant::now();
            (ESC_WAIT, at.checked_add(ESC_WAIT).unwrap_or(at))
        });
        // The wait for the rest of a key sequence, or the deadline, whichever is first.
        let limit = match (esc, overall()) {
            (Some(a), Some(b)) => Some(if a.1 <= b.1 { a } else { b }),
            (a, b) => a.or(b),
        };
        let looked = feed::read_with_limit(cx, &pump.feed, &map, limit, |g| step(g, short, false));
        match looked {
            Ok(Got::Event(event, stale)) => return Ok(Some((event, stale))),
            Ok(Got::Short) => short = true,
            Ok(Got::Long) => short = false,
            Err(_) if timed_out.get() => {
                timed_out.set(false);
                if past() {
                    return Ok(None);
                }
                // Nothing more came: what there is is what it is (an `Esc`, and what follows),
                // unless it has turned into something that is waited for as long as it takes.
                match feed::read_with_limit(cx, &pump.feed, &map, overall(), |g| {
                    step(g, false, true)
                }) {
                    Ok(Got::Event(event, stale)) => return Ok(Some((event, stale))),
                    Ok(_) => short = false,
                    Err(_) if timed_out.get() => {
                        timed_out.set(false);
                        return Ok(None);
                    }
                    Err(e) => return Err(e),
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// A `query` is waiting (only one at a time: two would read each other's replies).
static QUERYING: AtomicBool = AtomicBool::new(false);

/// The device attributes replies that a `query` gave up on (it timed out, or was cancelled)
/// and that may still come: a later query must not take one for its own, nor the replies
/// before it for its own replies. One that never comes (a program that `hand_over` ran read
/// it) is taken off by the next query that times out after it took a reply for it.
static OWED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Holds the right to query, and the events read meanwhile that the program has not seen: both
/// are given up when this is dropped, also when the coroutine is cancelled.
struct Querying {
    /// For the program's next reads, in the order they came.
    held: Vec<Event>,
    /// What came since the query was written (or since the last stale device attributes
    /// reply), in order: the query's replies, and the keys and other events typed meanwhile.
    arrived: Vec<Event>,
    /// What came before the last device attributes reply that was taken for an earlier
    /// query's, and that reply at the end. When no other comes before the timeout, it was this
    /// query's own (the earlier one's never came), and so are the replies before it.
    taken_for_earlier: Option<Vec<Event>>,
    /// The query and its device attributes query were written.
    written: bool,
    /// Its device attributes reply came.
    answered: bool,
}

impl Querying {
    fn start(cpr: bool) -> Option<Querying> {
        if QUERYING.swap(true, Ordering::SeqCst) {
            return None;
        }
        CPR_EXPECTED.store(cpr, Ordering::SeqCst);
        Some(Querying {
            held: Vec::new(),
            arrived: Vec::new(),
            taken_for_earlier: None,
            written: false,
            answered: false,
        })
    }

    /// The query's replies; the other events are kept for the program.
    fn replies(&mut self) -> Vec<Reply> {
        let mut replies = Vec::new();
        for event in self.arrived.drain(..) {
            match event {
                Event::Reply(reply) => replies.push(reply),
                other => self.held.push(other),
            }
        }
        replies
    }
}

impl Drop for Querying {
    fn drop(&mut self) {
        CPR_EXPECTED.store(false, Ordering::SeqCst);
        if self.written && !self.answered {
            OWED.fetch_add(1, Ordering::SeqCst);
        }
        // What a cancelled query had read is the program's, its replies as `Event.Reply`;
        // after what was queued already, which the query left alone: that came earlier.
        let earlier = self.taken_for_earlier.take().unwrap_or_default();
        queue().extend(
            self.held
                .drain(..)
                .chain(earlier)
                .chain(self.arrived.drain(..)),
        );
        QUERYING.store(false, Ordering::SeqCst);
        // Whoever waits for an event looks again.
        if let Some(pump) = crate::io::started_pump() {
            pump.feed.nudge();
        }
    }
}

/// The primary device attributes query: every terminal answers it, and in order, so its reply
/// comes after the replies to the queries before it.
const DA1: &str = "\x1b[c";

fn query(cx: &mut Ctx, seq: &str, timeout: f64) -> Result<Vec<Reply>, TypedError> {
    let Some(limit) = Duration::try_from_secs_f64(timeout)
        .ok()
        .and_then(|d| Instant::now().checked_add(d))
    else {
        return Err(Kind::Other.error(format!(
            "term.query: {timeout} is not a number of seconds (it must be finite and not negative)"
        )));
    };
    let Some(pump) = process_input(cx) else {
        return Err(Kind::NotATerminal.error(
            "term.query: this program has no terminal input of its own (its input was given by the host)",
        ));
    };
    if mode().depth == 0 {
        return Err(Kind::NotRaw.error(
            "term.query: the terminal is not in raw mode (call term.raw() first): a reply would be echoed and wait for a line end",
        ));
    }
    // What was written without a newline comes before the query.
    cx.flush_stdout();
    let Some(mut querying) = Querying::start(seq.contains("6n")) else {
        return Err(Kind::Other.error("term.query: another query is waiting for its replies"));
    };
    let mut text = Vec::with_capacity(seq.len() + DA1.len());
    text.extend_from_slice(seq.as_bytes());
    text.extend_from_slice(DA1.as_bytes());
    sys::write_tty(&text).map_err(|e| {
        Kind::NotATerminal.error(format!(
            "term.query: cannot write to the terminal: {}",
            crate::fs::reason(&e)
        ))
    })?;
    querying.written = true;
    let _watching = Watching::new();
    loop {
        match next_event(cx, pump, Some(limit), true)? {
            // The answer to an earlier query that gave up on it: what came before it was that
            // query's, and is for the program to read as events.
            // (Unless no other comes: see `None`.)
            Some((stale @ Event::Reply(Reply::DeviceAttributes(_)), true)) => {
                if let Some(earlier) = querying.taken_for_earlier.take() {
                    querying.held.extend(earlier);
                }
                let mut before = std::mem::take(&mut querying.arrived);
                before.push(stale);
                querying.taken_for_earlier = Some(before);
            }
            // The answer to the last query: what came before it is what the terminal knows.
            Some((Event::Reply(Reply::DeviceAttributes(_)), false)) => {
                querying.answered = true;
                if let Some(earlier) = querying.taken_for_earlier.take() {
                    querying.held.extend(earlier);
                }
                return Ok(querying.replies());
            }
            None => {
                // The terminal answers in order, and the answer to this query never came after
                // the one that was taken for an earlier query's: that was this query's, and
                // the earlier one's will not come (it is no longer counted). What came after it
                // is for the program, replies as `Event.Reply`. Without this, every later
                // query would take its own answer for an earlier one's.
                if let Some(mut own) = querying.taken_for_earlier.take() {
                    own.pop();
                    querying.answered = true;
                    let after = std::mem::replace(&mut querying.arrived, own);
                    let replies = querying.replies();
                    querying.held.extend(after);
                    return Ok(replies);
                }
                return Ok(querying.replies());
            }
            Some((event, _)) => querying.arrived.push(event),
        }
    }
}

fn not_a_terminal(what: &str) -> TypedError {
    Kind::NotATerminal.error(format!(
        "{what}: none of standard input, output and error is a terminal"
    ))
}

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    let mut m = vm.std_module("term");
    m.register_type::<Stream>()?;
    m.register_type::<Reply>()?;
    m.register_type::<Event>()?;
    m.register_type::<Raw>()?;
    // Whether the stream is a terminal (a console on Windows), so that a program writes plain
    // text when it is piped. Standard input of a program whose host gave it its own input is
    // not.
    needs(
        Cap::Os,
        m.register_fn_named("is_tty", ["stream"], |cx: &mut Ctx, stream: Stream| {
            if stream == Stream::Stdin && process_input(cx).is_none() {
                return false;
            }
            sys::is_tty(stream)
        }),
    )?;
    needs(
        Cap::Os,
        m.register_fn_named("size", [], || -> Result<(i64, i64), TypedError> {
            match sys::size() {
                Some((cols, rows)) => Ok((i64::from(cols), i64::from(rows))),
                None => Err(not_a_terminal("term.size")),
            }
        }),
    )?;
    needs(
        Cap::Os,
        m.register_fn_named("raw", [], |cx: &mut Ctx| -> Result<Raw, TypedError> {
            if process_input(cx).is_none() {
                return Err(Kind::NotATerminal
                    .error("cannot use raw mode: this program's input was given by the host"));
            }
            // What was written without a newline shows before the mode changes.
            cx.flush_stdout();
            Ok(Raw {
                epoch: enter()?,
                released: AtomicBool::new(false),
            })
        }),
    )?;
    needs(Cap::Os, m.register_fn_named("read_event", [], read_event))?;
    needs(Cap::Os, m.register_fn_named("hand_over", ["f"], hand_over))?;
    needs(Cap::Os, m.register_fn_named("suspend", [], suspend))?;
    needs(
        Cap::Os,
        m.register_fn_named("is_foreground", [], is_foreground),
    )?;
    needs(
        Cap::Os,
        m.register_fn_named("discard_input", [], discard_input),
    )?;
    needs(
        Cap::Os,
        m.register_fn_named(
            "query",
            ["seq", "timeout"],
            |cx: &mut Ctx, seq: String, timeout: f64| query(cx, &seq, timeout),
        ),
    )?;
    for (name, which, on) in [
        ("enable_paste", Toggle::Paste, true),
        ("disable_paste", Toggle::Paste, false),
        ("enable_focus", Toggle::Focus, true),
        ("disable_focus", Toggle::Focus, false),
        ("enable_kitty_keys", Toggle::Kitty, true),
        ("disable_kitty_keys", Toggle::Kitty, false),
    ] {
        needs(
            Cap::Os,
            m.register_fn_named(name, [], move |cx: &mut Ctx| toggle(cx, which, on, name)),
        )?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
#[allow(unsafe_code)] // reads this thread's signal mask
mod tests {
    use super::*;

    /// Whether SIGTSTP is blocked on the calling thread.
    fn stops_blocked() -> bool {
        // SAFETY: a zeroed set is valid to fill; only reads this thread's mask.
        unsafe {
            let mut now: libc::sigset_t = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &raw mut now);
            libc::sigismember(&raw const now, libc::SIGTSTP) == 1
        }
    }

    #[test]
    fn a_stop_is_held_back_on_the_thread_that_holds_the_mode_and_only_then() {
        // On a thread of its own, whose mask nothing else has touched.
        std::thread::spawn(|| {
            assert!(!stops_blocked());
            let m = mode();
            // The handler of SIGTSTP waits for the thread that takes this lock: it must not
            // run here.
            assert!(stops_blocked());
            drop(m);
            assert!(!stops_blocked());
        })
        .join()
        .unwrap();
    }

    /// The mode of a program in raw mode, with nothing switched on (the transitions below
    /// change no terminal).
    fn raw_mode() -> Mode {
        let mut m = Mode::new();
        m.depth = 1;
        m
    }

    const TAKEN_QUIETLY: Option<Continued> = Some(Continued {
        take_back: true,
        tell: false,
    });
    const TAKEN_AND_TOLD: Option<Continued> = Some(Continued {
        take_back: true,
        tell: true,
    });

    #[test]
    fn the_wait_of_suspend_ends_on_its_continue_only_whatever_the_terminal_looks_like_meanwhile() {
        let mut m = raw_mode();
        let since = m.suspend_asked();
        assert!(m.stopping(), "the terminal is given back before the stop");
        // macOS: the shell has seen the job stop and has taken the terminal, and the thread
        // that waits in `suspend` still runs and looks. The program is stopped, not continued
        // in the background: the wait goes on.
        assert!(!m.suspend_over(since));
        // `fg`: the terminal is taken again, and it is no event (`suspend` returns instead).
        assert_eq!(m.continued(true), TAKEN_QUIETLY);
        assert!(m.suspend_over(since));
        assert!(m.suspend_in_front(), "continued in the foreground");
        // The same continue is told twice (the handler of SIGCONT and the one of SIGTSTP as it
        // goes on): the second finds nothing to do.
        assert_eq!(m.continued(true), None);
        // A stop from outside later is told as ever.
        assert!(m.stopping());
        assert_eq!(m.continued(true), TAKEN_AND_TOLD);
    }

    #[test]
    fn a_suspend_continued_in_the_background_returns_and_the_later_fg_is_an_event() {
        let mut m = raw_mode();
        let since = m.suspend_asked();
        assert!(m.stopping());
        // `bg`: the terminal is the shell's and is left alone, and `suspend` returns.
        assert_eq!(m.continued(false), None);
        assert!(m.suspend_over(since));
        assert!(!m.suspend_in_front(), "continued in the background");
        assert_eq!(m.continued(false), None);
        // `fg`: nothing waits for it, so the program is told, and the answer of the `suspend`
        // that returned stays the one it had.
        assert_eq!(m.continued(true), TAKEN_AND_TOLD);
        assert!(!m.suspend_in_front());
    }

    #[test]
    fn a_continue_that_came_before_the_stop_of_a_suspend_is_not_its_own() {
        let mut m = raw_mode();
        // A stop from outside, continued in the background: the terminal is still given back.
        assert!(m.stopping());
        assert_eq!(m.continued(false), None);
        // The program suspends itself from the background; the byte of the earlier continue
        // that the thread of the signals has not read yet comes first. It is not this one's.
        let since = m.suspend_asked();
        assert_eq!(m.continued(false), None);
        assert!(!m.suspend_over(since));
        // Its stop (the terminal was given back already), and the `fg` that ends it.
        assert!(!m.stopping());
        assert!(!m.suspend_over(since));
        assert_eq!(m.continued(true), TAKEN_QUIETLY);
        assert!(m.suspend_over(since));
    }

    #[test]
    fn the_end_of_raw_mode_ends_the_wait_of_a_suspend() {
        let mut m = raw_mode();
        let since = m.suspend_asked();
        assert!(m.stopping());
        m.depth = 0;
        m.finish();
        assert!(m.suspend_over(since));
        assert_eq!(m.continued(true), None);
    }

    #[test]
    fn the_answer_of_a_suspend_is_that_of_its_own_continue_and_not_of_an_earlier_one() {
        let mut m = raw_mode();
        // A first suspend, continued in the background.
        let first = m.suspend_asked();
        assert!(m.stopping());
        assert_eq!(m.continued(false), None);
        assert!(m.suspend_over(first));
        assert!(!m.suspend_in_front());
        // A second one, from the background again, brought back with `fg`: its own answer.
        let second = m.suspend_asked();
        assert!(!m.stopping());
        assert_eq!(m.continued(true), TAKEN_QUIETLY);
        assert!(m.suspend_over(second));
        assert!(m.suspend_in_front());
    }

    #[test]
    fn two_suspends_that_overlap_both_end_on_the_first_continue_with_no_event() {
        let mut m = raw_mode();
        let first = m.suspend_asked();
        assert!(m.stopping());
        // A second `suspend` (another thread) asks after the first's stop was seen and before
        // the process has stopped (the threads stop one by one). Its own signal may never make
        // a stop of its own (a continue drops the stop signals that wait), so the continue
        // that comes is the one of both.
        let second = m.suspend_asked();
        assert!(!m.suspend_over(first));
        assert!(!m.suspend_over(second));
        assert_eq!(m.continued(true), TAKEN_QUIETLY);
        assert!(m.suspend_over(first));
        assert!(m.suspend_over(second));
    }
}
