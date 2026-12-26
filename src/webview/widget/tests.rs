use super::*;
use crate::webview::common;
use iced::advanced::shell;
use std::time::Instant;

const VIEW: ViewId = 7;
const BOUNDS: Rectangle = Rectangle {
    x: 100.0,
    y: 50.0,
    width: 400.0,
    height: 300.0,
};
const SIZE: Size<u32> = Size::new(400, 300);
const OTHER: Size<u32> = Size::new(600, 300);
const LEFT: mouse::Button = mouse::Button::Left;
const RIGHT: mouse::Button = mouse::Button::Right;

fn redraw() -> Event {
    Event::Window(window::Event::RedrawRequested(Instant::now()))
}

fn at(x: f32, y: f32) -> mouse::Cursor {
    mouse::Cursor::Available(Point::new(x, y))
}

const NOWHERE: mouse::Cursor = mouse::Cursor::Unavailable;

fn moved() -> mouse::Event {
    mouse::Event::CursorMoved {
        position: Point::ORIGIN,
    }
}

fn wheel() -> mouse::Event {
    mouse::Event::WheelScrolled {
        delta: mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 },
    }
}

fn pressed(button: mouse::Button) -> mouse::Event {
    mouse::Event::ButtonPressed(button)
}

fn released(button: mouse::Button) -> mouse::Event {
    mouse::Event::ButtonReleased(button)
}

fn forwarded(event: mouse::Event, x: f32, y: f32) -> Option<ViewEvent> {
    Some(ViewEvent::Mouse(event, Point::new(x, y)))
}

impl InputState {
    fn send(&mut self, event: mouse::Event, cursor: mouse::Cursor) -> Option<ViewEvent> {
        self.update(&Event::Mouse(event), BOUNDS, cursor, VIEW, SIZE)
    }

    fn key(&mut self, event: keyboard::Event) -> Option<ViewEvent> {
        self.update(&Event::Keyboard(event), BOUNDS, NOWHERE, VIEW, SIZE)
    }

    fn draw(&mut self, id: ViewId, wanted: Size<u32>, view_size: Size<u32>) -> Option<ViewEvent> {
        let size = Size::new(wanted.width as f32, wanted.height as f32);
        let bounds = Rectangle::new(BOUNDS.position(), size);
        self.update(&redraw(), bounds, NOWHERE, id, view_size)
    }
}

fn key_released() -> keyboard::Event {
    let key = keyboard::Key::Character("a".into());
    keyboard::Event::KeyReleased {
        modified_key: key.clone(),
        key,
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyA),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
    }
}

#[test]
fn resize_is_sent_once() {
    let mut state = InputState::default();
    assert_eq!(state.draw(VIEW, SIZE, SIZE), None);
    assert_eq!(
        state.draw(VIEW, OTHER, SIZE),
        Some(ViewEvent::Resize(OTHER))
    );
    assert_eq!(state.draw(VIEW, OTHER, SIZE), None, "the app ignores it");
    assert_eq!(state.draw(VIEW, OTHER, OTHER), None);
    // Back and forth.
    assert_eq!(state.draw(VIEW, SIZE, OTHER), Some(ViewEvent::Resize(SIZE)));
    assert_eq!(
        state.draw(VIEW, OTHER, SIZE),
        Some(ViewEvent::Resize(OTHER))
    );
}

#[test]
fn resize_does_not_swallow_input() {
    let mut state = InputState::default();
    let event = Event::Mouse(pressed(LEFT));
    let press = state.update(&event, BOUNDS, at(110.0, 60.0), VIEW, OTHER);
    assert_eq!(press, forwarded(pressed(LEFT), 10.0, 10.0));
    assert_eq!(state.draw(VIEW, SIZE, OTHER), Some(ViewEvent::Resize(SIZE)));
}

