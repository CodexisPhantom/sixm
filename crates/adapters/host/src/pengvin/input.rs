//! The keyboard and mouse of the game, as PengVIn has them: its callbacks give the events, and its
//! focus and its block of the game keep them from the game while a page has them (ui.md §7). What
//! a page gets and when it loses the input, Escape included, is the client's, the same in every
//! layer.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, PoisonError};

use sixm_game_api::{Error, Input, InputEvent, Key, MouseButton, Result};

use super::abi::{BLOCK_ALL, InputApi};
use crate::event_queue::EventQueue;

/// The bits of the mouse buttons in `on_mouse`, in order.
const BUTTONS: [MouseButton; 5] = [
    MouseButton::Left,
    MouseButton::Right,
    MouseButton::Middle,
    MouseButton::Back,
    MouseButton::Forward,
];

pub(super) struct PengVinInput {
    api: InputApi,
    queue: EventQueue,
    /// The callbacks come on threads of the game: one at a time writes to the queue.
    producer: Mutex<()>,
    captured: AtomicBool,
    /// The buttons held, as `on_mouse` had them last.
    buttons: AtomicU8,
}

impl PengVinInput {
    pub fn new(api: InputApi) -> Self {
        Self {
            api,
            queue: EventQueue::new(),
            producer: Mutex::new(()),
            captured: AtomicBool::new(false),
            buttons: AtomicU8::new(0),
        }
    }

    /// Once per frame of the game: a block lasts for one, and a player who has left the window of
    /// the game gets the input back.
    pub fn frame(&self) {
        if !self.captured() {
            return;
        }
        if (self.api.window_focused)() {
            (self.api.block_title)(self.api.ctx, BLOCK_ALL);
        } else {
            let _ = self.release();
        }
    }

    /// `on_key` of PengVIn. `true` keeps the key from the game.
    pub fn key(&self, vk: u8, down: bool) -> bool {
        if !self.captured() {
            return false;
        }
        let key = Key(vk.into());
        let event = match down {
            true => InputEvent::KeyDown(key),
            false => InputEvent::KeyUp(key),
        };
        self.push([event]);
        true
    }

    /// `on_mouse` of PengVIn: the buttons held, the movement and the notches of the wheel. `true`
    /// keeps them from the game.
    pub fn mouse(&self, buttons: u8, dx: i32, dy: i32, wheel: i32) -> bool {
        let was = self.buttons.swap(buttons, Ordering::Relaxed);
        if !self.captured() {
            return false;
        }
        let moved = (dx != 0 || dy != 0).then_some(InputEvent::MouseMove { dx, dy });
        let changed = BUTTONS.iter().zip(0..).filter_map(|(&button, bit)| {
            let mask = 1 << bit;
            (was & mask != buttons & mask).then_some(match buttons & mask {
                0 => InputEvent::MouseButtonUp(button),
                _ => InputEvent::MouseButtonDown(button),
            })
        });
        let turned = (wheel != 0).then_some(InputEvent::MouseWheel { delta: wheel });
        self.push(moved.into_iter().chain(changed).chain(turned));
        true
    }

    fn push(&self, events: impl IntoIterator<Item = InputEvent>) {
        let _one = self.producer.lock().unwrap_or_else(PoisonError::into_inner);
        for event in events {
            // A full queue loses its oldest event.
            let _ = self.queue.push(0, event);
        }
    }
}

impl Input for PengVinInput {
    fn capture(&self) -> Result<()> {
        if self.captured() {
            return Ok(());
        }
        if !(self.api.focus)(self.api.ctx, true) {
            return Err(Error::NotReady("another mod has the input"));
        }
        self.queue.clear();
        self.captured.store(true, Ordering::Release);
        (self.api.set_cursor_visible)(self.api.ctx, true);
        (self.api.block_title)(self.api.ctx, BLOCK_ALL);
        Ok(())
    }

    fn release(&self) -> Result<()> {
        if self.captured.swap(false, Ordering::AcqRel) {
            // The block of the game ends by itself with the frame.
            (self.api.set_cursor_visible)(self.api.ctx, false);
            (self.api.focus)(self.api.ctx, false);
            self.queue.clear();
        }
        Ok(())
    }

    fn captured(&self) -> bool {
        self.captured.load(Ordering::Acquire)
    }

    fn is_down(&self, key: Key) -> bool {
        u8::try_from(key.0).is_ok_and(|vk| (self.api.is_key_down)(vk))
    }

    fn drain(&self, out: &mut Vec<InputEvent>) -> usize {
        self.queue.drain(0, out)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// What was asked of PengVIn, in order.
    static ASKED: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static IS_FOCUSED: AtomicBool = AtomicBool::new(true);
    static IS_FREE: AtomicBool = AtomicBool::new(false);

    fn asked(what: String) {
        ASKED.lock().expect("not poisoned").push(what);
    }

    extern "C" fn focus(_: usize, active: bool) -> bool {
        asked(format!("focus {active}"));
        IS_FREE.load(Ordering::Relaxed)
    }

    extern "C" fn block_title(_: usize, mask: u32) {
        asked(format!("block {mask}"));
    }

    extern "C" fn is_key_down(vk: u8) -> bool {
        vk == 0x1B
    }

    extern "C" fn set_cursor_visible(_: usize, visible: bool) {
        asked(format!("cursor {visible}"));
    }

    extern "C" fn window_focused() -> bool {
        IS_FOCUSED.load(Ordering::Relaxed)
    }

    fn take_asked() -> Vec<String> {
        std::mem::take(&mut *ASKED.lock().expect("not poisoned"))
    }

    fn drained(input: &PengVinInput) -> Vec<InputEvent> {
        let mut out = Vec::with_capacity(16);
        input.drain(&mut out);
        out
    }

    #[test]
    fn a_capture_keeps_the_input_from_the_game_until_it_ends() {
        let input = PengVinInput::new(InputApi {
            ctx: 0,
            focus,
            block_title,
            is_key_down,
            unused: [0; 3],
            set_cursor_visible,
            window_focused,
        });
        assert!(input.is_down(Key::ESCAPE));
        assert!(!input.key(0x41, true) && !input.mouse(0b1, 1, 0, 0));

        // Another mod has it.
        input.capture().expect_err("not ours to take");
        assert!(!input.captured());
        IS_FREE.store(true, Ordering::Relaxed);
        take_asked();
        input.capture().expect("free");
        assert_eq!(take_asked(), ["focus true", "cursor true", "block 15"]);
        input.frame();
        assert_eq!(take_asked(), ["block 15"]);

        assert!(input.key(0x41, true));
        // The left button was down before, and goes up while the right one goes down.
        assert!(input.mouse(0b10, 3, -4, 1));
        assert_eq!(
            drained(&input),
            [
                InputEvent::KeyDown(Key(0x41)),
                InputEvent::MouseMove { dx: 3, dy: -4 },
                InputEvent::MouseButtonUp(MouseButton::Left),
                InputEvent::MouseButtonDown(MouseButton::Right),
                InputEvent::MouseWheel { delta: 1 },
            ]
        );

        // The player leaves the window.
        assert!(input.key(0x41, false));
        IS_FOCUSED.store(false, Ordering::Relaxed);
        input.frame();
        assert!(!input.captured());
        assert_eq!(take_asked(), ["cursor false", "focus false"]);
        assert_eq!(drained(&input), []);
        assert!(!input.key(0x41, true));
    }
}
