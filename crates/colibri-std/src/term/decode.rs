//! The decoder of what a terminal sends: bytes in, key presses, pastes and focus changes out.
//!
//! It is a function of the bytes alone ([`decode`]), so every family of sequence is tested
//! with byte strings. The caller keeps the unread bytes and calls it again when more arrive:
//! a sequence that is not complete yet is [`Next::Need`], and the caller waits for more
//! bytes (for a short while only, when [`Need::resolves_alone`] says that what is there may
//! be a complete key press by itself: a lone `Esc`).
//!
//! What is understood, besides the printable characters (UTF-8, in any split):
//!
//! - control bytes: `Enter` for `\r`, `Tab`, `Backspace` for DEL and BS, the others are
//!   `ctrl` + a letter (`Ctrl-J` is `\n`, so an `Enter` is only ever `\r`);
//! - `Esc` followed by a key is that key with `alt`;
//! - CSI (`Esc [`) and SS3 (`Esc O`): arrows, Home, End, Insert, Delete, Page Up and Down,
//!   F1 to F20, Shift-Tab, with the `1;mods` parameter, and xterm's `CSI 27;mods;code ~`;
//!   the Linux console's F1 to F5 (`Esc [ [ A` to `E`);
//! - focus in and out (`CSI I`, `CSI O`), and bracketed paste (`CSI 200 ~` text `CSI 201 ~`),
//!   the text taken as it is, escape sequences in it included;
//! - the Kitty keyboard protocol's `CSI code ; mods u`, including its keypad and function
//!   codes; releases are dropped (they are only sent if asked for, and nothing asks);
//! - replies to the queries a program writes ([`Reply`]): DECRQM (`CSI ? n ; v $ y`, and the ANSI
//!   form without the `?`), the Kitty protocol's level (`CSI ? flags u`), primary device
//!   attributes (`CSI ? ... c`), the cursor's position (`CSI row ; col R`), OSC strings
//!   (`Esc ] code ; text` and BEL or `Esc \`), and as `Reply::Other` with their text the other
//!   private-marker CSI sequences (`CSI > ... c`), DSR and window reports (`CSI ... n`, `... t`),
//!   DCS strings that start `>`, `0` or `1` (XTVERSION, DECRQSS, XTGETTCAP) and the Kitty
//!   graphics protocol's APC replies (`Esc _ G ... Esc \`);
//! - anything else that is well formed (mouse reports, unknown final bytes) is skipped.
//!
//! A cursor position report is `CSI row ; col R`, and a key with modifiers is `CSI 1 ; mods R`
//! (F3). The two are told apart by the numbers: a key's modifier parameter is 2 to 16, so a row
//! other than 1 is always a report, and so is a column of 1 or above 16. Only the report for
//! row 1 and a column from 2 to 16 is F3 with modifiers, unless the caller says that a report is
//! expected (`decode_with`'s `cpr`: `term.query` of a cursor position query does), when every
//! `CSI row ; col R` is a report.
//!
//! Super, hyper, meta, caps lock and num lock are not reported: only `shift`, `alt` and `ctrl`.

/// What a key is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum KeyCode {
    /// A character, as typed (`'a'`, `'A'` for Shift-a where the terminal says so, `'ü'`). Ctrl-a
    /// is `Char('a')` with `ctrl`.
    Char(char),
    Enter,
    Tab,
    Backspace,
    Esc,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    /// A function key: `F(1)` to `F(35)`.
    F(i64),
}

/// A key press and the modifiers held with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    pub(crate) code: KeyCode,
    pub(crate) shift: bool,
    pub(crate) alt: bool,
    pub(crate) ctrl: bool,
}

impl Key {
    fn plain(code: KeyCode) -> Key {
        Key {
            code,
            shift: false,
            alt: false,
            ctrl: false,
        }
    }

    fn ctrl(code: KeyCode) -> Key {
        Key {
            ctrl: true,
            ..Key::plain(code)
        }
    }

    fn with(code: KeyCode, mods: Mods) -> Key {
        Key {
            code,
            shift: mods.shift,
            alt: mods.alt,
            ctrl: mods.ctrl,
        }
    }
}

/// Something that happened at the terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    Key(Key),
    /// Text pasted while bracketed paste was on.
    Paste(String),
    /// The terminal now has this many columns and rows.
    Resize(i64, i64),
    /// The terminal gained (`true`) or lost (`false`) the focus.
    Focus(bool),
    /// The terminal answered a query.
    Reply(Reply),
    /// The program was stopped (SIGTSTP) and continued (SIGCONT), and has its terminal mode
    /// back: the screen is to be drawn again. Never made by the decoder.
    Resumed,
}

/// What a terminal answered to a query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Reply {
    /// DECRPM: the state `value` of mode `mode` (0 not known, 1 set, 2 reset, 3 set for good,
    /// 4 reset for good).
    Mode(i64, i64),
    /// The Kitty keyboard protocol's flags that are in force.
    KittyFlags(i64),
    /// DA1: the terminal's class and the features it lists.
    DeviceAttributes(Vec<i64>),
    /// The cursor's row and column, 1-based.
    CursorPosition(i64, i64),
    /// An operating system command: its number and its text (`11` and `rgb:0000/0000/0000`).
    Osc(i64, String),
    /// Another reply, as the text of the whole sequence (escape bytes included).
    Other(String),
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Mods {
    shift: bool,
    alt: bool,
    ctrl: bool,
}

impl Mods {
    /// From the parameter of a sequence: 1 plus the bits shift 1, alt 2, ctrl 4 (and the ones
    /// this decoder does not report).
    fn from_param(param: Option<u32>) -> Mods {
        let bits = param.unwrap_or(1).saturating_sub(1);
        Mods {
            shift: bits & 1 != 0,
            alt: bits & 2 != 0,
            ctrl: bits & 4 != 0,
        }
    }
}

/// Why [`decode`] has nothing yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Need {
    /// What is there is the start of an escape sequence, and a key press by itself if nothing
    /// follows (a lone `Esc`, or `Esc [`): the caller waits a moment for more and then calls
    /// again with `flush`. Otherwise (half a UTF-8 character, a paste that has not ended) the
    /// bytes can only be waited for.
    pub(crate) resolves_alone: bool,
}

/// What the first bytes of the input are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Next {
    /// A complete event, made of the first `n` bytes.
    Event(usize, Event),
    /// The first `n` bytes are well formed and mean nothing to a program: drop them.
    Skip(usize),
    /// Not enough bytes yet.
    Need(Need),
}

/// How a call looks at the bytes: `flush` says that no more are coming (the end of the input),
/// or that the wait for them is over (the lone-`Esc` timeout): what is incomplete is then
/// resolved as well as it can be.
#[cfg(test)]
pub(crate) fn decode(buf: &[u8], flush: bool) -> Next {
    decode_with(buf, flush, false)
}

/// [`decode`], with `cpr` saying that the reply to a query of the cursor's position is expected
/// (see the rule at the top of this file).
pub(crate) fn decode_with(buf: &[u8], flush: bool, cpr: bool) -> Next {
    match buf.first() {
        None => Next::Need(Need {
            resolves_alone: false,
        }),
        Some(0x1b) => escape(buf, flush, cpr),
        Some(_) => plain(buf, flush),
    }
}

fn key(n: usize, code: KeyCode) -> Next {
    Next::Event(n, Event::Key(Key::plain(code)))
}

fn need(resolves_alone: bool) -> Next {
    Next::Need(Need { resolves_alone })
}

/// A byte that is not part of an escape sequence, or a UTF-8 character.
fn plain(buf: &[u8], flush: bool) -> Next {
    let b = buf[0];
    match b {
        0x00 => Next::Event(1, Event::Key(Key::ctrl(KeyCode::Char(' ')))),
        0x08 => Next::Event(1, Event::Key(Key::ctrl(KeyCode::Backspace))),
        0x09 => key(1, KeyCode::Tab),
        0x0d => key(1, KeyCode::Enter),
        0x01..=0x1a => Next::Event(
            1,
            Event::Key(Key::ctrl(KeyCode::Char(char::from(b + 0x60)))),
        ),
        0x1c..=0x1f => Next::Event(
            1,
            Event::Key(Key::ctrl(KeyCode::Char(
                ['\\', ']', '^', '_'][usize::from(b - 0x1c)],
            ))),
        ),
        0x7f => key(1, KeyCode::Backspace),
        0x20..=0x7e => key(1, KeyCode::Char(char::from(b))),
        _ => utf8(buf, flush),
    }
}