#[test]
fn replaced_webview_is_resized_and_rescaled() {
    let mut state = InputState::default();
    for id in [VIEW, VIEW + 1] {
        assert_eq!(state.draw(id, SIZE, OTHER), Some(ViewEvent::Resize(SIZE)));
        assert_eq!(state.draw(id, SIZE, OTHER), None);
        let scale = state.update_scale(id, 1.0, 2.0);
        assert_eq!(scale, Some(ViewEvent::Scale(2.0)));
        assert_eq!(state.update_scale(id, 1.0, 2.0), None);
    }
}

#[test]
fn views_of_two_sizes_stop_resizing_each_other() {
    let mut views = [
        (VIEW, SIZE, InputState::default()),
        (VIEW + 1, OTHER, InputState::default()),
    ];
    let mut view_size = Size::new(1920, 1080);
    let mut sent = 0;
    for _ in 0..20 {
        // Both widgets see the size from before the frame.
        let current = view_size;
        for (id, wanted, state) in &mut views {
            if let Some(event) = state.draw(*id, *wanted, current) {
                assert_eq!(event, ViewEvent::Resize(*wanted));
                view_size = *wanted;
                sent += 1;
            }
        }
    }
    assert_eq!(sent, 4);
    assert_eq!(view_size, OTHER);

    // The other view is closed. The pointer entering is enough to recover.
    let state = &mut views[0].2;
    assert_eq!(state.draw(VIEW, SIZE, view_size), None);
    state.send(moved(), at(110.0, 60.0));
    let resize = state.draw(VIEW, SIZE, view_size);
    assert_eq!(resize, Some(ViewEvent::Resize(SIZE)));
    state.send(moved(), at(111.0, 60.0));
    assert_eq!(state.draw(VIEW, SIZE, view_size), None);
}

#[test]
fn fractional_size_is_rounded_up() {
    let mut state = InputState::default();
    for (width, expected) in [(333.33, 334), (333.0, 333), (333.001, 333)] {
        let bounds = Rectangle::new(BOUNDS.position(), iced::Size::new(width, 300.0));
        let sent = state.update(&redraw(), bounds, NOWHERE, VIEW, OTHER);
        assert_eq!(sent, Some(ViewEvent::Resize(Size::new(expected, 300))));
        state = InputState::default();
    }
}

#[test]
fn keys_need_focus() {
    let mut state = InputState::default();
    let key = || Some(ViewEvent::Keyboard(key_released()));
    assert_eq!(state.key(key_released()), None);

    state.send(pressed(RIGHT), at(110.0, 60.0));
    assert_eq!(state.key(key_released()), None, "only the left button");
    state.send(pressed(LEFT), at(110.0, 60.0));
    assert_eq!(state.key(key_released()), key());
    state.send(released(LEFT), at(10.0, 10.0));
    state.send(pressed(RIGHT), at(10.0, 10.0));
    assert_eq!(state.key(key_released()), key());
    state.send(pressed(LEFT), at(10.0, 10.0));
    assert_eq!(state.key(key_released()), None);
}

#[test]
fn click_on_a_layer_above_takes_the_focus() {
    let mut state = InputState::default();
    state.send(pressed(LEFT), at(110.0, 60.0));
    state.send(released(LEFT), at(110.0, 60.0));
    assert!(state.focused);
    // The layer captured the press, only the release arrives.
    state.send(released(LEFT), at(120.0, 60.0));
    assert_eq!(state.key(key_released()), None);
}

impl InputState {
    fn touch(
        &mut self,
        event: fn(touch::Finger, Point) -> touch::Event,
        finger: u64,
        x: f32,
        y: f32,
    ) {
        let event = Event::Touch(event(touch::Finger(finger), Point::new(x, y)));
        assert_eq!(self.update(&event, BOUNDS, at(x, y), VIEW, SIZE), None);
    }

    fn tap(&mut self, x: f32, y: f32) {
        self.touch(
            |id, position| touch::Event::FingerPressed { id, position },
            0,
            x,
            y,
        );
        self.touch(
            |id, position| touch::Event::FingerLifted { id, position },
            0,
            x,
            y,
        );
    }
}

