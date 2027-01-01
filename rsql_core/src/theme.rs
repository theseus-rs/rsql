//! Fast, bounded terminal background and OS appearance detection.

use dark_light::Mode;
use std::env;
use std::time::Duration;

/// Detects whether the active terminal or OS appearance is light or dark.
///
/// Detection order:
/// 1. `COLORFGBG` environment variable (instant, zero I/O).
/// 2. Bounded OSC 11 terminal background query on interactive TTYs (strictly bounded by `timeout`,
///    with zero trailing sleep).
/// 3. Operating system light/dark preference via [`dark_light::detect`].
#[must_use]
pub(crate) fn detect_theme_mode(timeout: Duration) -> Mode {
    let colorfgbg = env::var("COLORFGBG").ok();
    detect_theme_mode_with(
        colorfgbg.as_deref(),
        || query_osc11_mode_platform(timeout),
        || dark_light::detect().unwrap_or(Mode::Unspecified),
    )
}

fn detect_theme_mode_with(
    colorfgbg: Option<&str>,
    query_osc11: impl FnOnce() -> Option<Mode>,
    detect_os: impl FnOnce() -> Mode,
) -> Mode {
    if let Some(mode) = colorfgbg.and_then(parse_colorfgbg) {
        return mode;
    }
    if let Some(mode) = query_osc11() {
        return mode;
    }
    detect_os()
}

#[cfg(not(target_family = "wasm"))]
fn query_osc11_mode_platform(timeout: Duration) -> Option<Mode> {
    query_osc11_mode(timeout)
}

#[cfg(target_family = "wasm")]
const fn query_osc11_mode_platform(_timeout: Duration) -> Option<Mode> {
    None
}

/// Parses an rxvt/iTerm2/Konsole `COLORFGBG` value (e.g. `"15;0"` or `"0;15"`).
fn parse_colorfgbg(value: &str) -> Option<Mode> {
    let (fg, bg) = value.rsplit_once(';')?;
    if fg.trim().is_empty() {
        return None;
    }
    let bg = bg.trim().parse::<u8>().ok()?;
    let (r, g, b): (u16, u16, u16) = match bg {
        0 => (0, 0, 0),
        1 => (205, 0, 0),
        2 => (0, 205, 0),
        3 => (205, 205, 0),
        4 => (0, 0, 238),
        5 => (205, 0, 205),
        6 => (0, 205, 205),
        7 => (229, 229, 229),
        8 => (127, 127, 127),
        9 => (255, 0, 0),
        10 => (0, 255, 0),
        11 => (255, 255, 0),
        12 => (92, 92, 255),
        13 => (255, 0, 255),
        14 => (0, 255, 255),
        15 => (255, 255, 255),
        _ => return None,
    };
    Some(rgb_to_mode(r * 256, g * 256, b * 256))
}

/// Classifies a 16-bit-per-channel RGB color as light or dark using ITU-R BT.601 luminance.
const fn rgb_to_mode(r: u16, g: u16, b: u16) -> Mode {
    let luminance = (r as u64) * 299 + (g as u64) * 587 + (b as u64) * 114;
    if luminance > 32_768_000 {
        Mode::Light
    } else {
        Mode::Dark
    }
}

/// Finds the slice immediately following an ASCII case-insensitive `"rgb:"` prefix.
fn find_rgb_prefix(response: &str) -> Option<&str> {
    response
        .as_bytes()
        .windows(4)
        .enumerate()
        .find_map(|(idx, window)| {
            window
                .eq_ignore_ascii_case(b"rgb:")
                .then(|| response.get(idx + 4..))
                .flatten()
        })
}

/// Parses an X11 `rgb:r/g/b` color specifier (1–4 hex digits per channel) from a terminal response.
fn parse_osc11_response(response: &str) -> Option<Mode> {
    let rgb_part = find_rgb_prefix(response)?;
    let mut parts = rgb_part.splitn(3, '/');
    let r_hex = parts.next()?;
    let g_hex = parts.next()?;
    let b_raw = parts.next()?;

    let frag_len = r_hex.len();
    if !(1..=4).contains(&frag_len) || g_hex.len() != frag_len {
        return None;
    }
    let b_hex = b_raw.get(..frag_len)?;

    let r = decode_x11_channel(r_hex)?;
    let g = decode_x11_channel(g_hex)?;
    let b = decode_x11_channel(b_hex)?;
    Some(rgb_to_mode(r, g, b))
}

