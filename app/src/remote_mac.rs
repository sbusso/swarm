//! Being controlled on macOS (see `remote`): what's sent is done with
//! Quartz events (`CGEventPost`), on the main display (the one with the
//! menu bar: the one shared).
//!
//! - macOS lets a program do this only once it's been allowed to, in
//!   System Settings › Privacy & Security › Accessibility: until then
//!   whoever asks is told so, and macOS is asked to offer it (it does,
//!   once).
//! - Characters typed go as Unicode, whatever the keyboard here: a UK `£`
//!   comes out as `£` on a US one. Keys held and shortcuts go as the keys
//!   of a US keyboard (see `ansi`).
//! - Your own mouse and keys are told from ours by a listen-only event
//!   tap on a thread of its own: everything we send is marked
//!   (`EventSourceUserData`), and anything not marked is yours.

use crate::remote::Injector;
use anyhow::{Context, Result};
use objc2_core_foundation::{kCFRunLoopDefaultMode, CFMachPort, CFRetained, CFRunLoop, CGPoint, CGRect};
use objc2_core_graphics::{
    CGDisplayBounds, CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventTapProxy,
    CGEventType, CGKeyCode, CGMainDisplayID, CGMouseButton, CGPreflightPostEventAccess, CGRequestPostEventAccess, CGScrollEventUnit,
};
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use swarm_core::lock::Locked;
use swarm_core::remote::{keys, BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT};

/// Marks what we send, for the tap (`EventSourceUserData`): "swrm".
const OURS: i64 = 0x7377_726d;
/// Presses of a button this close together, and this near, are a double
/// click (or more). macOS's own default; the setting itself is AppKit's
/// (`NSEvent.doubleClickInterval`), not read here.
const DOUBLE_CLICK: Duration = Duration::from_millis(500);
const DOUBLE_CLICK_NEAR: f64 = 4.0;

const NOT_ALLOWED: &str = "Swarm isn't allowed to control this Mac: allow it in System Settings › Privacy & Security › Accessibility (for the swarm command, the terminal it runs in), then ask again";
const NO_LONGER_ALLOWED: &str = "Swarm's no longer allowed to control this Mac (System Settings › Privacy & Security › Accessibility)";

/// When our own mouse or keys were last used, for the injector.
type Seen = Arc<Mutex<Option<Instant>>>;

pub struct MacInjector {
    /// The keys pressed for them, by what was sent, and the key pressed
    /// for each (let go the same, whatever's changed since).
    pressed: HashMap<char, Key>,
    buttons: Vec<u8>,
    /// Where the pointer was put last (mouse events need a place).
    at: CGPoint,
    clicks: Clicks,
    /// Wheel turned short of a notch, in 120ths, across and down.
    wheel: (i32, i32),
    seen: Seen,
    done: Arc<AtomicBool>,
    watcher: Option<std::thread::JoinHandle<()>>,
}

/// A key as macOS has it: a virtual key (`kVK_*`), or (`unicode`) a
/// character with no key of its own here, put in as it is.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Key {
    Code(CGKeyCode),
    Unicode(char),
}

impl MacInjector {
    pub fn open() -> Result<MacInjector> {
        if !CGPreflightPostEventAccess() {
            // Adds Swarm to the list in System Settings, and asks once.
            CGRequestPostEventAccess();
            anyhow::bail!(NOT_ALLOWED);
        }
        let seen = Seen::default();
        let done = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready) = std::sync::mpsc::channel();
        let (thread_seen, thread_done) = (seen.clone(), done.clone());
        let watcher = std::thread::Builder::new().name("mac-control".into()).spawn(move || watch_input(&thread_seen, &thread_done, ready_tx))?;
        let _ = ready.recv();
        let at = CGEvent::new(None).map(|e| CGEvent::location(Some(&e))).unwrap_or(CGPoint { x: 0.0, y: 0.0 });
        Ok(MacInjector { pressed: HashMap::new(), buttons: Vec::new(), at, clicks: Clicks::default(), wheel: (0, 0), seen, done, watcher: Some(watcher) })
    }

    /// Shift, Control, Option and Command as held for them, for each
    /// event: macOS goes by an event's own flags, not by the keys before.
    fn flags(&self) -> CGEventFlags {
        flags(self.pressed.keys().copied())
    }

    fn mouse(&self, kind: CGEventType, button: CGMouseButton, clicks: Option<i64>) -> Result<()> {
        let event = make(|source| CGEvent::new_mouse_event(source, kind, self.at, button))?;
        if let Some(clicks) = clicks {
            CGEvent::set_integer_value_field(Some(&event), CGEventField::MouseEventClickState, clicks);
        }
        CGEvent::set_flags(Some(&event), self.flags());
        post(&event);
        Ok(())
    }

    fn keyboard(&self, key: Key, down: bool) -> Result<()> {
        let event = match key {
            Key::Code(code) => {
                let event = make(|source| CGEvent::new_keyboard_event(source, code, down))?;
                if is_modifier(code) {
                    CGEvent::set_type(Some(&event), CGEventType::FlagsChanged);
                }
                CGEvent::set_flags(Some(&event), self.flags());
                event
            }
            Key::Unicode(c) => unicode(c, down)?,
        };
        post(&event);
        Ok(())
    }
}