#[test]
fn a_tap_moves_the_focus() {
    let mut state = InputState::default();
    state.send(pressed(LEFT), at(110.0, 60.0));
    state.send(released(LEFT), at(110.0, 60.0));
    state.tap(10.0, 10.0);
    assert_eq!(state.key(key_released()), None);

    state.tap(110.0, 60.0);
    assert!(state.key(key_released()).is_some());
    state.send(pressed(LEFT), at(10.0, 10.0));
    state.send(released(LEFT), at(10.0, 10.0));
    assert_eq!(state.key(key_released()), None);

    state.send(pressed(LEFT), at(110.0, 60.0));
    state.send(released(LEFT), at(110.0, 60.0));
    assert!(state.key(key_released()).is_some());
}

#[test]
fn two_fingers_keep_the_focus() {
    let pressed = |id, position| touch::Event::FingerPressed { id, position };
    let lifted = |id, position| touch::Event::FingerLifted { id, position };
    let mut state = InputState::default();
    for (event, finger) in [(pressed as fn(_, _) -> _, 1), (pressed, 2), (lifted, 1)] {
        state.touch(event, finger, 110.0, 60.0);
    }
    assert!(state.focused);
    state.touch(lifted, 2, 110.0, 60.0);
    assert!(state.focused);
    state.touch(lifted, 2, 110.0, 60.0);
    assert!(!state.focused, "a layer above took the press");
}

#[test]
fn a_tap_on_a_layer_above_takes_the_focus() {
    let mut state = InputState::default();
    state.tap(110.0, 60.0);
    assert!(state.focused);
    // The layer captured the press, only the end arrives.
    state.touch(
        |id, position| touch::Event::FingerLifted { id, position },
        0,
        120.0,
        60.0,
    );
    assert_eq!(state.key(key_released()), None);
}

#[test]
fn modifiers_need_no_focus() {
    let mut state = InputState::default();
    let event = keyboard::Event::ModifiersChanged(keyboard::Modifiers::CTRL);
    assert_eq!(state.key(event.clone()), Some(ViewEvent::Keyboard(event)));
}

#[test]
fn scale_is_sent_once() {
    let mut state = InputState::default();
    let sent = |scale| Some(ViewEvent::Scale(scale));
    assert_eq!(state.update_scale(VIEW, 1.0, 1.0), None);
    assert_eq!(state.update_scale(VIEW, 1.0, 2.0), sent(2.0));
    assert_eq!(
        state.update_scale(VIEW, 1.0, 2.0),
        None,
        "the app ignores it"
    );
    assert_eq!(state.update_scale(VIEW, 2.0, 2.0), None);
    assert_eq!(state.update_scale(VIEW, 2.0, 1.0), sent(1.0));
    assert_eq!(state.update_scale(VIEW, 1.0, 2.0), sent(2.0));
}

#[test]
fn button_press_only_inside() {
    let mut state = InputState::default();
    let press = state.send(pressed(RIGHT), at(110.0, 60.0));
    assert_eq!(press, forwarded(pressed(RIGHT), 10.0, 10.0));
    assert_eq!(state.send(pressed(LEFT), at(10.0, 60.0)), None);
    assert_eq!(state.send(pressed(LEFT), NOWHERE), None);
}

#[test]
fn button_release_ends_a_drag_anywhere() {
    let mut state = InputState::default();
    let release = |state: &mut InputState, cursor| state.send(released(LEFT), cursor);
    assert_eq!(release(&mut state, at(10.0, 60.0)), None);
    let inside = release(&mut state, at(110.0, 60.0));
    assert_eq!(inside, forwarded(released(LEFT), 10.0, 10.0));

    state.send(pressed(LEFT), at(110.0, 60.0));
    let outside = release(&mut state, at(10.0, 500.0));
    assert_eq!(outside, forwarded(released(LEFT), -90.0, 450.0));
    assert_eq!(release(&mut state, at(10.0, 500.0)), None);

    state.send(pressed(LEFT), at(110.0, 60.0));
    state.send(moved(), at(90.0, 60.0));
    let gone = release(&mut state, NOWHERE);
    assert_eq!(gone, forwarded(released(LEFT), -10.0, 10.0));
}

