//! iced's keys in the types that Blitz and Servo share.

use iced::keyboard::{self, key::Named};
use keyboard_types::{Key, Modifiers, NamedKey};

pub(super) fn key(key: &keyboard::Key) -> Option<Key> {
    let named = match key {
        keyboard::Key::Character(s) => return Some(Key::Character(s.to_string())),
        keyboard::Key::Named(named) => named,
        keyboard::Key::Unidentified => return None,
    };
    let named = match named {
        Named::Space => return Some(Key::Character(" ".to_string())),
        Named::Enter => NamedKey::Enter,
        Named::Tab => NamedKey::Tab,
        Named::Backspace => NamedKey::Backspace,
        Named::Delete => NamedKey::Delete,
        Named::Escape => NamedKey::Escape,
        Named::Insert => NamedKey::Insert,
        Named::CapsLock => NamedKey::CapsLock,
        Named::NumLock => NamedKey::NumLock,
        Named::ScrollLock => NamedKey::ScrollLock,
        Named::Pause => NamedKey::Pause,
        Named::PrintScreen => NamedKey::PrintScreen,
        Named::ContextMenu => NamedKey::ContextMenu,
        Named::ArrowDown => NamedKey::ArrowDown,
        Named::ArrowLeft => NamedKey::ArrowLeft,
        Named::ArrowRight => NamedKey::ArrowRight,
        Named::ArrowUp => NamedKey::ArrowUp,
        Named::End => NamedKey::End,
        Named::Home => NamedKey::Home,
        Named::PageDown => NamedKey::PageDown,
        Named::PageUp => NamedKey::PageUp,
        Named::F1 => NamedKey::F1,
        Named::F2 => NamedKey::F2,
        Named::F3 => NamedKey::F3,
        Named::F4 => NamedKey::F4,
        Named::F5 => NamedKey::F5,
        Named::F6 => NamedKey::F6,
        Named::F7 => NamedKey::F7,
        Named::F8 => NamedKey::F8,
        Named::F9 => NamedKey::F9,
        Named::F10 => NamedKey::F10,
        Named::F11 => NamedKey::F11,
        Named::F12 => NamedKey::F12,
        _ => return None,
    };
    Some(Key::Named(named))
}

pub(super) fn modifiers(modifiers: keyboard::Modifiers) -> Modifiers {
    let mut result = Modifiers::empty();
    result.set(Modifiers::SHIFT, modifiers.shift());
    result.set(Modifiers::CONTROL, modifiers.control());
    result.set(Modifiers::ALT, modifiers.alt());
    result.set(Modifiers::META, modifiers.logo());
    result
}