/// A new event from `create`, marked as ours, from a source that doesn't
/// hold back your own mouse and keys after it (macOS does, for a quarter
/// of a second, unless told not to).
fn make(create: impl FnOnce(Option<&CGEventSource>) -> Option<CFRetained<CGEvent>>) -> Result<CFRetained<CGEvent>> {
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState).context("macOS gave no event source")?;
    CGEventSource::set_local_events_suppression_interval(Some(&source), 0.0);
    let event = create(Some(&source)).context("macOS made no event")?;
    CGEvent::set_integer_value_field(Some(&event), CGEventField::EventSourceUserData, OURS);
    Ok(event)
}

fn post(event: &CGEvent) {
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(event));
}

/// A key pressed or let go that puts in `c` as it is, with no modifiers
/// (Shift held for them mustn't make it a shortcut).
fn unicode(c: char, down: bool) -> Result<CFRetained<CGEvent>> {
    let event = make(|source| CGEvent::new_keyboard_event(source, 0, down))?;
    let mut units = [0u16; 2];
    let units = c.encode_utf16(&mut units);
    // SAFETY: `units` holds `units.len()` UTF-16 units for the length of
    // the call, which copies them.
    unsafe { CGEvent::keyboard_set_unicode_string(Some(&event), units.len() as _, units.as_ptr()) };
    CGEvent::set_flags(Some(&event), CGEventFlags::empty());
    Ok(event)
}

/// Where a point of the screen shared (0.0 to 1.0 across and down) is on
/// the display `bounds` covers, in the desktop's points.
fn on_display(x: f64, y: f64, bounds: CGRect) -> CGPoint {
    let (width, height) = ((bounds.size.width - 1.0).max(0.0), (bounds.size.height - 1.0).max(0.0));
    CGPoint { x: bounds.origin.x + x.clamp(0.0, 1.0) * width, y: bounds.origin.y + y.clamp(0.0, 1.0) * height }
}

/// Clicks in a row, for double (and triple) clicks: macOS counts them
/// from what a mouse does, not from what's posted, so it's said with each.
#[derive(Default)]
struct Clicks {
    /// The last press: which button, when, where, and its count.
    last: Option<(u8, Instant, CGPoint, i64)>,
}

impl Clicks {
    /// A press of `button` at `at`: which click in a row it is.
    fn press(&mut self, button: u8, at: CGPoint, now: Instant) -> i64 {
        let count = match self.last {
            Some((b, when, was, count)) if b == button && now.duration_since(when) <= DOUBLE_CLICK && (was.x - at.x).abs() <= DOUBLE_CLICK_NEAR && (was.y - at.y).abs() <= DOUBLE_CLICK_NEAR => count + 1,
            _ => 1,
        };
        self.last = Some((button, now, at, count));
        count
    }

    /// The count the last press of `button` had, for letting it go.
    fn count(&self, button: u8) -> i64 {
        self.last.filter(|(b, ..)| *b == button).map_or(1, |(.., count)| count)
    }
}

/// A button's: macOS's number for it, and its press, let go and drag.
fn mouse_button(button: u8) -> Option<(CGMouseButton, CGEventType, CGEventType, CGEventType)> {
    let other = |n| (CGMouseButton(n), CGEventType::OtherMouseDown, CGEventType::OtherMouseUp, CGEventType::OtherMouseDragged);
    Some(match button {
        BUTTON_LEFT => (CGMouseButton::Left, CGEventType::LeftMouseDown, CGEventType::LeftMouseUp, CGEventType::LeftMouseDragged),
        BUTTON_RIGHT => (CGMouseButton::Right, CGEventType::RightMouseDown, CGEventType::RightMouseUp, CGEventType::RightMouseDragged),
        BUTTON_MIDDLE => other(2),
        BUTTON_BACK => other(3),
        BUTTON_FORWARD => other(4),
        _ => return None,
    })
}