#[test]
fn every_held_button_is_released() {
    let mut state = InputState::default();
    state.send(pressed(LEFT), at(110.0, 60.0));
    state.send(pressed(RIGHT), at(110.0, 60.0));
    for button in [LEFT, RIGHT] {
        let release = state.send(released(button), at(90.0, 60.0));
        assert_eq!(release, forwarded(released(button), -10.0, 10.0));
    }
}

#[test]
fn cursor_moves_inside_or_during_a_drag() {
    let mut state = InputState::default();
    let left = |x, y| forwarded(mouse::Event::CursorLeft, x, y);
    assert_eq!(state.send(moved(), at(10.0, 10.0)), None);
    let inside = state.send(moved(), at(110.0, 60.0));
    assert_eq!(inside, forwarded(moved(), 10.0, 10.0));
    assert_eq!(state.send(moved(), at(10.0, 10.0)), left(10.0, 10.0));
    assert_eq!(state.send(moved(), at(10.0, 10.0)), None);

    state.send(moved(), at(110.0, 60.0));
    state.send(pressed(LEFT), at(110.0, 60.0));
    let outside = state.send(moved(), at(600.0, 10.0));
    assert_eq!(outside, forwarded(moved(), 500.0, -40.0));
    assert_eq!(state.send(moved(), NOWHERE), None);
    state.send(released(LEFT), at(600.0, 10.0));
    assert_eq!(state.send(moved(), at(601.0, 10.0)), left(500.0, -40.0));
    assert_eq!(state.send(moved(), at(602.0, 10.0)), None);
}

#[test]
fn cursor_leaving_the_window_is_sent_if_it_was_inside() {
    let mut state = InputState::default();
    assert_eq!(state.send(mouse::Event::CursorLeft, NOWHERE), None);
    state.send(moved(), at(110.0, 60.0));
    let left = state.send(mouse::Event::CursorLeft, NOWHERE);
    assert_eq!(left, forwarded(mouse::Event::CursorLeft, 10.0, 10.0));
    assert_eq!(state.send(mouse::Event::CursorLeft, NOWHERE), None);

    // Without a move before it.
    state.send(pressed(LEFT), at(110.0, 60.0));
    state.send(released(LEFT), at(110.0, 60.0));
    let left = state.send(moved(), at(10.0, 60.0));
    assert_eq!(left, forwarded(mouse::Event::CursorLeft, 10.0, 10.0));
}

#[test]
fn new_widget_tells_a_hovered_view_that_the_cursor_left() {
    let focus = Focus::default();
    let hovered = |id| Input {
        id,
        has_cursor: true,
        ..input(&focus)
    };
    let left = [forwarded(mouse::Event::CursorLeft, 0.0, 0.0).unwrap()];
    let mut state = InputState::default();
    assert_eq!(hovered(VIEW).sent(&mut state, redraw()), left);
    assert_eq!(hovered(VIEW).sent(&mut state, redraw()), []);
    assert_eq!(hovered(VIEW + 1).sent(&mut state, redraw()), left);
    assert_eq!(input(&focus).sent(&mut state, redraw()), []);
    assert_eq!(hovered(VIEW).sent(&mut state, redraw()), []);

    // It would cancel a click that started before the first frame.
    let mut state = InputState::default();
    state.send(pressed(LEFT), at(110.0, 60.0));
    let sent = hovered(VIEW).sent(&mut state, redraw());
    assert_eq!(sent, [ViewEvent::Focus(VIEW, true)]);
}

#[test]
fn wheel_only_inside() {
    let mut state = InputState::default();
    assert_eq!(state.send(wheel(), at(10.0, 60.0)), None);
    let inside = state.send(wheel(), at(110.0, 60.0));
    assert_eq!(inside, forwarded(wheel(), 10.0, 10.0));
    state.send(pressed(LEFT), at(110.0, 60.0));
    assert_eq!(state.send(wheel(), at(10.0, 60.0)), None);
}