/// A character of two to four bytes, or the replacement character for bytes that are not UTF-8.
fn utf8(buf: &[u8], flush: bool) -> Next {
    let replacement = |n| key(n, KeyCode::Char('\u{fffd}'));
    let len = match buf[0] {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return replacement(1),
    };
    let have = buf.len().min(len);
    if let Err(e) = std::str::from_utf8(&buf[..have])
        && e.error_len().is_some()
    {
        // A byte that cannot continue the character: it is bad, and the next byte starts afresh.
        return replacement(1);
    }
    if buf.len() < len {
        return if flush {
            replacement(buf.len())
        } else {
            need(false)
        };
    }
    match std::str::from_utf8(&buf[..len]) {
        Ok(s) => key(len, KeyCode::Char(s.chars().next().unwrap_or('\u{fffd}'))),
        Err(_) => replacement(1),
    }
}

/// What starts with `Esc`.
fn escape(buf: &[u8], flush: bool, cpr: bool) -> Next {
    // What to give when the sequence cannot be completed: `Esc` alone, and what follows is
    // read afresh.
    let lone = || {
        if flush {
            key(1, KeyCode::Esc)
        } else {
            need(true)
        }
    };
    let Some(&second) = buf.get(1) else {
        return lone();
    };
    match second {
        b'[' => match csi(buf, flush, cpr) {
            Csi::Done(next) => next,
            Csi::Need => lone(),
            Csi::Bad => key(1, KeyCode::Esc),
        },
        b'O' => match ss3(buf) {
            Some(next) => next,
            None => lone(),
        },
        // A string the terminal sent (OSC, DCS, APC), or Alt before the same character.
        b']' | b'P' | b'_' => match string_reply(buf, flush) {
            Some(next) => next,
            None => alt_key(buf, cpr, lone),
        },
        // `Esc Esc`: Alt before a sequence (`Esc Esc [ A` is Alt-Up), or Alt-Esc when nothing
        // follows. Only that one level is looked into: a run of escapes is a run of `Esc` keys,
        // not a recursion as deep as the run.
        0x1b => match buf.get(2) {
            None if flush => Next::Event(
                2,
                Event::Key(Key {
                    alt: true,
                    ..Key::plain(KeyCode::Esc)
                }),
            ),
            None => need(true),
            Some(b'[' | b'O') => match escape(&buf[1..], false, cpr) {
                Next::Event(n, Event::Key(mut k)) => {
                    k.alt = true;
                    Next::Event(n + 1, Event::Key(k))
                }
                Next::Event(n, other) => Next::Event(n + 1, other),
                Next::Skip(n) => Next::Skip(n + 1),
                Next::Need(_) => lone(),
            },
            Some(_) => key(1, KeyCode::Esc),
        },
        _ => alt_key(buf, cpr, lone),
    }
}

/// `Esc` before a key: that key with Alt. What follows is looked at without `flush`: when the
/// wait is over, an `Esc` that is not followed by a whole key is a key press of its own (and
/// Alt-Esc, sent as two, is the one case that is not).
fn alt_key(buf: &[u8], cpr: bool, lone: impl Fn() -> Next) -> Next {
    match decode_with(&buf[1..], false, cpr) {
        Next::Event(n, Event::Key(mut k)) => {
            k.alt = true;
            Next::Event(n + 1, Event::Key(k))
        }
        Next::Event(n, other) => Next::Event(n + 1, other),
        Next::Skip(n) => Next::Skip(n + 1),
        Next::Need(_) => lone(),
    }
}

/// `Esc O` and a letter (some terminals put a modifier digit between): the keys of the
/// application keypad mode, and F1 to F4. `None`: the sequence is not complete.
fn ss3(buf: &[u8]) -> Option<Next> {
    let mut i = 2;
    while buf.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    let last = *buf.get(i)?;
    let mods = if i > 2 {
        Mods::from_param(std::str::from_utf8(&buf[2..i]).ok()?.parse().ok())
    } else {
        Mods::default()
    };
    let code = match last {
        b'A' => Some(KeyCode::Up),
        b'B' => Some(KeyCode::Down),
        b'C' => Some(KeyCode::Right),
        b'D' => Some(KeyCode::Left),
        b'H' => Some(KeyCode::Home),
        b'F' => Some(KeyCode::End),
        b'M' => Some(KeyCode::Enter),
        b'P' => Some(KeyCode::F(1)),
        b'Q' => Some(KeyCode::F(2)),
        b'R' => Some(KeyCode::F(3)),
        b'S' => Some(KeyCode::F(4)),
        _ => None,
    };
    Some(match code {
        Some(code) => Next::Event(i + 1, Event::Key(Key::with(code, mods))),
        None => Next::Skip(i + 1),
    })
}

enum Csi {
    Done(Next),
    Need,
    /// Not a sequence: the `Esc` is a key press of its own.
    Bad,
}

const PASTE_END: &[u8] = b"\x1b[201~";

/// The most bytes a string sequence (OSC, DCS, APC) may have before it is taken for no
/// sequence at all.
const STRING_MAX: usize = 64 * 1024;

/// Where a string sequence that starts at `from` ends: `Some((end of its text, bytes used))`;
/// `Err(true)` when it is not complete yet, `Err(false)` when it is not a sequence. `bel`: a
/// BEL ends it as `Esc \` does.
fn string_end(buf: &[u8], from: usize, bel: bool) -> Result<(usize, usize), bool> {
    for (j, &b) in buf.iter().enumerate().skip(from) {
        if j - from > STRING_MAX {
            return Err(false);
        }
        if b == 0x07 && bel {
            return Ok((j, j + 1));
        }
        if b == 0x1b {
            return match buf.get(j + 1) {
                Some(b'\\') => Ok((j, j + 2)),
                Some(_) => Err(false),
                None => Err(true),
            };
        }
        // A control character (Enter, Tab, Ctrl-C, Backspace) is not in the text of a reply:
        // a string that was cut off (or Alt-] and keys) ends there, and the keys are keys.
        if b < 0x20 || b == 0x7f {
            return Err(false);
        }
    }
    Err(true)
}

/// `Esc ]` and a number (an OSC reply), `Esc P` and `>`, `0` or `1` (a DCS reply), `Esc _ G`
/// (a Kitty graphics reply). `None` when the bytes are none of these (they are Alt and a key).
/// A reply comes in one write: while only `Esc ]` or `Esc ] 1` is there, a short wait is made
/// (it may be Alt-] and a digit); once the number is followed by `;` the string is waited for.
fn string_reply(buf: &[u8], flush: bool) -> Option<Next> {
    let lead = buf[1];
    let unfinished = |short: bool| {
        if flush {
            // The end of the input, or the wait is over: what is there is an `Esc` and keys.
            key(1, KeyCode::Esc)
        } else {
            need(short)
        }
    };
    let Some(&third) = buf.get(2) else {
        return (!flush).then(|| need(true));
    };
    if lead == b']' {
        let mut i = 2;
        while buf.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == 2 {
            return None;
        }
        match buf.get(i) {
            None => return (!flush).then(|| need(true)),
            Some(b';' | 0x07 | 0x1b) => {}
            Some(_) => return None,
        }
        return Some(match string_end(buf, i, true) {
            Ok((end, used)) => {
                let code = std::str::from_utf8(&buf[2..i])
                    .ok()
                    .and_then(|d| d.parse().ok())
                    .unwrap_or(i64::MAX);
                let text = if buf[i] == b';' {
                    String::from_utf8_lossy(&buf[i + 1..end]).into_owned()
                } else {
                    String::new()
                };
                Next::Event(used, Event::Reply(Reply::Osc(code, text)))
            }
            Err(more) => unfinished_or_bad(more, &unfinished),
        });
    }
    let ours = match lead {
        b'P' => matches!(third, b'>' | b'0' | b'1'),
        _ => third == b'G',
    };
    if !ours {
        return None;
    }
    Some(match string_end(buf, 2, false) {
        Ok((_, used)) => Next::Event(
            used,
            Event::Reply(Reply::Other(
                String::from_utf8_lossy(&buf[..used]).into_owned(),
            )),
        ),
        Err(more) => unfinished_or_bad(more, &unfinished),
    })
}

