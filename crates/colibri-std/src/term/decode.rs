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
//! - anything else that is well formed (mouse reports, replies to queries such as the cursor's
//!   position, `CSI row ; col R`) is skipped.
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
pub(crate) fn decode(buf: &[u8], flush: bool) -> Next {
    match buf.first() {
        None => Next::Need(Need {
            resolves_alone: false,
        }),
        Some(0x1b) => escape(buf, flush),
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
fn escape(buf: &[u8], flush: bool) -> Next {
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
        b'[' => match csi(buf, flush) {
            Csi::Done(next) => next,
            Csi::Need => lone(),
            Csi::Bad => key(1, KeyCode::Esc),
        },
        b'O' => match ss3(buf) {
            Some(next) => next,
            None => lone(),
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
            Some(b'[' | b'O') => match escape(&buf[1..], false) {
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
        _ => {
            // `Esc` before a key: that key with Alt. What follows is looked at without `flush`:
            // when the wait is over, an `Esc` that is not followed by a whole key is a key press
            // of its own (and Alt-Esc, sent as two, is the one case that is not).
            match decode(&buf[1..], false) {
                Next::Event(n, Event::Key(mut k)) => {
                    k.alt = true;
                    Next::Event(n + 1, Event::Key(k))
                }
                Next::Event(n, other) => Next::Event(n + 1, other),
                Next::Skip(n) => Next::Skip(n + 1),
                Next::Need(_) => lone(),
            }
        }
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

/// `Esc [`, parameters, intermediate bytes and a final byte.
fn csi(buf: &[u8], flush: bool) -> Csi {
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
    // A private marker (`<`, `=`, `>`, `?`) is a mouse report or a reply to a query.
    if raw.first().is_some_and(|b| (0x3c..=0x3f).contains(b)) || params_end != i {
        return Csi::Done(Next::Skip(n));
    }
    let params = Params::parse(raw);
    let mods = Mods::from_param(params.get(1, 0));
    // A key with a letter for its final byte has no first number, or 1 (`CSI 1 ; 5 A`):
    // another number is something else, such as the reply to a query of the cursor's position
    // (`CSI 12 ; 40 R`, which would otherwise be F3).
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
        assert_eq!(decode(b"\x1b[?62;22c", false), Next::Skip(9));
        assert_eq!(decode(b"\x1b[5y", false), Next::Skip(4));
        assert_eq!(decode(b"\x1b[99~", false), Next::Skip(5));
        assert_eq!(decode(b"\x1bOz", false), Next::Skip(3));
        // A private marker or an intermediate byte makes it another sequence, even when its final
        // byte is a key's: the reply to a query of the Kitty protocol's level is not the key `a`.
        assert_eq!(decode(b"\x1b[?97u", false), Next::Skip(6));
        assert_eq!(decode(b"\x1b[>1;5A", false), Next::Skip(7));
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
    fn the_reply_to_a_cursor_position_query_is_not_a_key() {
        // `CSI row ; col R` is F3 by its final byte; a key's first number is 1 or nothing.
        assert_eq!(all(b"\x1b[12;40Rq"), vec![ch('q')]);
        assert_eq!(all(b"\x1b[3Aq"), vec![ch('q')]);
        assert_eq!(one(b"\x1b[1;5R"), with(KeyCode::F(3), false, false, true));
        assert_eq!(one(b"\x1b[R"), k(KeyCode::F(3)));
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