fn input(focus: &Focus) -> Input<'_, fn(ViewEvent) -> ViewEvent> {
    Input {
        id: VIEW,
        view_size: SIZE,
        scale: 2.0,
        scale_observer: Arc::new(AtomicU32::new(0)),
        focus,
        takes_tab: false,
        has_cursor: false,
        cursor: Interaction::Text,
        to_action: |event| event,
    }
}

impl Input<'_, fn(ViewEvent) -> ViewEvent> {
    /// What the widget publishes for an event, whether it asks for a frame, and whether it
    /// captures the event.
    fn publish(
        &self,
        state: &mut InputState,
        event: &Event,
        cursor: mouse::Cursor,
    ) -> (Vec<ViewEvent>, bool, bool) {
        let mut bus = shell::Bus::new();
        let mut shell = Shell::new(&window::Headless, shell::Waker::noop(), &mut bus);
        self.update(state, event, BOUNDS, cursor, Some(2.0), &mut shell);
        let frame = shell.redraw_request() == window::RedrawRequest::NextFrame;
        let captured = shell.is_event_captured();
        (bus.into_iter().collect(), frame, captured)
    }

    fn sent(&self, state: &mut InputState, event: Event) -> Vec<ViewEvent> {
        self.publish(state, &event, at(110.0, 60.0)).0
    }
}

#[test]
fn new_size_and_scale_are_sent_together() {
    let focus = Focus::default();
    let input = Input {
        view_size: OTHER,
        scale: 1.0,
        ..input(&focus)
    };
    let (sent, frame, _) = input.publish(&mut InputState::default(), &redraw(), NOWHERE);
    assert_eq!(sent, [ViewEvent::Resize(SIZE), ViewEvent::Scale(2.0)]);
    assert!(!frame);
    assert_eq!(common::detected_scale(&input.scale_observer, 1.0), 2.0);
}

#[test]
fn new_window_scale_asks_for_a_frame() {
    let rescaled = Event::Window(window::Event::Rescaled(2.0));
    let focus = Focus::default();
    let published = input(&focus).publish(&mut InputState::default(), &rescaled, NOWHERE);
    assert_eq!(published, (vec![], true, false));
}

const GAINED: ViewEvent = ViewEvent::Focus(VIEW, true);
const LOST: ViewEvent = ViewEvent::Focus(VIEW, false);

/// Runs one of iced's operations on a view next to another focusable widget, which comes first.
fn operate(state: &mut InputState, other: &mut InputState, operation: impl Operation + 'static) {
    let image = ImageInfo::blank(1, 1);
    let focus = Focus::default();
    let frame = ImageFrame {
        image: &image,
        patch: &[],
        scale: 1.0,
        selection_rects: &[],
        scroll_y: 0.0,
    };
    let input = input(&focus);
    let mut widget = ViewWidget { input, frame };
    let mut tree = Tree::new::<ViewEvent, (), ()>(&widget);
    tree.state = tree::State::new(std::mem::take(state));
    let mut next: Option<Box<dyn Operation>> = Some(Box::new(operation));
    while let Some(mut operation) = next.take() {
        operation.focusable(Some(&"other".into()), BOUNDS, other);
        Widget::<ViewEvent, (), ()>::operate(
            &mut widget,
            &mut tree,
            Layout::new(BOUNDS.size()),
            &BOUNDS,
            &(),
            operation.as_mut(),
        );
        if let operation::Outcome::Chain(chained) = operation.finish() {
            next = Some(chained);
        }
    }
    *state = std::mem::take(tree.state.downcast_mut());
}