/// What a string sequence that is not complete is: more bytes to wait for, or (not a sequence,
/// or the wait is over) an `Esc` and what follows, read afresh.
fn unfinished_or_bad(more: bool, unfinished: &impl Fn(bool) -> Next) -> Next {
    if more {
        unfinished(false)
    } else {
        key(1, KeyCode::Esc)
    }
}

/// `Esc [`, parameters, intermediate bytes and a final byte.
fn csi(buf: &[u8], flush: bool, cpr: bool) -> Csi {
    // The Linux console's F1 to F5: `Esc [ [` and a letter.
    if buf.get(2) == Some(&b'[') {
        return match buf.get(3) {
            None => Csi::Need,
            Some(&c @ b'A'..=b'E') => Csi::Done(Next::Event(
                4,
                Event::Key(Key::plain(KeyCode::F(i64::from(c - b'A') + 1))),
            )),
            Some(_) => Csi::Done(Next::Skip(4)),
        };
    }
    let mut i = 2;
    while buf.get(i).is_some_and(|b| (0x30..=0x3f).contains(b)) {
        i += 1;
    }
    let params_end = i;
    while buf.get(i).is_some_and(|b| (0x20..=0x2f).contains(b)) {
        i += 1;
    }
    let Some(&last) = buf.get(i) else {
        return Csi::Need;
    };
    if !(0x40..=0x7e).contains(&last) {
        return Csi::Bad;
    }
    let n = i + 1;
    let raw = &buf[2..params_end];
    let text = || String::from_utf8_lossy(&buf[..n]).into_owned();
    let reply = |r: Reply| Csi::Done(Next::Event(n, Event::Reply(r)));
    let inter = &buf[params_end..i];
    // A private marker makes the sequence a reply to a query (`?`, `>`, `=`) or a mouse report
    // (`<`), whatever its final byte: the reply to a query of the Kitty protocol's level is not
    // the key `a`, and a device attributes reply is not an `Esc [ ? c`.
    if let Some(&marker) = raw.first().filter(|b| (0x3c..=0x3f).contains(*b)) {
        let rest = Params::parse(&raw[1..]);
        return match (marker, inter, last) {
            (b'<', _, _) => Csi::Done(Next::Skip(n)),
            (b'?', [], b'c') => reply(Reply::DeviceAttributes(rest.numbers().collect())),
            (b'?', [], b'u') => reply(Reply::KittyFlags(rest.get(0, 0).map_or(0, i64::from))),
            (b'?', b"$", b'y') => match (rest.get(0, 0), rest.get(1, 0)) {
                (Some(mode), Some(value)) => reply(Reply::Mode(i64::from(mode), i64::from(value))),
                _ => reply(Reply::Other(text())),
            },
            _ => reply(Reply::Other(text())),
        };
    }
    if !inter.is_empty() {
        // DECRPM in its ANSI form: `CSI mode ; value $ y`.
        if inter == b"$" && last == b'y' {
            let params = Params::parse(raw);
            return match (params.get(0, 0), params.get(1, 0)) {
                (Some(mode), Some(value)) => reply(Reply::Mode(i64::from(mode), i64::from(value))),
                _ => reply(Reply::Other(text())),
            };
        }
        return Csi::Done(Next::Skip(n));
    }
    let params = Params::parse(raw);
    let mods = Mods::from_param(params.get(1, 0));
    // `CSI row ; col R` is the cursor's position unless it is F3 with modifiers.
    if last == b'R'
        && let (Some(row), Some(col)) = (params.get(0, 0), params.get(1, 0))
        && (cpr || row != 1 || !(2..=16).contains(&col))
    {
        return reply(Reply::CursorPosition(i64::from(row), i64::from(col)));
    }
    // The reports of the terminal's state that have a final byte of their own: DSR (`CSI 0 n`),
    // window reports (`CSI 8 ; rows ; cols t`) and a classic DA reply without the `?`.
    if matches!(last, b'n' | b't' | b'c') {
        return reply(Reply::Other(text()));
    }
    // A key with a letter for its final byte has no first number, or 1 (`CSI 1 ; 5 A`):
    // another number is something else, such as a report this does not know.
    if last.is_ascii_uppercase() && params.get(0, 0).is_some_and(|p| p != 1) {
        return Csi::Done(Next::Skip(n));
    }
    let with = |code| Csi::Done(Next::Event(n, Event::Key(Key::with(code, mods))));
    match last {
        b'A' => with(KeyCode::Up),
        b'B' => with(KeyCode::Down),
        b'C' => with(KeyCode::Right),
        b'D' => with(KeyCode::Left),
        b'H' => with(KeyCode::Home),
        b'F' => with(KeyCode::End),
        b'P' => with(KeyCode::F(1)),
        b'Q' => with(KeyCode::F(2)),
        b'R' => with(KeyCode::F(3)),
        b'S' => with(KeyCode::F(4)),
        b'Z' => Csi::Done(Next::Event(
            n,
            Event::Key(Key {
                shift: true,
                ..Key::with(KeyCode::Tab, mods)
            }),
        )),
        b'I' if raw.is_empty() => Csi::Done(Next::Event(n, Event::Focus(true))),
        b'O' if raw.is_empty() => Csi::Done(Next::Event(n, Event::Focus(false))),
        b'~' => tilde(buf, n, &params, mods, flush),
        b'u' => Csi::Done(kitty(n, &params)),
        _ => Csi::Done(Next::Skip(n)),
    }
}

/// `CSI number ; mods ~`.
fn tilde(buf: &[u8], n: usize, params: &Params, mods: Mods, flush: bool) -> Csi {
    let code = match params.get(0, 0) {
        Some(1 | 7) => KeyCode::Home,
        Some(2) => KeyCode::Insert,
        Some(3) => KeyCode::Delete,
        Some(4 | 8) => KeyCode::End,
        Some(5) => KeyCode::PageUp,
        Some(6) => KeyCode::PageDown,
        Some(f @ 11..=15) => KeyCode::F(i64::from(f) - 10),
        Some(f @ 17..=21) => KeyCode::F(i64::from(f) - 11),
        Some(23) => KeyCode::F(11),
        Some(24) => KeyCode::F(12),
        Some(25) => KeyCode::F(13),
        Some(26) => KeyCode::F(14),
        Some(28) => KeyCode::F(15),
        Some(29) => KeyCode::F(16),
        Some(31) => KeyCode::F(17),
        Some(32) => KeyCode::F(18),
        Some(33) => KeyCode::F(19),
        Some(34) => KeyCode::F(20),
        Some(200) => return paste(buf, n, flush),
        // xterm's modifyOtherKeys: `CSI 27 ; mods ; code ~`.
        Some(27) => {
            let mods = Mods::from_param(params.get(1, 0));
            return Csi::Done(match params.get(2, 0).and_then(|c| plain_code(c, mods)) {
                Some(key) => Next::Event(n, Event::Key(key)),
                None => Next::Skip(n),
            });
        }
        _ => return Csi::Done(Next::Skip(n)),
    };
    Csi::Done(Next::Event(n, Event::Key(Key::with(code, mods))))
}

/// The text between `CSI 200 ~` (which ends at `start`) and `CSI 201 ~`.
fn paste(buf: &[u8], start: usize, flush: bool) -> Csi {
    let rest = &buf[start..];
    let end = rest
        .windows(PASTE_END.len())
        .position(|w| w == PASTE_END)
        .map(|at| (at, at + PASTE_END.len()));
    let (text, used) = match end {
        Some((at, used)) => (&rest[..at], used),
        // The end of the input in the middle of a paste: what came is the paste.
        None if flush => (rest, rest.len()),
        None => return Csi::Done(need(false)),
    };
    Csi::Done(Next::Event(
        start + used,
        Event::Paste(String::from_utf8_lossy(text).into_owned()),
    ))
}

