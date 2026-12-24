//! iced's keys in the types that Blitz and Servo share.

use iced::keyboard::{self, key::Named};
use keyboard_types::{Code, Key, KeyState, KeyboardEvent, Location, Modifiers, NamedKey};

/// `None` for changed modifiers and keys without a name in the DOM.
pub(super) fn convert(event: &keyboard::Event) -> Option<KeyboardEvent> {
    let (keyboard::Event::KeyPressed {
        key: base_key,
        modified_key,
        physical_key,
        location,
        modifiers,
        ..
    }
    | keyboard::Event::KeyReleased {
        key: base_key,
        modified_key,
        physical_key,
        location,
        modifiers,
    }) = event
    else {
        return None;
    };

    let shortcut = modifiers
        .command()
        .then(|| base_key.to_latin(*physical_key))
        .flatten();
    let (state, text, repeat) = match event {
        keyboard::Event::KeyPressed { text, repeat, .. } => {
            (KeyState::Down, text.as_ref(), *repeat)
        }
        _ => (KeyState::Up, None, false),
    };
    let key = match (shortcut, text) {
        (Some(c), _) => Key::Character(c.to_string()),
        // A dead key followed by space is reported as space, with the accent as its text.
        (None, Some(text)) if *modified_key == keyboard::Key::Named(Named::Space) => {
            Key::Character(text.to_string())
        }
        _ => key(modified_key)?,
    };

    Some(KeyboardEvent {
        state,
        key,
        code: Code::Unidentified,
        location: match location {
            keyboard::Location::Standard => Location::Standard,
            keyboard::Location::Left => Location::Left,
            keyboard::Location::Right => Location::Right,
            keyboard::Location::Numpad => Location::Numpad,
        },
        modifiers: convert_modifiers(*modifiers),
        repeat,
        is_composing: false,
    })
}

fn key(key: &keyboard::Key) -> Option<Key> {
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

fn convert_modifiers(modifiers: keyboard::Modifiers) -> Modifiers {
    let mut result = Modifiers::empty();
    result.set(Modifiers::SHIFT, modifiers.shift());
    result.set(Modifiers::CONTROL, modifiers.control());
    result.set(Modifiers::ALT, modifiers.alt());
    result.set(Modifiers::META, modifiers.logo());
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::keyboard::key::{NativeCode, Physical};

    fn press(key: keyboard::Key, modified_key: keyboard::Key, text: &str) -> keyboard::Event {
        keyboard::Event::KeyPressed {
            key,
            modified_key,
            physical_key: Physical::Unidentified(NativeCode::Unidentified),
            location: keyboard::Location::Numpad,
            modifiers: keyboard::Modifiers::SHIFT,
            text: Some(text.into()),
            repeat: true,
        }
    }

    #[test]
    fn typed_characters() {
        let character = |c: &str| keyboard::Key::Character(c.into());
        let event = convert(&press(character("2"), character("@"), "@")).unwrap();
        assert_eq!(event.key, Key::Character("@".into()));
        assert_eq!(event.state, KeyState::Down);
        assert_eq!(event.location, Location::Numpad);
        assert_eq!(event.modifiers, Modifiers::SHIFT);
        assert!(event.repeat);

        let space = keyboard::Key::Named(Named::Space);
        for text in [" ", "'"] {
            let event = convert(&press(space.clone(), space.clone(), text)).unwrap();
            assert_eq!(event.key, Key::Character(text.into()));
        }
    }

    #[test]
    fn shortcut_on_another_layout() {
        let cyrillic = keyboard::Key::Character("\u{441}".into());
        let event = convert(&keyboard::Event::KeyReleased {
            key: cyrillic.clone(),
            modified_key: cyrillic,
            physical_key: Physical::Code(keyboard::key::Code::KeyC),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::COMMAND,
        })
        .unwrap();
        assert_eq!(event.key, Key::Character("c".into()));
        assert_eq!(event.state, KeyState::Up);
    }
}