/// The flags for these keys held.
fn flags(held: impl Iterator<Item = char>) -> CGEventFlags {
    held.fold(CGEventFlags::empty(), |flags, key| {
        flags
            | match key {
                keys::SHIFT | keys::SHIFT_R => CGEventFlags::MaskShift,
                keys::CONTROL | keys::CONTROL_R => CGEventFlags::MaskControl,
                keys::ALT | keys::ALT_GR => CGEventFlags::MaskAlternate,
                keys::META | keys::META_R => CGEventFlags::MaskCommand,
                _ => CGEventFlags::empty(),
            }
    })
}

/// Shift, Control, Option and Command, either side: macOS has these
/// change the flags, rather than be pressed.
fn is_modifier(code: CGKeyCode) -> bool {
    (0x36..=0x3e).contains(&code) && code != 0x39
}

/// The virtual key of a key that types nothing (see `keys`), or `None`.
/// The logo key is Command; a PC keyboard's Insert is Help, and its
/// Print Screen, Scroll Lock and Pause are F13, F14 and F15, as macOS has
/// them; F21 to F24 have none.
fn named(key: char) -> Option<CGKeyCode> {
    const F: [CGKeyCode; 20] = [0x7a, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6d, 0x67, 0x6f, 0x69, 0x6b, 0x71, 0x6a, 0x40, 0x4f, 0x50, 0x5a];
    Some(match key {
        keys::BACKSPACE => 0x33,
        keys::TAB => 0x30,
        keys::RETURN => 0x24,
        keys::ESCAPE => 0x35,
        keys::DELETE => 0x75,
        keys::SHIFT => 0x38,
        keys::SHIFT_R => 0x3c,
        keys::CONTROL => 0x3b,
        keys::CONTROL_R => 0x3e,
        keys::ALT => 0x3a,
        keys::ALT_GR => 0x3d,
        keys::CAPS_LOCK => 0x39,
        keys::META => 0x37,
        keys::META_R => 0x36,
        keys::SPACE => 0x31,
        keys::UP => 0x7e,
        keys::DOWN => 0x7d,
        keys::LEFT => 0x7b,
        keys::RIGHT => 0x7c,
        keys::INSERT => 0x72,
        keys::HOME => 0x73,
        keys::END => 0x77,
        keys::PAGE_UP => 0x74,
        keys::PAGE_DOWN => 0x79,
        keys::PRINT_SCREEN => 0x69,
        keys::SCROLL_LOCK => 0x6b,
        keys::PAUSE => 0x71,
        keys::MENU => 0x6e,
        k if (keys::F1..=keys::F24).contains(&k) => *F.get(k as usize - keys::F1 as usize)?,
        _ => return None,
    })
}

/// The virtual key a US keyboard types `c` with, unshifted (`kVK_ANSI_*`).
/// Used for shortcuts: on another layout here, a letter that's elsewhere
/// on it (AZERTY's A and Q, say) is pressed where the US one has it.
/// Reading this Mac's own layout (`UCKeyTranslate`) would fix that, but
/// it must be done on the main thread, and this isn't.
fn ansi(c: char) -> Option<CGKeyCode> {
    Some(match c.to_ascii_lowercase() {
        'a' => 0x00,
        's' => 0x01,
        'd' => 0x02,
        'f' => 0x03,
        'h' => 0x04,
        'g' => 0x05,
        'z' => 0x06,
        'x' => 0x07,
        'c' => 0x08,
        'v' => 0x09,
        'b' => 0x0b,
        'q' => 0x0c,
        'w' => 0x0d,
        'e' => 0x0e,
        'r' => 0x0f,
        'y' => 0x10,
        't' => 0x11,
        '1' => 0x12,
        '2' => 0x13,
        '3' => 0x14,
        '4' => 0x15,
        '6' => 0x16,
        '5' => 0x17,
        '=' => 0x18,
        '9' => 0x19,
        '7' => 0x1a,
        '-' => 0x1b,
        '8' => 0x1c,
        '0' => 0x1d,
        ']' => 0x1e,
        'o' => 0x1f,
        'u' => 0x20,
        '[' => 0x21,
        'i' => 0x22,
        'p' => 0x23,
        'l' => 0x25,
        'j' => 0x26,
        '\'' => 0x27,
        'k' => 0x28,
        ';' => 0x29,
        '\\' => 0x2a,
        ',' => 0x2b,
        '/' => 0x2c,
        'n' => 0x2d,
        'm' => 0x2e,
        '.' => 0x2f,
        '`' => 0x32,
        _ => return None,
    })
}