/// The key a code of the Kitty protocol or of modifyOtherKeys stands for, for a character or
/// one of the keys that have a byte of their own.
fn plain_code(code: u32, mods: Mods) -> Option<Key> {
    let code = match code {
        8 | 127 => KeyCode::Backspace,
        9 => KeyCode::Tab,
        13 => KeyCode::Enter,
        27 => KeyCode::Esc,
        0..=31 => return None,
        c => KeyCode::Char(char::from_u32(c)?),
    };
    Some(Key::with(code, mods))
}

/// `CSI code[:shifted[:base]] ; mods[:event] ; text u`.
fn kitty(n: usize, params: &Params) -> Next {
    // 3 is a release (and 2 a repeat, which is a press to a program that reads keys).
    if params.get(1, 1) == Some(3) {
        return Next::Skip(n);
    }
    let mods = Mods::from_param(params.get(1, 0));
    let Some(code) = params.get(0, 0) else {
        return Next::Skip(n);
    };
    let key = match code {
        // The keypad and the function keys beyond F12 have codes of their own.
        57376..=57398 => Some(Key::with(KeyCode::F(i64::from(code) - 57376 + 13), mods)),
        57399..=57408 => Some(Key::with(
            KeyCode::Char(char::from(b'0' + (code - 57399) as u8)),
            mods,
        )),
        57409 => Some(Key::with(KeyCode::Char('.'), mods)),
        57410 => Some(Key::with(KeyCode::Char('/'), mods)),
        57411 => Some(Key::with(KeyCode::Char('*'), mods)),
        57412 => Some(Key::with(KeyCode::Char('-'), mods)),
        57413 => Some(Key::with(KeyCode::Char('+'), mods)),
        57414 => Some(Key::with(KeyCode::Enter, mods)),
        57415 => Some(Key::with(KeyCode::Char('='), mods)),
        57417 => Some(Key::with(KeyCode::Left, mods)),
        57418 => Some(Key::with(KeyCode::Right, mods)),
        57419 => Some(Key::with(KeyCode::Up, mods)),
        57420 => Some(Key::with(KeyCode::Down, mods)),
        57421 => Some(Key::with(KeyCode::PageUp, mods)),
        57422 => Some(Key::with(KeyCode::PageDown, mods)),
        57423 => Some(Key::with(KeyCode::Home, mods)),
        57424 => Some(Key::with(KeyCode::End, mods)),
        57425 => Some(Key::with(KeyCode::Insert, mods)),
        57426 => Some(Key::with(KeyCode::Delete, mods)),
        // Media keys, the modifiers and the lock keys themselves.
        57344..=63743 => None,
        c => plain_code(c, mods).map(|mut key| {
            // With Shift held, the key's character is the one the shift gives (`A` for `a`).
            if mods.shift
                && let Some(shifted) = params.get(0, 1).and_then(char::from_u32)
                && matches!(key.code, KeyCode::Char(_))
            {
                key.code = KeyCode::Char(shifted);
            }
            key
        }),
    };
    match key {
        Some(key) => Next::Event(n, Event::Key(key)),
        None => Next::Skip(n),
    }
}

/// The parameters of a CSI sequence: numbers split by `;`, each split by `:`.
struct Params(Vec<Vec<Option<u32>>>);

impl Params {
    fn parse(raw: &[u8]) -> Params {
        let text = String::from_utf8_lossy(raw);
        Params(
            text.split(';')
                .map(|group| {
                    group
                        .split(':')
                        .map(|n| {
                            if n.is_empty() {
                                None
                            } else {
                                // Too many digits: saturate rather than fail.
                                Some(n.parse().unwrap_or(u32::MAX))
                            }
                        })
                        .collect()
                })
                .collect(),
        )
    }