#[test]
fn focus_is_told_once_and_before_the_input() {
    let focus = Focus::default();
    let (input, mut state) = (input(&focus), InputState::default());
    let press = Event::Mouse(pressed(LEFT));
    let mouse = |event| forwarded(event, 10.0, 10.0).unwrap();
    assert_eq!(
        input.sent(&mut state, press.clone()),
        [GAINED, mouse(pressed(LEFT))]
    );
    let key = Event::Keyboard(key_released());
    let typed = [ViewEvent::Keyboard(key_released())];
    assert_eq!(input.sent(&mut state, key.clone()), typed);

    let release = Event::Mouse(released(LEFT));
    assert_eq!(input.sent(&mut state, release), [mouse(released(LEFT))]);
    let outside = at(10.0, 60.0);
    assert_eq!(input.publish(&mut state, &press, outside).0, [LOST]);
    assert_eq!(input.sent(&mut state, key), []);
}

#[test]
fn iced_moves_the_focus() {
    use operation::focusable::{focus as focus_widget, focus_next, focus_previous, unfocus};

    let focus = Focus::default();
    let (input, mut state) = (input(&focus), InputState::default());
    let mut other = InputState::default();
    let key = || Event::Keyboard(key_released());
    let typed = || ViewEvent::Keyboard(key_released());
    input.sent(&mut state, Event::Mouse(pressed(LEFT)));

    operate(&mut state, &mut other, focus_widget("other".into()));
    assert!(other.focused);
    assert_eq!(input.sent(&mut state, redraw()), [LOST]);
    assert_eq!(input.sent(&mut state, key()), []);

    operate(&mut state, &mut other, focus_next());
    assert!(!other.focused);
    assert_eq!(input.sent(&mut state, key()), [GAINED, typed()]);
    operate(&mut state, &mut other, focus_previous());
    assert!(other.focused);
    assert_eq!(input.sent(&mut state, redraw()), [LOST]);
    operate(&mut state, &mut other, focus_next());
    assert_eq!(input.sent(&mut state, redraw()), [GAINED]);
    operate(&mut state, &mut other, unfocus());
    assert_eq!(input.sent(&mut state, redraw()), [LOST]);
}

#[test]
fn focus_set_during_a_click_elsewhere_stays() {
    let focus = Focus::default();
    let (input, mut state) = (input(&focus), InputState::default());
    let outside = at(10.0, 60.0);
    let send =
        |state: &mut InputState, event| input.publish(state, &Event::Mouse(event), outside).0;
    // A checkbox publishes on press, and the app answers with `focus_next`.
    send(&mut state, pressed(LEFT));
    operation::Focusable::focus(&mut state);
    assert_eq!(send(&mut state, released(LEFT)), [GAINED]);
    // Something above the view took the press.
    assert_eq!(send(&mut state, released(LEFT)), [LOST]);
}

#[test]
fn focus_returns_with_the_window() {
    let focus = Focus::default();
    let (input, mut state) = (input(&focus), InputState::default());
    let window = |focused| {
        Event::Window(match focused {
            true => window::Event::Focused,
            false => window::Event::Unfocused,
        })
    };
    assert_eq!(input.sent(&mut state, window(false)), []);
    assert_eq!(input.sent(&mut state, window(true)), []);

    input.sent(&mut state, Event::Mouse(pressed(LEFT)));
    assert_eq!(input.sent(&mut state, window(false)), [LOST]);
    assert_eq!(input.sent(&mut state, window(true)), [GAINED]);

    // What iced does in the meantime counts.
    assert_eq!(input.sent(&mut state, window(false)), [LOST]);
    operation::Focusable::unfocus(&mut state);
    assert_eq!(input.sent(&mut state, window(true)), []);
    assert_eq!(input.sent(&mut state, window(false)), []);
    operation::Focusable::focus(&mut state);
    assert_eq!(input.sent(&mut state, redraw()), []);
    assert_eq!(input.sent(&mut state, window(true)), [GAINED]);
}

#[test]
fn focus_follows_the_view_shown() {
    let focus = Focus::default();
    let mut state = InputState::default();
    input(&focus).sent(&mut state, Event::Mouse(pressed(LEFT)));
    let next = Input {
        id: VIEW + 1,
        ..input(&focus)
    };
    let gained = [ViewEvent::Focus(VIEW + 1, true)];
    assert_eq!(next.sent(&mut state, redraw()), gained);
}