/// The key for `key`: a named one's, a US keyboard's, or as Unicode.
fn key_for(key: char) -> Key {
    named(key).or_else(|| ansi(key)).map_or(Key::Unicode(key), Key::Code)
}

impl Injector for MacInjector {
    fn pointer(&mut self, x: f64, y: f64) -> Result<()> {
        self.at = on_display(x, y, CGDisplayBounds(CGMainDisplayID()));
        // With a button held, it's a drag (the left's, if that's held).
        let held = [BUTTON_LEFT, BUTTON_RIGHT].into_iter().find(|b| self.buttons.contains(b)).or_else(|| self.buttons.first().copied());
        match held.and_then(mouse_button) {
            Some((button, _, _, dragged)) => self.mouse(dragged, button, None),
            None => self.mouse(CGEventType::MouseMoved, CGMouseButton::Left, None),
        }
    }

    fn button(&mut self, button: u8, down: bool) -> Result<()> {
        let Some((number, press, release, _)) = mouse_button(button) else { return Ok(()) };
        if down == self.buttons.contains(&button) {
            return Ok(());
        }
        if down {
            self.buttons.push(button);
            let clicks = self.clicks.press(button, self.at, Instant::now());
            self.mouse(press, number, Some(clicks))
        } else {
            self.buttons.retain(|b| *b != button);
            self.mouse(release, number, Some(self.clicks.count(button)))
        }
    }

    fn wheel(&mut self, dx: i32, dy: i32) -> Result<()> {
        self.wheel.0 += dx;
        self.wheel.1 += dy;
        let notches = |turned: &mut i32| {
            let n = *turned / 120;
            *turned -= n * 120;
            n
        };
        let (across, up) = (notches(&mut self.wheel.0), notches(&mut self.wheel.1));
        if across == 0 && up == 0 {
            return Ok(());
        }
        // macOS's second wheel is positive to the left.
        let event = make(|source| CGEvent::new_scroll_wheel_event2(source, CGScrollEventUnit::Line, 2, up, -across, 0))?;
        CGEvent::set_flags(Some(&event), self.flags());
        post(&event);
        Ok(())
    }

    fn key(&mut self, key: char, down: bool) -> Result<()> {
        if down {
            if self.pressed.contains_key(&key) {
                return Ok(());
            }
            let found = key_for(key);
            self.pressed.insert(key, found);
            self.keyboard(found, true)
        } else if let Some(found) = self.pressed.remove(&key) {
            self.keyboard(found, false)
        } else {
            Ok(())
        }
    }

    fn text(&mut self, text: &str) -> Result<()> {
        for c in text.chars().filter(|c| !c.is_control()) {
            post(&*unicode(c, true)?);
            post(&*unicode(c, false)?);
        }
        Ok(())
    }

    fn local_input_at(&self) -> Option<Instant> {
        *self.seen.locked()
    }

    fn ended(&self) -> Option<String> {
        (!CGPreflightPostEventAccess()).then(|| NO_LONGER_ALLOWED.to_string())
    }
}

impl Drop for MacInjector {
    fn drop(&mut self) {
        for button in std::mem::take(&mut self.buttons) {
            if let Some((number, _, release, _)) = mouse_button(button) {
                let _ = self.mouse(release, number, None);
            }
        }
        for (_, key) in std::mem::take(&mut self.pressed) {
            let _ = self.keyboard(key, false);
        }
        self.done.store(true, Ordering::Relaxed);
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
    }
}