fn decode_x11_channel(hex: &str) -> Option<u16> {
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let len = u32::try_from(hex.len()).ok()?;
    if !(1..=4).contains(&len) {
        return None;
    }
    let value = u16::from_str_radix(hex, 16).ok()?;
    Some(value << ((4 - len) * 4))
}

#[cfg(not(target_family = "wasm"))]
struct RawModeGuard<D: FnMut(), F: FnMut()> {
    raw_before: bool,
    drain: D,
    disable: F,
}

#[cfg(not(target_family = "wasm"))]
impl<D: FnMut(), F: FnMut()> RawModeGuard<D, F> {
    fn acquire_with(
        is_enabled: impl FnOnce() -> std::io::Result<bool>,
        enable: impl FnOnce() -> std::io::Result<()>,
        drain: D,
        disable: F,
    ) -> std::io::Result<Self> {
        let raw_before = is_enabled()?;
        if !raw_before {
            enable()?;
        }
        Ok(Self {
            raw_before,
            drain,
            disable,
        })
    }
}

#[cfg(not(target_family = "wasm"))]
impl<D: FnMut(), F: FnMut()> Drop for RawModeGuard<D, F> {
    fn drop(&mut self) {
        (self.drain)();
        if !self.raw_before {
            (self.disable)();
        }
    }
}

#[cfg(not(target_family = "wasm"))]
const MAX_DRAINED_EVENTS: usize = 64;

#[cfg(not(target_family = "wasm"))]
fn drain_pending_events_with<P, R, E>(mut poll: P, mut read: R)
where
    P: FnMut(Duration) -> std::io::Result<bool>,
    R: FnMut() -> std::io::Result<E>,
{
    for _ in 0..MAX_DRAINED_EVENTS {
        if !poll(Duration::ZERO).unwrap_or(false) || read().is_err() {
            break;
        }
    }
}

#[cfg(not(target_family = "wasm"))]
fn osc11_query_sequence() -> &'static str {
    osc11_query_sequence_for(
        env::var_os("TMUX").is_some(),
        env::var("TERM").ok().as_deref(),
    )
}

#[cfg(not(target_family = "wasm"))]
fn osc11_query_sequence_for(has_tmux: bool, term: Option<&str>) -> &'static str {
    if has_tmux || term.is_some_and(|term| term.starts_with("tmux-")) {
        "\x1bPtmux;\x1b\x1b]11;?\x07\x1b\\"
    } else if term.is_some_and(|term| term.starts_with("screen")) {
        "\x1bP\x1b]11;?\x07\x1b\\"
    } else {
        "\x1b]11;?\x1b\\"
    }
}

#[cfg(not(target_family = "wasm"))]
fn can_query_osc11(inside_emacs: bool, term: Option<&str>, all_streams_tty: bool) -> bool {
    !inside_emacs
        && all_streams_tty
        && !term.is_some_and(|value| value.trim().eq_ignore_ascii_case("dumb"))
}

#[cfg(not(target_family = "wasm"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Osc11EventAction {
    Continue,
    Terminated,
}

#[cfg(not(target_family = "wasm"))]
fn consume_osc11_event(event: &crossterm::event::Event, response: &mut String) -> Osc11EventAction {
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

    let Event::Key(key_event) = event else {
        return Osc11EventAction::Continue;
    };
    if key_event.kind != KeyEventKind::Press {
        return Osc11EventAction::Continue;
    }

    match (key_event.code, key_event.modifiers) {
        (KeyCode::Char('\\'), KeyModifiers::ALT | KeyModifiers::NONE)
        | (KeyCode::Char('g'), KeyModifiers::CONTROL)
        | (KeyCode::Char('\u{0007}'), KeyModifiers::NONE | KeyModifiers::CONTROL) => {
            Osc11EventAction::Terminated
        }
        (KeyCode::Char(ch), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
            response.push(ch);
            Osc11EventAction::Continue
        }
        _ => Osc11EventAction::Continue,
    }
}