    /// The first number of each parameter that has one.
    fn numbers(&self) -> impl Iterator<Item = i64> + '_ {
        self.0
            .iter()
            .filter_map(|group| group.first().copied().flatten().map(i64::from))
    }

    /// The `sub`th number of the `group`th parameter.
    fn get(&self, group: usize, sub: usize) -> Option<u32> {
        self.0.get(group)?.get(sub).copied().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(code: KeyCode) -> Event {
        Event::Key(Key::plain(code))
    }

    fn ch(c: char) -> Event {
        k(KeyCode::Char(c))
    }

    fn with(code: KeyCode, shift: bool, alt: bool, ctrl: bool) -> Event {
        Event::Key(Key {
            code,
            shift,
            alt,
            ctrl,
        })
    }

    /// The one event the whole of `bytes` is.
    fn one(bytes: &[u8]) -> Event {
        match decode(bytes, false) {
            Next::Event(n, ev) if n == bytes.len() => ev,
            other => panic!("{bytes:?} decodes to {other:?}"),
        }
    }

    /// Every event in `bytes`, in order (what a read loop does), with `flush` at the end.
    fn all(bytes: &[u8]) -> Vec<Event> {
        let mut out = Vec::new();
        let mut rest = bytes;
        while !rest.is_empty() {
            match decode(rest, true) {
                Next::Event(n, ev) => {
                    out.push(ev);
                    rest = &rest[n..];
                }
                Next::Skip(n) => rest = &rest[n..],
                Next::Need(_) => panic!("{rest:?} still needs bytes after flush"),
            }
        }
        out
    }

    fn needs(bytes: &[u8]) -> Need {
        match decode(bytes, false) {
            Next::Need(need) => need,
            other => panic!("{bytes:?} should need more, got {other:?}"),
        }
    }

    #[test]
    fn printable_characters_are_chars_and_ascii_is_one_byte() {
        assert_eq!(one(b"a"), ch('a'));
        assert_eq!(one(b"Z"), ch('Z'));
        assert_eq!(one(b" "), ch(' '));
        assert_eq!(one(b"~"), ch('~'));
        assert_eq!(decode(b"abc", false), Next::Event(1, ch('a')));
    }

    #[test]
    fn utf8_characters_of_two_three_and_four_bytes() {
        assert_eq!(one("é".as_bytes()), ch('é'));
        assert_eq!(one("€".as_bytes()), ch('€'));
        assert_eq!(one("😀".as_bytes()), ch('😀'));
        assert_eq!(decode("😀x".as_bytes(), false), Next::Event(4, ch('😀')));
    }

    #[test]
    fn utf8_split_across_reads_waits_for_the_rest() {
        let bytes = "😀".as_bytes();
        for cut in 1..bytes.len() {
            assert_eq!(
                needs(&bytes[..cut]),
                Need {
                    resolves_alone: false
                },
                "after {cut} bytes"
            );
        }
        assert_eq!(one(bytes), ch('😀'));
        // The end of the input in the middle of a character: one replacement for what came.
        assert_eq!(decode(&bytes[..2], true), Next::Event(2, ch('\u{fffd}')),);
    }

    #[test]
    fn bytes_that_are_not_utf8_are_replacement_characters_and_resync() {
        // A continuation byte on its own, a lead byte followed by a plain one, a byte never used.
        assert_eq!(decode(&[0x80], false), Next::Event(1, ch('\u{fffd}')));
        assert_eq!(decode(&[0xc3, b'a'], false), Next::Event(1, ch('\u{fffd}')));
        assert_eq!(decode(&[0xff], false), Next::Event(1, ch('\u{fffd}')));
        assert_eq!(all(&[0xc3, b'a']), vec![ch('\u{fffd}'), ch('a')]);
        // An overlong encoding.
        assert_eq!(decode(&[0xc0, 0x80], false), Next::Event(1, ch('\u{fffd}')));
    }

    #[test]
    fn control_bytes_are_ctrl_letters_except_the_keys_that_have_a_byte_of_their_own() {
        assert_eq!(one(&[0x03]), with(KeyCode::Char('c'), false, false, true));
        assert_eq!(one(&[0x01]), with(KeyCode::Char('a'), false, false, true));
        assert_eq!(one(&[0x1a]), with(KeyCode::Char('z'), false, false, true));
        assert_eq!(one(&[0x04]), with(KeyCode::Char('d'), false, false, true));
        assert_eq!(one(&[0x00]), with(KeyCode::Char(' '), false, false, true));
        assert_eq!(one(&[0x1c]), with(KeyCode::Char('\\'), false, false, true));
        assert_eq!(one(&[0x1d]), with(KeyCode::Char(']'), false, false, true));
        assert_eq!(one(&[0x1e]), with(KeyCode::Char('^'), false, false, true));
        assert_eq!(one(&[0x1f]), with(KeyCode::Char('_'), false, false, true));
        // `\n` is Ctrl-J: Enter is `\r`.
        assert_eq!(one(b"\n"), with(KeyCode::Char('j'), false, false, true));
        assert_eq!(one(b"\r"), k(KeyCode::Enter));
        assert_eq!(one(b"\t"), k(KeyCode::Tab));
        assert_eq!(one(&[0x7f]), k(KeyCode::Backspace));
        assert_eq!(one(&[0x08]), with(KeyCode::Backspace, false, false, true));
    }

    #[test]
    fn a_lone_escape_waits_a_moment_and_then_is_escape() {
        assert_eq!(
            needs(b"\x1b"),
            Need {
                resolves_alone: true
            }
        );
        assert_eq!(decode(b"\x1b", true), Next::Event(1, k(KeyCode::Esc)));
        // Esc and a key that follows at once is that key with Alt, even when the wait is over.
        assert_eq!(
            all(b"\x1bq"),
            vec![with(KeyCode::Char('q'), false, true, false)]
        );
    }

    #[test]
    fn escape_before_a_key_is_that_key_with_alt() {
        assert_eq!(one(b"\x1bx"), with(KeyCode::Char('x'), false, true, false));
        assert_eq!(one(b"\x1bX"), with(KeyCode::Char('X'), false, true, false));
        assert_eq!(one(b"\x1b\r"), with(KeyCode::Enter, false, true, false));
        assert_eq!(
            one(&[0x1b, 0x7f]),
            with(KeyCode::Backspace, false, true, false)
        );
        assert_eq!(
            one(&[0x1b, 0x01]),
            with(KeyCode::Char('a'), false, true, true)
        );
        assert_eq!(
            one("\x1bé".as_bytes()),
            with(KeyCode::Char('é'), false, true, false)
        );
        // Alt before a sequence: Alt-Up.
        assert_eq!(one(b"\x1b\x1b[A"), with(KeyCode::Up, false, true, false));
        // Alt-Esc is two escapes, when nothing follows.
        assert_eq!(
            needs(b"\x1b\x1b"),
            Need {
                resolves_alone: true
            }
        );
        assert_eq!(
            decode(b"\x1b\x1b", true),
            Next::Event(2, with(KeyCode::Esc, false, true, false))
        );
        // An `Esc` before Alt and a key is a key of its own.
        assert_eq!(
            all(b"\x1b\x1bx"),
            vec![
                k(KeyCode::Esc),
                with(KeyCode::Char('x'), false, true, false)
            ]
        );
        // A split Alt-é waits for its second byte.
        assert_eq!(
            needs(&[0x1b, 0xc3]),
            Need {
                resolves_alone: true
            }
        );
        // ... and when the wait is over, the Esc is a key and the byte is read afresh.
        assert_eq!(decode(&[0x1b, 0xc3], true), Next::Event(1, k(KeyCode::Esc)));
    }

    #[test]
    fn arrows_in_csi_and_ss3_form_with_and_without_modifiers() {
        for (tail, code) in [
            (b'A', KeyCode::Up),
            (b'B', KeyCode::Down),
            (b'C', KeyCode::Right),
            (b'D', KeyCode::Left),
        ] {
            assert_eq!(one(&[0x1b, b'[', tail]), k(code.clone()));
            assert_eq!(one(&[0x1b, b'O', tail]), k(code.clone()));
            assert_eq!(
                one(format!("\x1b[1;2{}", tail as char).as_bytes()),
                with(code.clone(), true, false, false)
            );
            assert_eq!(
                one(format!("\x1b[1;3{}", tail as char).as_bytes()),
                with(code.clone(), false, true, false)
            );
            assert_eq!(
                one(format!("\x1b[1;5{}", tail as char).as_bytes()),
                with(code.clone(), false, false, true)
            );
            assert_eq!(
                one(format!("\x1b[1;8{}", tail as char).as_bytes()),
                with(code, true, true, true)
            );
        }
    }

    #[test]
    fn home_end_insert_delete_and_pages() {
        assert_eq!(one(b"\x1b[H"), k(KeyCode::Home));
        assert_eq!(one(b"\x1b[F"), k(KeyCode::End));
        assert_eq!(one(b"\x1bOH"), k(KeyCode::Home));
        assert_eq!(one(b"\x1bOF"), k(KeyCode::End));
        assert_eq!(one(b"\x1b[1~"), k(KeyCode::Home));
        assert_eq!(one(b"\x1b[7~"), k(KeyCode::Home));
        assert_eq!(one(b"\x1b[4~"), k(KeyCode::End));
        assert_eq!(one(b"\x1b[8~"), k(KeyCode::End));
        assert_eq!(one(b"\x1b[2~"), k(KeyCode::Insert));
        assert_eq!(one(b"\x1b[3~"), k(KeyCode::Delete));
        assert_eq!(one(b"\x1b[5~"), k(KeyCode::PageUp));
        assert_eq!(one(b"\x1b[6~"), k(KeyCode::PageDown));
        assert_eq!(one(b"\x1b[3;5~"), with(KeyCode::Delete, false, false, true));
        assert_eq!(one(b"\x1b[5;2~"), with(KeyCode::PageUp, true, false, false));
        assert_eq!(one(b"\x1b[1;5H"), with(KeyCode::Home, false, false, true));
    }

    #[test]
    fn function_keys_f1_to_f20() {
        assert_eq!(one(b"\x1bOP"), k(KeyCode::F(1)));
        assert_eq!(one(b"\x1bOQ"), k(KeyCode::F(2)));
        assert_eq!(one(b"\x1bOR"), k(KeyCode::F(3)));
        assert_eq!(one(b"\x1bOS"), k(KeyCode::F(4)));
        assert_eq!(one(b"\x1b[P"), k(KeyCode::F(1)));
        assert_eq!(one(b"\x1b[1;2P"), with(KeyCode::F(1), true, false, false));
        assert_eq!(one(b"\x1b[1;5S"), with(KeyCode::F(4), false, false, true));
        let tilde: [(u32, i64); 16] = [
            (15, 5),
            (17, 6),
            (18, 7),
            (19, 8),
            (20, 9),
            (21, 10),
            (23, 11),
            (24, 12),
            (25, 13),
            (26, 14),
            (28, 15),
            (29, 16),
            (31, 17),
            (32, 18),
            (33, 19),
            (34, 20),
        ];
        for (n, f) in tilde {
            assert_eq!(
                one(format!("\x1b[{n}~").as_bytes()),
                k(KeyCode::F(f)),
                "{n}"
            );
        }
        // The Linux console's F1 to F4.
        assert_eq!(one(b"\x1b[11~"), k(KeyCode::F(1)));
        assert_eq!(one(b"\x1b[14~"), k(KeyCode::F(4)));
        assert_eq!(one(b"\x1b[15;3~"), with(KeyCode::F(5), false, true, false));
        assert_eq!(one(b"\x1b[24;2~"), with(KeyCode::F(12), true, false, false));
        // SS3 with a modifier digit.
        assert_eq!(one(b"\x1bO2P"), with(KeyCode::F(1), true, false, false));
    }

    #[test]
    fn shift_tab_and_the_application_keypad_enter() {
        assert_eq!(one(b"\x1b[Z"), with(KeyCode::Tab, true, false, false));
        assert_eq!(one(b"\x1bOM"), k(KeyCode::Enter));
    }

    #[test]
    fn focus_in_and_out() {
        assert_eq!(one(b"\x1b[I"), Event::Focus(true));
        assert_eq!(one(b"\x1b[O"), Event::Focus(false));
        assert_eq!(
            all(b"a\x1b[Ib\x1b[O"),
            vec![ch('a'), Event::Focus(true), ch('b'), Event::Focus(false)]
        );
    }

    #[test]
    fn bracketed_paste_is_one_event_with_the_text_as_it_came() {
        assert_eq!(
            one(b"\x1b[200~hello\x1b[201~"),
            Event::Paste("hello".into())
        );
        assert_eq!(one(b"\x1b[200~\x1b[201~"), Event::Paste(String::new()));
        assert_eq!(
            one("\x1b[200~line one\rline two\n\tüñ\x1b[201~".as_bytes()),
            Event::Paste("line one\rline two\n\tüñ".into())
        );
        // Escape sequences inside the paste are text, a nearly-end marker too.
        assert_eq!(
            one(b"\x1b[200~a\x1b[A b\x1b[201 c\x1b[200~ d\x1b[201~"),
            Event::Paste("a\x1b[A b\x1b[201 c\x1b[200~ d".into())
        );
        // Keys before and after.
        assert_eq!(
            all(b"x\x1b[200~p\x1b[201~y"),
            vec![ch('x'), Event::Paste("p".into()), ch('y')]
        );
        let first = decode(b"\x1b[200~p\x1b[201~tail", false);
        assert_eq!(first, Next::Event(13, Event::Paste("p".into())));
    }

    #[test]
    fn a_paste_split_anywhere_waits_without_a_timeout_and_a_cut_one_ends_with_the_input() {
        let whole = b"\x1b[200~ab\x1b[A\x1b[201~";
        for cut in 1..whole.len() {
            let need = needs(&whole[..cut]);
            // The start of the sequence may be a lone Esc for a moment; once the paste has begun
            // nothing but its end ends it.
            if cut >= 6 {
                assert!(!need.resolves_alone, "after {cut} bytes");
            }
        }
        // The input ends in the middle of a paste: what came is the paste.
        assert_eq!(
            decode(b"\x1b[200~abc", true),
            Next::Event(9, Event::Paste("abc".into()))
        );
        assert_eq!(
            decode(b"\x1b[200~", true),
            Next::Event(6, Event::Paste(String::new()))
        );
        // A stray end marker is dropped.
        assert_eq!(decode(b"\x1b[201~", false), Next::Skip(6));
    }

    #[test]
    fn a_paste_that_is_not_utf8_keeps_what_is_text() {
        assert_eq!(
            one(b"\x1b[200~a\xffb\x1b[201~"),
            Event::Paste("a\u{fffd}b".into())
        );
    }

    #[test]
    fn kitty_keys_with_modifiers() {
        assert_eq!(one(b"\x1b[97u"), ch('a'));
        assert_eq!(
            one(b"\x1b[99;5u"),
            with(KeyCode::Char('c'), false, false, true)
        );
        assert_eq!(
            one(b"\x1b[97;3u"),
            with(KeyCode::Char('a'), false, true, false)
        );
        assert_eq!(
            one(b"\x1b[97;8u"),
            with(KeyCode::Char('a'), true, true, true)
        );
        // Shift: the shifted character when the terminal gives it.
        assert_eq!(
            one(b"\x1b[97:65;2u"),
            with(KeyCode::Char('A'), true, false, false)
        );
        assert_eq!(
            one(b"\x1b[97;2u"),
            with(KeyCode::Char('a'), true, false, false)
        );
        // The keys that have a byte in the old protocol.
        assert_eq!(one(b"\x1b[13u"), k(KeyCode::Enter));
        assert_eq!(one(b"\x1b[13;2u"), with(KeyCode::Enter, true, false, false));
        assert_eq!(one(b"\x1b[9u"), k(KeyCode::Tab));
        assert_eq!(one(b"\x1b[27u"), k(KeyCode::Esc));
        assert_eq!(one(b"\x1b[27;5u"), with(KeyCode::Esc, false, false, true));
        assert_eq!(one(b"\x1b[127u"), k(KeyCode::Backspace));
        assert_eq!(
            one(b"\x1b[32;5u"),
            with(KeyCode::Char(' '), false, false, true)
        );
        assert_eq!(one("\x1b[252u".as_bytes()), ch('ü'));
        // A character past the BMP, and an event type that is a press or a repeat.
        assert_eq!(one(b"\x1b[128512u"), ch('😀'));
        assert_eq!(one(b"\x1b[97;1:1u"), ch('a'));
        assert_eq!(one(b"\x1b[97;1:2u"), ch('a'));
        // Text as codepoints (a third parameter) does not change the key.
        assert_eq!(one(b"\x1b[97;1;97u"), ch('a'));
    }

    #[test]
    fn kitty_releases_and_keys_with_no_meaning_here_are_skipped() {
        assert_eq!(decode(b"\x1b[97;1:3u", false), Next::Skip(9));
        // A modifier key on its own (left shift), a media key, the caps lock key.
        assert_eq!(decode(b"\x1b[57441;2u", false), Next::Skip(10));
        assert_eq!(decode(b"\x1b[57428u", false), Next::Skip(8));
        assert_eq!(decode(b"\x1b[57358u", false), Next::Skip(8));
        assert_eq!(decode(b"\x1b[u", false), Next::Skip(3));
        // Lock states and the super key are not reported as modifiers: 1 + 8 (super) + 64 (caps).
        assert_eq!(one(b"\x1b[97;73u"), ch('a'));
    }

    #[test]
    fn kitty_keypad_and_function_keys() {
        assert_eq!(one(b"\x1b[57399u"), ch('0'));
        assert_eq!(one(b"\x1b[57408u"), ch('9'));
        assert_eq!(one(b"\x1b[57409u"), ch('.'));
        assert_eq!(one(b"\x1b[57414u"), k(KeyCode::Enter));
        assert_eq!(
            one(b"\x1b[57417;5u"),
            with(KeyCode::Left, false, false, true)
        );
        assert_eq!(one(b"\x1b[57418u"), k(KeyCode::Right));
        assert_eq!(one(b"\x1b[57419u"), k(KeyCode::Up));
        assert_eq!(one(b"\x1b[57420u"), k(KeyCode::Down));
        assert_eq!(one(b"\x1b[57421u"), k(KeyCode::PageUp));
        assert_eq!(one(b"\x1b[57422u"), k(KeyCode::PageDown));
        assert_eq!(one(b"\x1b[57423u"), k(KeyCode::Home));
        assert_eq!(one(b"\x1b[57424u"), k(KeyCode::End));
        assert_eq!(one(b"\x1b[57425u"), k(KeyCode::Insert));
        assert_eq!(one(b"\x1b[57426u"), k(KeyCode::Delete));
        assert_eq!(one(b"\x1b[57376u"), k(KeyCode::F(13)));
        assert_eq!(one(b"\x1b[57398u"), k(KeyCode::F(35)));
    }

    #[test]
    fn xterm_modify_other_keys() {
        assert_eq!(
            one(b"\x1b[27;5;99~"),
            with(KeyCode::Char('c'), false, false, true)
        );
        assert_eq!(
            one(b"\x1b[27;2;13~"),
            with(KeyCode::Enter, true, false, false)
        );
        assert_eq!(one(b"\x1b[27;3;9~"), with(KeyCode::Tab, false, true, false));
    }

    #[test]
    fn well_formed_sequences_that_are_not_keys_are_skipped() {
        // An SGR mouse report, a device attributes reply, an unknown final byte, an unknown `~`.
        assert_eq!(decode(b"\x1b[<0;10;5M", false), Next::Skip(10));
        assert_eq!(decode(b"\x1b[5y", false), Next::Skip(4));
        assert_eq!(decode(b"\x1b[99~", false), Next::Skip(5));
        assert_eq!(decode(b"\x1bOz", false), Next::Skip(3));
        // An intermediate byte makes it another sequence, even when its final byte is a key's.
        assert_eq!(decode(b"\x1b[97 u", false), Next::Skip(6));
        assert_eq!(all(b"a\x1b[<0;10;5Mb"), vec![ch('a'), ch('b')]);
    }

    #[test]
    fn an_incomplete_sequence_waits_and_then_is_an_escape_and_what_follows() {
        for partial in [
            &b"\x1b["[..],
            b"\x1b[1",
            b"\x1b[1;",
            b"\x1b[1;5",
            b"\x1bO",
            b"\x1b[?6",
        ] {
            assert_eq!(
                needs(partial),
                Need {
                    resolves_alone: true
                },
                "{partial:?}"
            );
            assert_eq!(
                decode(partial, true),
                Next::Event(1, k(KeyCode::Esc)),
                "{partial:?}"
            );
        }
        // What was waited for is then read as plain characters.
        assert_eq!(
            all(b"\x1b[1;"),
            vec![k(KeyCode::Esc), ch('['), ch('1'), ch(';')]
        );
    }

    #[test]
    fn a_malformed_sequence_is_an_escape_and_the_rest_is_read_afresh() {
        // A byte that cannot be part of a CSI sequence ends it.
        assert_eq!(
            decode(b"\x1b[1\x1b[A", false),
            Next::Event(1, k(KeyCode::Esc))
        );
        assert_eq!(
            all(b"\x1b[1\x1b[A"),
            vec![k(KeyCode::Esc), ch('['), ch('1'), k(KeyCode::Up)]
        );
    }

    /// A long run of escapes (a pipe, keys that piled up) is that many `Esc` keys, decoded one
    /// at a time without looking deeper than the next two bytes: it is not a recursion as deep
    /// as the run, which would overflow the stack.
    #[test]
    fn a_long_run_of_escapes_is_escape_keys_one_at_a_time() {
        let run = vec![0x1bu8; 1_000_000];
        assert_eq!(decode(&run, false), Next::Event(1, k(KeyCode::Esc)));
        assert_eq!(
            decode(&run[..2], false),
            Next::Need(Need {
                resolves_alone: true
            })
        );
        let mut tail = vec![0x1bu8; 5];
        tail.extend_from_slice(b"[A");
        assert_eq!(
            all(&tail),
            vec![
                k(KeyCode::Esc),
                k(KeyCode::Esc),
                k(KeyCode::Esc),
                with(KeyCode::Up, false, true, false),
            ]
        );
    }

    #[test]
    fn the_linux_consoles_function_keys() {
        for (tail, n) in [(b'A', 1), (b'B', 2), (b'C', 3), (b'D', 4), (b'E', 5)] {
            assert_eq!(one(&[0x1b, b'[', b'[', tail]), k(KeyCode::F(n)));
        }
        assert_eq!(
            needs(b"\x1b[["),
            Need {
                resolves_alone: true
            }
        );
        assert_eq!(all(b"\x1b[[Zq"), vec![ch('q')]);
    }

    #[test]
    fn a_key_with_a_letter_for_its_final_byte_has_no_first_number_or_1() {
        // Another number is a report this does not know: it is dropped, and is not a key.
        assert_eq!(all(b"\x1b[3Aq"), vec![ch('q')]);
        assert_eq!(one(b"\x1b[1;5R"), with(KeyCode::F(3), false, false, true));
        assert_eq!(one(b"\x1b[R"), k(KeyCode::F(3)));
    }

    fn reply(r: Reply) -> Event {
        Event::Reply(r)
    }

    #[test]
    fn the_reply_to_a_query_of_the_modes_is_a_mode() {
        // DECRQM: `CSI ? mode ; value $ y`, and the ANSI form without the `?`.
        assert_eq!(one(b"\x1b[?2026;1$y"), reply(Reply::Mode(2026, 1)));
        assert_eq!(one(b"\x1b[?2004;2$y"), reply(Reply::Mode(2004, 2)));
        assert_eq!(one(b"\x1b[?2048;0$y"), reply(Reply::Mode(2048, 0)));
        assert_eq!(one(b"\x1b[4;3$y"), reply(Reply::Mode(4, 3)));
        // Not both numbers: a reply, but not one this can read.
        assert_eq!(
            one(b"\x1b[?2026$y"),
            reply(Reply::Other("\x1b[?2026$y".into()))
        );
        assert_eq!(
            all(b"a\x1b[?2026;1$yb"),
            vec![ch('a'), reply(Reply::Mode(2026, 1)), ch('b')]
        );
    }

    #[test]
    fn the_reply_to_a_query_of_the_kitty_level_is_not_a_key() {
        assert_eq!(one(b"\x1b[?1u"), reply(Reply::KittyFlags(1)));
        assert_eq!(one(b"\x1b[?0u"), reply(Reply::KittyFlags(0)));
        assert_eq!(one(b"\x1b[?u"), reply(Reply::KittyFlags(0)));
        assert_eq!(one(b"\x1b[?97u"), reply(Reply::KittyFlags(97)));
        // The key `a` of the protocol has no marker.
        assert_eq!(one(b"\x1b[97u"), ch('a'));
    }

    #[test]
    fn the_reply_to_a_query_of_the_device_is_its_attributes() {
        assert_eq!(
            one(b"\x1b[?62;22c"),
            reply(Reply::DeviceAttributes(vec![62, 22]))
        );
        assert_eq!(
            one(b"\x1b[?1;2c"),
            reply(Reply::DeviceAttributes(vec![1, 2]))
        );
        assert_eq!(one(b"\x1b[?c"), reply(Reply::DeviceAttributes(vec![])));
        assert_eq!(
            one(b"\x1b[>0;276;0c"),
            reply(Reply::Other("\x1b[>0;276;0c".into()))
        );
    }

    #[test]
    fn a_report_of_the_cursor_position_is_a_position_and_f3_with_modifiers_is_a_key() {
        assert_eq!(one(b"\x1b[12;40R"), reply(Reply::CursorPosition(12, 40)));
        assert_eq!(one(b"\x1b[1;1R"), reply(Reply::CursorPosition(1, 1)));
        assert_eq!(one(b"\x1b[1;40R"), reply(Reply::CursorPosition(1, 40)));
        assert_eq!(one(b"\x1b[24;2R"), reply(Reply::CursorPosition(24, 2)));
        // Row 1 and a column that is a modifier (2 to 16): F3 with modifiers, ...
        assert_eq!(one(b"\x1b[1;2R"), with(KeyCode::F(3), true, false, false));
        assert_eq!(one(b"\x1b[1;5R"), with(KeyCode::F(3), false, false, true));
        assert_eq!(one(b"\x1b[1;16R"), with(KeyCode::F(3), true, true, true));
        assert_eq!(one(b"\x1b[1;17R"), reply(Reply::CursorPosition(1, 17)));
        // ... unless a report is expected: then every one is a report.
        for (bytes, row, col) in [
            (&b"\x1b[1;5R"[..], 1, 5),
            (b"\x1b[1;2R", 1, 2),
            (b"\x1b[1;16R", 1, 16),
        ] {
            assert_eq!(
                decode_with(bytes, false, true),
                Next::Event(bytes.len(), reply(Reply::CursorPosition(row, col)))
            );
        }
        // A key that is not F3 stays a key while a report is expected.
        assert_eq!(
            decode_with(b"\x1b[1;5A", false, true),
            Next::Event(6, with(KeyCode::Up, false, false, true))
        );
        assert_eq!(
            decode_with(b"\x1b[R", false, true),
            Next::Event(3, k(KeyCode::F(3)))
        );
    }

    #[test]
    fn os_commands_are_replies_ended_by_bel_or_st() {
        assert_eq!(
            one(b"\x1b]11;rgb:1e1e/1e1e/2e2e\x07"),
            reply(Reply::Osc(11, "rgb:1e1e/1e1e/2e2e".into()))
        );
        assert_eq!(
            one(b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\"),
            reply(Reply::Osc(11, "rgb:ffff/ffff/ffff".into()))
        );
        // The text may hold semicolons, and be empty; a code with no text has no semicolon.
        assert_eq!(
            one(b"\x1b]52;c;aGk=\x07"),
            reply(Reply::Osc(52, "c;aGk=".into()))
        );
        assert_eq!(one(b"\x1b]4;1;\x07"), reply(Reply::Osc(4, "1;".into())));
        assert_eq!(one(b"\x1b]104\x07"), reply(Reply::Osc(104, String::new())));
        assert_eq!(
            one(b"\x1b]104\x1b\\"),
            reply(Reply::Osc(104, String::new()))
        );
        // What follows is read afresh.
        assert_eq!(
            all(b"x\x1b]10;rgb:0/0/0\x07y"),
            vec![ch('x'), reply(Reply::Osc(10, "rgb:0/0/0".into())), ch('y')]
        );
        // Text that is not UTF-8 is replaced.
        assert_eq!(
            one(b"\x1b]2;a\xffb\x07"),
            reply(Reply::Osc(2, "a\u{fffd}b".into()))
        );
    }

    #[test]
    fn an_os_command_that_is_cut_is_waited_for_and_alt_right_bracket_is_still_a_key() {
        // Once the number is followed by `;` the rest is waited for without a deadline.
        for partial in [
            &b"\x1b]11;"[..],
            b"\x1b]11;rgb:1/2/3",
            b"\x1b]11;rgb:1/2/3\x1b",
        ] {
            assert_eq!(
                needs(partial),
                Need {
                    resolves_alone: false
                },
                "{partial:?}"
            );
        }
        // `Esc ]` and a number may be Alt-] and keys: a short wait, and then they are.
        for partial in [&b"\x1b]"[..], b"\x1b]1", b"\x1b]11"] {
            assert_eq!(
                needs(partial),
                Need {
                    resolves_alone: true
                },
                "{partial:?}"
            );
        }
        assert_eq!(
            all(b"\x1b]11"),
            vec![
                with(KeyCode::Char(']'), false, true, false),
                ch('1'),
                ch('1')
            ]
        );
        assert_eq!(
            all(b"\x1b]x"),
            vec![with(KeyCode::Char(']'), false, true, false), ch('x')]
        );
        // An unfinished string at the end of the input is an `Esc` and keys.
        assert_eq!(all(b"\x1b]1;a")[0], k(KeyCode::Esc));
        // A string that holds an escape that does not end it is not a sequence.
        assert_eq!(
            decode(b"\x1b]1;a\x1b[A", false),
            Next::Event(1, k(KeyCode::Esc))
        );
        // A string that never ends (a reply cut off, or Alt-] and a number typed quickly) does
        // not swallow the keys typed after it: a control key such as Enter or Ctrl-C ends it,
        // and everything is a key.
        for (bytes, last) in [
            (&b"\x1b]11;ab\r"[..], KeyCode::Enter),
            (b"\x1b]11;ab\x03", KeyCode::Char('c')),
            (b"\x1bP1$rab\x7f", KeyCode::Backspace),
            (b"\x1b_Gab\t", KeyCode::Tab),
        ] {
            let keys = all(bytes);
            assert_eq!(keys[0], k(KeyCode::Esc), "{bytes:?}");
            assert_eq!(keys.len(), bytes.len(), "{bytes:?}: {keys:?}");
            match keys.last() {
                Some(Event::Key(key)) => assert_eq!(key.code, last, "{bytes:?}"),
                other => panic!("{bytes:?}: {other:?}"),
            }
        }
        assert_eq!(
            decode(b"\x1b]11;ab\x03", false),
            Next::Event(1, k(KeyCode::Esc))
        );
        // A runaway string is not waited for for ever.
        let mut long = b"\x1b]1;".to_vec();
        long.resize(long.len() + STRING_MAX + 10, b'a');
        assert_eq!(decode(&long, false), Next::Event(1, k(KeyCode::Esc)));
    }

    #[test]
    fn dcs_and_kitty_graphics_replies_are_other_replies_with_their_text() {
        // XTVERSION, DECRQSS and XTGETTCAP.
        for bytes in [
            &b"\x1bP>|xterm(388)\x1b\\"[..],
            b"\x1bP1$r0m\x1b\\",
            b"\x1bP0$r\x1b\\",
            b"\x1bP1+r544e=787465726d\x1b\\",
            b"\x1b_Gi=31;OK\x1b\\",
        ] {
            assert_eq!(
                one(bytes),
                reply(Reply::Other(String::from_utf8(bytes.to_vec()).unwrap())),
                "{bytes:?}"
            );
        }
        // BEL does not end them (it is no part of one either: what came is an `Esc` and keys).
        // Alt-Shift-P and Alt-_ before other characters are keys.
        assert!(matches!(decode(b"\x1bP>|a", false), Next::Need(_)));
        assert_eq!(
            decode(b"\x1bP>|a\x07", false),
            Next::Event(1, k(KeyCode::Esc))
        );
        assert_eq!(
            all(b"\x1bPx"),
            vec![with(KeyCode::Char('P'), false, true, false), ch('x')]
        );
        assert_eq!(
            all(b"\x1b_x"),
            vec![with(KeyCode::Char('_'), false, true, false), ch('x')]
        );
    }

    #[test]
    fn the_other_reports_of_the_terminal_are_other_replies() {
        assert_eq!(one(b"\x1b[0n"), reply(Reply::Other("\x1b[0n".into())));
        // A device attributes reply without the `?` that VT100 and VT220 put there.
        assert_eq!(
            one(b"\x1b[62;22c"),
            reply(Reply::Other("\x1b[62;22c".into()))
        );
        assert_eq!(
            one(b"\x1b[8;24;80t"),
            reply(Reply::Other("\x1b[8;24;80t".into()))
        );
        assert_eq!(one(b"\x1b[?6;1S"), reply(Reply::Other("\x1b[?6;1S".into())));
        // A mouse report is not a reply: it is dropped.
        assert_eq!(decode(b"\x1b[<0;10;5M", false), Next::Skip(10));
    }

    /// Whatever is cut short of a whole sequence asks for more, never gives a shorter event.
    #[test]
    fn a_sequence_cut_anywhere_asks_for_more_and_the_whole_one_is_taken_with_what_follows() {
        let sequences: &[(&[u8], Event)] = &[
            (b"\x1b[A", k(KeyCode::Up)),
            (b"\x1bOP", k(KeyCode::F(1))),
            (b"\x1b[1;5C", with(KeyCode::Right, false, false, true)),
            (b"\x1b[3~", k(KeyCode::Delete)),
            (b"\x1b[24;2~", with(KeyCode::F(12), true, false, false)),
            (b"\x1b[99;5u", with(KeyCode::Char('c'), false, false, true)),
            (
                b"\x1b[97:65;2u",
                with(KeyCode::Char('A'), true, false, false),
            ),
            (b"\x1b[I", Event::Focus(true)),
            (b"\x1b[?2026;1$y", reply(Reply::Mode(2026, 1))),
            (b"\x1b[?1u", reply(Reply::KittyFlags(1))),
            (
                b"\x1b[?62;22c",
                reply(Reply::DeviceAttributes(vec![62, 22])),
            ),
            (b"\x1b[12;40R", reply(Reply::CursorPosition(12, 40))),
            (
                b"\x1b]11;rgb:1/2/3\x07",
                reply(Reply::Osc(11, "rgb:1/2/3".into())),
            ),
            (
                b"\x1b]11;rgb:1/2/3\x1b\\",
                reply(Reply::Osc(11, "rgb:1/2/3".into())),
            ),
            (b"\x1b[200~hi\x1b[201~", Event::Paste("hi".into())),
            (
                "\x1bé".as_bytes(),
                with(KeyCode::Char('é'), false, true, false),
            ),
            ("😀".as_bytes(), ch('😀')),
        ];
        for (bytes, event) in sequences {
            for cut in 1..bytes.len() {
                assert!(
                    matches!(decode(&bytes[..cut], false), Next::Need(_)),
                    "{bytes:?} cut at {cut} gave {:?}",
                    decode(&bytes[..cut], false)
                );
            }
            assert_eq!(
                decode(bytes, false),
                Next::Event(bytes.len(), event.clone())
            );
            let mut longer = bytes.to_vec();
            longer.extend_from_slice(b"zz");
            assert_eq!(
                decode(&longer, false),
                Next::Event(bytes.len(), event.clone()),
                "{bytes:?} followed by more"
            );
        }
    }
}