#[test]
fn view_without_a_widget_loses_the_focus() {
    let mut focus = Focus::default();
    let mut state = InputState::default();
    input(&focus).sent(&mut state, Event::Mouse(pressed(LEFT)));
    focus.view = Some(VIEW);
    let mut next = InputState::default();
    assert_eq!(input(&focus).sent(&mut next, redraw()), []);
    drop(state);
    assert_eq!(input(&focus).sent(&mut next, redraw()), [LOST]);
}

#[test]
fn tab_stays_in_a_page_that_takes_it() {
    let focus = Focus::default();
    let tab = |modifiers| {
        let key = keyboard::Key::Named(keyboard::key::Named::Tab);
        Event::Keyboard(keyboard::Event::KeyPressed {
            modified_key: key.clone(),
            key,
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Tab),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        })
    };
    let captured = |takes_tab, focused, event: &Event| {
        let input = Input {
            takes_tab,
            ..input(&focus)
        };
        let mut state = InputState {
            focused,
            ..InputState::default()
        };
        input.publish(&mut state, event, NOWHERE).2
    };
    let (none, shift) = (keyboard::Modifiers::empty(), keyboard::Modifiers::SHIFT);
    assert!(captured(true, true, &tab(none)));
    assert!(captured(true, true, &tab(shift)));
    assert!(!captured(true, true, &tab(keyboard::Modifiers::CTRL)));
    assert!(!captured(true, true, &tab(keyboard::Modifiers::ALT)));
    assert!(!captured(true, true, &tab(keyboard::Modifiers::LOGO)));
    assert!(!captured(true, true, &Event::Keyboard(key_released())));
    assert!(!captured(true, false, &tab(none)));
    assert!(!captured(false, true, &tab(none)));
}

#[test]
fn cursor_shape_only_over_the_view() {
    let shape = |cursor| input(&Focus::default()).mouse_interaction(BOUNDS, cursor);
    assert_eq!(shape(at(110.0, 60.0)), Interaction::Text);
    assert_eq!(shape(at(10.0, 60.0)), Interaction::None);
    assert_eq!(shape(NOWHERE), Interaction::None);
}

#[test]
fn state_outlives_the_widget() {
    let image = ImageInfo::blank(1, 1);
    let focus = Focus::default();
    let widget = || -> Element<'_, ViewEvent> {
        let frame = ImageFrame {
            image: &image,
            patch: &[],
            scale: 1.0,
            selection_rects: &[],
            scroll_y: 0.0,
        };
        iced::Widget::boxed(ViewWidget {
            input: input(&focus),
            frame,
        })
    };
    let mut tree = Tree::new(&widget());
    tree.state.downcast_mut::<InputState>().focused = true;
    tree.diff(&mut widget());
    assert!(tree.state.downcast_ref::<InputState>().focused);
}

/// A page without a height is shown by a shader, and one with a height as an image.
#[cfg(all(
    feature = "litehtml",
    any(feature = "servo", feature = "cef", feature = "blitz")
))]
#[test]
fn state_survives_the_first_page() {
    fn show(engine: &crate::Litehtml, id: ViewId) -> Element<'_, ViewEvent> {
        static FOCUS: std::sync::LazyLock<Focus> = std::sync::LazyLock::new(Focus::default);
        view(engine, id, SIZE, 1.0, &Arc::default(), &FOCUS, |event| {
            event
        })
    }
    let mut engine = crate::Litehtml::default();
    let id = engine.new_view(SIZE, None);
    assert_eq!(engine.get_content_height(id), 0.0);
    let mut tree = Tree::new(&show(&engine, id));
    tree.state.downcast_mut::<InputState>().focused = true;

    engine.goto(id, crate::PageType::Html("<p>page".to_string()));
    engine.request_render(id);
    assert!(engine.get_content_height(id) > 0.0);
    tree.diff(&mut show(&engine, id));
    assert!(tree.state.downcast_ref::<InputState>().focused);
}