/// Watches for your own mouse and keys until `done`, with a listen-only
/// tap on this thread's run loop. `ready` once it's watching (or can't).
fn watch_input(seen: &Seen, done: &AtomicBool, ready: std::sync::mpsc::Sender<()>) {
    let kinds = [
        CGEventType::MouseMoved,
        CGEventType::LeftMouseDown,
        CGEventType::RightMouseDown,
        CGEventType::OtherMouseDown,
        CGEventType::LeftMouseDragged,
        CGEventType::RightMouseDragged,
        CGEventType::OtherMouseDragged,
        CGEventType::ScrollWheel,
        CGEventType::KeyDown,
        CGEventType::FlagsChanged,
    ];
    let mask = kinds.iter().fold(0u64, |mask, kind| mask | 1 << kind.0);
    // SAFETY: `tapped` takes its `info` for the `Mutex` in `seen`, which
    // outlives the tap: the tap's only called from this thread's run loop,
    // below, and is invalidated before `seen` goes.
    let tap = unsafe { CGEvent::tap_create(CGEventTapLocation::SessionEventTap, CGEventTapPlacement::TailAppendEventTap, CGEventTapOptions::ListenOnly, mask, Some(tapped), Arc::as_ptr(seen) as *mut c_void) };
    let running = tap.as_ref().and_then(|tap| {
        let source = CFMachPort::new_run_loop_source(None, Some(tap), 0)?;
        // SAFETY: reading an immutable CoreFoundation constant.
        let mode = unsafe { kCFRunLoopDefaultMode };
        CFRunLoop::current()?.add_source(Some(&source), mode);
        Some(mode)
    });
    let _ = ready.send(());
    let Some(mode) = running else {
        eprintln!("{} couldn't watch for your own input: your own mouse won't pause whoever's controlling", crate::unix_now());
        return;
    };
    while !done.load(Ordering::Relaxed) {
        CFRunLoop::run_in_mode(mode, 0.1, false);
    }
    if let Some(tap) = tap {
        tap.invalidate();
    }
}