#[cfg(not(target_family = "wasm"))]
fn read_osc11_response_with<P, R>(timeout: Duration, mut poll: P, mut read: R) -> Option<Mode>
where
    P: FnMut(Duration) -> std::io::Result<bool>,
    R: FnMut() -> std::io::Result<crossterm::event::Event>,
{
    use std::time::Instant;

    let deadline = Instant::now() + timeout;
    let mut response = String::new();

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || !poll(remaining).ok()? {
            break;
        }
        let event = read().ok()?;
        if consume_osc11_event(&event, &mut response) == Osc11EventAction::Terminated {
            return parse_osc11_response(&response);
        }
    }

    parse_osc11_response(&response)
}

#[cfg(not(target_family = "wasm"))]
fn query_osc11_mode_with<W, A, G, P, R>(
    timeout: Duration,
    acquire_guard: A,
    writer: &mut W,
    query: &str,
    poll: P,
    read: R,
) -> Option<Mode>
where
    W: std::io::Write,
    A: FnOnce() -> std::io::Result<G>,
    P: FnMut(Duration) -> std::io::Result<bool>,
    R: FnMut() -> std::io::Result<crossterm::event::Event>,
{
    let _guard = acquire_guard().ok()?;
    writer.write_all(query.as_bytes()).ok()?;
    writer.flush().ok()?;
    read_osc11_response_with(timeout, poll, read)
}