/// Anything not marked as ours is yours.
unsafe extern "C-unwind" fn tapped(_: CGEventTapProxy, _: CGEventType, event: NonNull<CGEvent>, info: *mut c_void) -> *mut CGEvent {
    // SAFETY: the tap passes an event that's valid for this call.
    let event_ref = unsafe { event.as_ref() };
    if CGEvent::integer_value_field(Some(event_ref), CGEventField::EventSourceUserData) != OURS {
        // SAFETY: `info` is the `Mutex` in `watch_input`'s `seen` (see there).
        let seen = unsafe { &*(info as *const Mutex<Option<Instant>>) };
        *seen.locked() = Some(Instant::now());
    }
    event.as_ptr()
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_foundation::CGSize;

    #[test]
    fn every_named_key_has_a_mac_key_but_f21_to_f24() {
        let all = [
            keys::BACKSPACE,
            keys::TAB,
            keys::RETURN,
            keys::ESCAPE,
            keys::DELETE,
            keys::SHIFT,
            keys::SHIFT_R,
            keys::CONTROL,
            keys::CONTROL_R,
            keys::ALT,
            keys::ALT_GR,
            keys::CAPS_LOCK,
            keys::META,
            keys::META_R,
            keys::SPACE,
            keys::UP,
            keys::DOWN,
            keys::LEFT,
            keys::RIGHT,
            keys::INSERT,
            keys::HOME,
            keys::END,
            keys::PAGE_UP,
            keys::PAGE_DOWN,
            keys::MENU,
        ];
        let f: Vec<char> = (keys::F1 as u32..=keys::F24 as u32).filter_map(char::from_u32).collect();
        let codes: Vec<CGKeyCode> = all.iter().chain(&f[..20]).map(|&k| named(k).unwrap_or_else(|| panic!("no key for U+{:04X}", k as u32))).collect();
        let mut distinct = codes.clone();
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), codes.len(), "two keys share a code");
        assert!(f[20..].iter().all(|&k| named(k).is_none()));
        let pc = [keys::PRINT_SCREEN, keys::SCROLL_LOCK, keys::PAUSE].map(named);
        assert_eq!(pc, [named(f[12]), named(f[13]), named(f[14])], "a PC keyboard's are F13 to F15");
        assert_eq!((named(f[0]), named(f[11]), named(f[19])), (Some(0x7a), Some(0x6f), Some(0x5a)));
        assert_eq!((named(keys::META), named(keys::BACKSPACE), named(keys::DELETE)), (Some(0x37), Some(0x33), Some(0x75)));
        let modifiers: Vec<char> = all.iter().copied().filter(|&k| named(k).is_some_and(is_modifier)).collect();
        assert_eq!(modifiers, [keys::SHIFT, keys::SHIFT_R, keys::CONTROL, keys::CONTROL_R, keys::ALT, keys::ALT_GR, keys::META, keys::META_R]);
    }

    #[test]
    fn letters_and_digits_are_where_a_us_keyboard_has_them_and_the_rest_go_as_unicode() {
        let typed = "abcdefghijklmnopqrstuvwxyz0123456789-=[]\\;',./`";
        let mut codes: Vec<CGKeyCode> = typed.chars().map(|c| ansi(c).unwrap_or_else(|| panic!("no key for {c:?}"))).collect();
        codes.sort();
        codes.dedup();
        assert_eq!(codes.len(), typed.chars().count(), "two characters share a key");
        assert!(codes.iter().all(|c| named_codes().all(|n| n != *c)), "a character on a named key");
        assert_eq!((key_for('a'), key_for('C'), key_for('q'), key_for('1')), (Key::Code(0x00), Key::Code(0x08), Key::Code(0x0c), Key::Code(0x12)));
        assert_eq!((key_for('£'), key_for('é')), (Key::Unicode('£'), Key::Unicode('é')));
        assert_eq!(key_for(keys::RETURN), Key::Code(0x24));
    }

    fn named_codes() -> impl Iterator<Item = CGKeyCode> {
        (0..=0x10ffff).filter_map(char::from_u32).filter(|&k| keys::is_named(k) || k == keys::SPACE).filter_map(named)
    }

    #[test]
    fn held_modifiers_are_the_flags_of_what_is_sent() {
        assert_eq!(flags([].into_iter()), CGEventFlags::empty());
        assert_eq!(flags([keys::META, 'c'].into_iter()), CGEventFlags::MaskCommand);
        assert_eq!(flags([keys::SHIFT_R, keys::CONTROL, keys::ALT].into_iter()), CGEventFlags::MaskShift | CGEventFlags::MaskControl | CGEventFlags::MaskAlternate);
    }

    #[test]
    fn a_point_of_the_screen_is_the_same_point_of_the_main_display() {
        let display = |x, y, width, height| CGRect { origin: CGPoint { x, y }, size: CGSize { width, height } };
        let at = |x, y, bounds| {
            let p = on_display(x, y, bounds);
            (p.x, p.y)
        };
        assert_eq!(at(0.0, 0.0, display(0.0, 0.0, 1440.0, 900.0)), (0.0, 0.0));
        assert_eq!(at(1.0, 1.0, display(0.0, 0.0, 1440.0, 900.0)), (1439.0, 899.0));
        assert_eq!(at(0.5, 0.25, display(0.0, 0.0, 1441.0, 901.0)), (720.0, 225.0));
        assert_eq!(at(0.5, 0.5, display(-1920.0, 100.0, 1921.0, 1081.0)), (-960.0, 640.0));
        assert_eq!(at(-1.0, 2.0, display(0.0, 0.0, 1440.0, 900.0)), (0.0, 899.0), "kept on the display");
        // And from the picture sent, bars and all (see `remote::on_screen`).
        let (x, y) = crate::remote::on_screen(32768, 65535, 1440, 900);
        let p = on_display(x, y, display(0.0, 0.0, 1440.0, 900.0));
        assert!((p.x - 719.5).abs() < 0.1 && p.y == 899.0, "{p:?}");
    }

    #[test]
    fn presses_close_together_in_time_and_place_are_counted_as_a_double_click() {
        let mut clicks = Clicks::default();
        let (now, here, there) = (Instant::now(), CGPoint { x: 10.0, y: 10.0 }, CGPoint { x: 40.0, y: 10.0 });
        assert_eq!(clicks.press(BUTTON_LEFT, here, now), 1);
        assert_eq!(clicks.count(BUTTON_LEFT), 1);
        assert_eq!(clicks.press(BUTTON_LEFT, CGPoint { x: 12.0, y: 9.0 }, now + Duration::from_millis(200)), 2);
        assert_eq!(clicks.count(BUTTON_LEFT), 2);
        assert_eq!(clicks.press(BUTTON_LEFT, here, now + Duration::from_millis(400)), 3);
        assert_eq!(clicks.press(BUTTON_LEFT, here, now + Duration::from_millis(1000)), 1, "too late");
        assert_eq!(clicks.press(BUTTON_LEFT, there, now + Duration::from_millis(1100)), 1, "too far");
        assert_eq!(clicks.press(BUTTON_RIGHT, there, now + Duration::from_millis(1200)), 1, "another button");
        assert_eq!(clicks.count(BUTTON_LEFT), 1);
    }
}