#[cfg(not(target_family = "wasm"))]
fn query_osc11_mode(timeout: Duration) -> Option<Mode> {
    use crossterm::event::{poll, read};
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode, is_raw_mode_enabled};
    use std::io::{self, IsTerminal};

    let all_tty =
        io::stdin().is_terminal() && io::stdout().is_terminal() && io::stderr().is_terminal();
    if !can_query_osc11(
        env::var_os("INSIDE_EMACS").is_some(),
        env::var("TERM").ok().as_deref(),
        all_tty,
    ) {
        return None;
    }
    #[cfg(windows)]
    if !crossterm::ansi_support::supports_ansi() {
        return None;
    }

    let drain = || drain_pending_events_with(poll, read);
    let off = || drop(disable_raw_mode());
    let acquire = || RawModeGuard::acquire_with(is_raw_mode_enabled, enable_raw_mode, drain, off);
    let query = osc11_query_sequence();
    query_osc11_mode_with(timeout, acquire, &mut io::stderr(), query, poll, read)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_theme_mode_order() {
        assert_eq!(
            detect_theme_mode_with(Some("15;0"), || Some(Mode::Light), || Mode::Light,),
            Mode::Dark
        );
        assert_eq!(
            detect_theme_mode_with(None, || Some(Mode::Light), || Mode::Dark),
            Mode::Light
        );
        assert_eq!(
            detect_theme_mode_with(Some("invalid"), || None, || Mode::Unspecified),
            Mode::Unspecified
        );
        assert!(matches!(
            detect_theme_mode(Duration::from_millis(1)),
            Mode::Dark | Mode::Light | Mode::Unspecified
        ));
    }

    #[test]
    fn test_parse_colorfgbg() {
        for bg in 0..=15u8 {
            assert!(parse_colorfgbg(&format!("15;{bg}")).is_some());
        }
        assert_eq!(parse_colorfgbg("15;0"), Some(Mode::Dark));
        assert_eq!(parse_colorfgbg("0;15"), Some(Mode::Light));
        assert_eq!(parse_colorfgbg("7;default;0"), Some(Mode::Dark));
        assert_eq!(parse_colorfgbg("0;7"), Some(Mode::Light));
        assert_eq!(parse_colorfgbg("15"), None);
        assert_eq!(parse_colorfgbg("0"), None);
        assert_eq!(parse_colorfgbg(";15"), None);
        assert_eq!(parse_colorfgbg(""), None);
        assert_eq!(parse_colorfgbg("15;99"), None);
        assert_eq!(parse_colorfgbg("invalid"), None);
    }

    #[test]
    fn test_parse_osc11_response() {
        assert_eq!(
            parse_osc11_response("]11;rgb:1e1e/1e1e/1e1e"),
            Some(Mode::Dark)
        );
        assert_eq!(
            parse_osc11_response("]11;rgb:ffff/ffff/ffff"),
            Some(Mode::Light)
        );
        assert_eq!(
            parse_osc11_response("]11;rgb:FFFF/FFFF/FFFF"),
            Some(Mode::Light)
        );
        assert_eq!(
            parse_osc11_response("]11;rgb:F0F0/F0F0/F0F0"),
            Some(Mode::Light)
        );
        assert_eq!(
            parse_osc11_response("]11;RGB:F0F0/F0F0/F0F0"),
            Some(Mode::Light)
        );
        assert_eq!(
            parse_osc11_response("]11;Rgb:0A0A/0B0B/0C0C"),
            Some(Mode::Dark)
        );
        assert_eq!(
            parse_osc11_response("€]11;RGB:ffff/ffff/ffff"),
            Some(Mode::Light)
        );
        assert_eq!(
            parse_osc11_response("]11;rgb:00/00/00trailing"),
            Some(Mode::Dark)
        );
        assert_eq!(parse_osc11_response("]11;rgb:f/f/f"), Some(Mode::Light));
        assert_eq!(parse_osc11_response("]11;rgb:12/345/67"), None);
        assert_eq!(parse_osc11_response("]11;rgb:+f/+f/+f"), None);
        assert_eq!(parse_osc11_response("no-rgb-here"), None);
    }

    #[test]
    fn test_decode_x11_channel() {
        assert_eq!(decode_x11_channel("0"), Some(0x0000));
        assert_eq!(decode_x11_channel("f"), Some(0xf000));
        assert_eq!(decode_x11_channel("F"), Some(0xf000));
        assert_eq!(decode_x11_channel("ff"), Some(0xff00));
        assert_eq!(decode_x11_channel("fff"), Some(0xfff0));
        assert_eq!(decode_x11_channel("ffff"), Some(0xffff));
        assert_eq!(decode_x11_channel("F0F0"), Some(0xf0f0));
        assert_eq!(decode_x11_channel(""), None);
        assert_eq!(decode_x11_channel("12345"), None);
        assert_eq!(decode_x11_channel("zz"), None);
        assert_eq!(decode_x11_channel("+f"), None);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn test_osc11_query_and_drain_helpers() {
        assert_eq!(
            osc11_query_sequence_for(true, Some("xterm-256color")),
            "\x1bPtmux;\x1b\x1b]11;?\x07\x1b\\"
        );
        assert_eq!(
            osc11_query_sequence_for(false, Some("tmux-256color")),
            "\x1bPtmux;\x1b\x1b]11;?\x07\x1b\\"
        );
        assert_eq!(
            osc11_query_sequence_for(false, Some("screen-256color")),
            "\x1bP\x1b]11;?\x07\x1b\\"
        );
        assert_eq!(
            osc11_query_sequence_for(false, Some("xterm-256color")),
            "\x1b]11;?\x1b\\"
        );
        assert_ne!(osc11_query_sequence(), "");

        assert!(can_query_osc11(false, Some("xterm-256color"), true));
        assert!(can_query_osc11(false, None, true));
        assert!(!can_query_osc11(true, Some("xterm-256color"), true));
        assert!(!can_query_osc11(false, Some("dumb"), true));
        assert!(!can_query_osc11(false, Some(" DUMB "), true));
        assert!(!can_query_osc11(false, Some("xterm-256color"), false));

        let mut remaining = 2u8;
        let mut drained = 0usize;
        drain_pending_events_with(
            |_| {
                let has_more = remaining > 0;
                remaining = remaining.saturating_sub(1);
                Ok(has_more)
            },
            || {
                drained += 1;
                Ok(())
            },
        );
        assert_eq!(drained, 2);

        let mut capped = 0usize;
        drain_pending_events_with(
            |_| Ok(true),
            || {
                capped += 1;
                Ok(())
            },
        );
        assert_eq!(capped, MAX_DRAINED_EVENTS);

        drain_pending_events_with(
            |_| Ok(true),
            || Err::<(), _>(std::io::Error::other("read failed")),
        );
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn test_consume_osc11_event_accepts_shift_and_ignores_release_and_repeat() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

        let payload = "]11;RGB:F0F0/F0F0/F0F0";
        let mut events = Vec::new();
        for ch in payload.chars() {
            let modifiers = if ch.is_ascii_uppercase() || ch == ':' {
                KeyModifiers::SHIFT
            } else {
                KeyModifiers::NONE
            };
            events.push(Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char(ch),
                modifiers,
                KeyEventKind::Press,
            )));
            events.push(Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char(ch),
                modifiers,
                KeyEventKind::Repeat,
            )));
            events.push(Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char(ch),
                modifiers,
                KeyEventKind::Release,
            )));
        }
        // Release of terminator must be ignored; Press terminates cleanly.
        events.push(Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('\\'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        )));
        events.push(Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('\\'),
            KeyModifiers::ALT,
            KeyEventKind::Press,
        )));

        let mut response = String::new();
        let mut terminated = false;
        for event in &events {
            if consume_osc11_event(event, &mut response) == Osc11EventAction::Terminated {
                terminated = true;
                break;
            }
        }

        assert!(terminated);
        assert_eq!(response, payload);
        assert_eq!(parse_osc11_response(&response), Some(Mode::Light));
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn test_consume_osc11_event_terminators() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

        for (code, modifiers) in [
            (KeyCode::Char('\\'), KeyModifiers::ALT),
            (KeyCode::Char('\\'), KeyModifiers::NONE),
            (KeyCode::Char('g'), KeyModifiers::CONTROL),
            (KeyCode::Char('\u{0007}'), KeyModifiers::NONE),
            (KeyCode::Char('\u{0007}'), KeyModifiers::CONTROL),
        ] {
            let mut response = String::new();
            let release = Event::Key(KeyEvent::new_with_kind(
                code,
                modifiers,
                KeyEventKind::Release,
            ));
            assert_eq!(
                consume_osc11_event(&release, &mut response),
                Osc11EventAction::Continue
            );
            let press = Event::Key(KeyEvent::new_with_kind(
                code,
                modifiers,
                KeyEventKind::Press,
            ));
            assert_eq!(
                consume_osc11_event(&press, &mut response),
                Osc11EventAction::Terminated
            );
        }
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn test_read_osc11_response_with() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use std::cell::RefCell;
        use std::collections::VecDeque;

        fn pop_event(queue: &RefCell<VecDeque<Event>>) -> std::io::Result<Event> {
            queue
                .borrow_mut()
                .pop_front()
                .ok_or_else(|| std::io::Error::other("empty"))
        }

        let mut dark_queue: VecDeque<Event> = VecDeque::new();
        dark_queue.push_back(Event::FocusGained);
        dark_queue.push_back(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        for ch in "]11;rgb:1e1e/1e1e/1e1e".chars() {
            dark_queue.push_back(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        dark_queue.push_back(Event::Key(KeyEvent::new(
            KeyCode::Char('\\'),
            KeyModifiers::ALT,
        )));
        let dark_events = RefCell::new(dark_queue);
        assert_eq!(
            read_osc11_response_with(
                Duration::from_secs(1),
                |_| Ok(!dark_events.borrow().is_empty()),
                || pop_event(&dark_events),
            ),
            Some(Mode::Dark)
        );

        let mut bel_queue: VecDeque<Event> = "]11;rgb:ffff/ffff/ffff"
            .chars()
            .map(|ch| Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)))
            .collect();
        bel_queue.push_back(Event::Key(KeyEvent::new(
            KeyCode::Char('\u{0007}'),
            KeyModifiers::NONE,
        )));
        let bel_events = RefCell::new(bel_queue);
        assert_eq!(
            read_osc11_response_with(
                Duration::from_secs(1),
                |_| Ok(!bel_events.borrow().is_empty()),
                || pop_event(&bel_events),
            ),
            Some(Mode::Light)
        );

        // Read error from empty queue returns None
        let empty_events = RefCell::new(VecDeque::new());
        let read_empty = || pop_event(&empty_events);
        assert_eq!(
            read_osc11_response_with(Duration::from_secs(1), |_| Ok(true), read_empty),
            None
        );

        // Timeout / zero-duration returns None when no response arrived
        let poll_timeout = |_| Ok(false);
        assert_eq!(
            read_osc11_response_with(Duration::ZERO, poll_timeout, read_empty),
            None
        );
        assert_eq!(
            read_osc11_response_with(Duration::from_secs(1), poll_timeout, read_empty),
            None
        );
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn test_raw_mode_guard_and_query_osc11_mode_with() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use std::cell::RefCell;
        use std::collections::VecDeque;

        // RawModeGuard when raw mode was previously disabled: enables on acquire, drains & disables on drop
        let enabled = RefCell::new(false);
        let drained = RefCell::new(false);
        let disabled = RefCell::new(false);
        let mark_disabled = || *disabled.borrow_mut() = true;
        let guard = RawModeGuard::acquire_with(
            || Ok(false),
            || {
                *enabled.borrow_mut() = true;
                Ok(())
            },
            || *drained.borrow_mut() = true,
            mark_disabled,
        )
        .expect("guard");
        assert!(*enabled.borrow());
        drop(guard);
        assert!(*drained.borrow());
        assert!(*disabled.borrow());

        // RawModeGuard when raw mode was already enabled: skips enable and disable, still drains
        let drained_already = RefCell::new(false);
        *disabled.borrow_mut() = false;
        let noop_enable = || Ok(());
        let noop = || {};
        let guard = RawModeGuard::acquire_with(
            || Ok(true),
            noop_enable,
            || *drained_already.borrow_mut() = true,
            mark_disabled,
        )
        .expect("guard");
        drop(guard);
        assert!(*drained_already.borrow());
        assert!(!*disabled.borrow());

        // Error during acquire propagates
        assert!(
            RawModeGuard::acquire_with(
                || Err(std::io::Error::other("raw check failed")),
                noop_enable,
                noop,
                noop,
            )
            .is_err()
        );
        assert!(noop_enable().is_ok());
        noop();

        // query_osc11_mode_with writes query and parses response
        let mut out = Vec::new();
        let mut queue: VecDeque<Event> = "]11;rgb:ffff/ffff/ffff"
            .chars()
            .map(|ch| Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)))
            .collect();
        queue.push_back(Event::Key(KeyEvent::new(
            KeyCode::Char('\u{0007}'),
            KeyModifiers::NONE,
        )));
        let events = RefCell::new(queue);
        let poll_queue = |_: Duration| Ok(!events.borrow().is_empty());
        let read_queue = || {
            events
                .borrow_mut()
                .pop_front()
                .ok_or_else(|| std::io::Error::other("empty"))
        };
        let mode = query_osc11_mode_with(
            Duration::from_secs(1),
            || Ok(()),
            &mut out,
            "\x1b]11;?\x1b\\",
            poll_queue,
            read_queue,
        );
        assert_eq!(mode, Some(Mode::Light));
        assert_eq!(out, b"\x1b]11;?\x1b\\");
        assert!(read_queue().is_err());

        // Guard acquisition error returns None
        let mut err_out = Vec::new();
        let err_mode = query_osc11_mode_with(
            Duration::from_secs(1),
            || Err::<(), _>(std::io::Error::other("acquire failed")),
            &mut err_out,
            "\x1b]11;?\x1b\\",
            poll_queue,
            read_queue,
        );
        assert_eq!(err_mode, None);
        assert_eq!(err_out, Vec::<u8>::new());
    }
}
