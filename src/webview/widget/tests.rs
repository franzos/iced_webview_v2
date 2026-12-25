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

fn input() -> Input<fn(ViewEvent) -> ViewEvent> {
    Input {
        id: VIEW,
        view_size: SIZE,
        scale: 1.0,
        scale_observer: Arc::new(AtomicU32::new(0)),
        cursor: Interaction::Text,
        to_action: |event| event,
    }
}

/// What the widget publishes for an event, and whether it asks for a frame.
fn publish(
    input: &Input<impl Fn(ViewEvent) -> ViewEvent>,
    event: &Event,
) -> (Vec<ViewEvent>, bool) {
    let mut bus = shell::Bus::new();
    let mut shell = Shell::new(&window::Headless, shell::Waker::noop(), &mut bus);
    let state = &mut InputState::default();
    input.update(state, event, BOUNDS, NOWHERE, Some(2.0), &mut shell);
    let frame = shell.redraw_request() == window::RedrawRequest::NextFrame;
    (bus.into_iter().collect(), frame)
}

#[test]
fn new_size_and_scale_are_sent_together() {
    let input = Input {
        view_size: OTHER,
        ..input()
    };
    let (sent, frame) = publish(&input, &redraw());
    assert_eq!(sent, [ViewEvent::Resize(SIZE), ViewEvent::Scale(2.0)]);
    assert!(!frame);
    assert_eq!(common::detected_scale(&input.scale_observer, 1.0), 2.0);
}

#[test]
fn new_window_scale_asks_for_a_frame() {
    let rescaled = Event::Window(window::Event::Rescaled(2.0));
    assert_eq!(publish(&input(), &rescaled), (vec![], true));
}

#[test]
fn cursor_shape_only_over_the_view() {
    let shape = |cursor| input().mouse_interaction(BOUNDS, cursor);
    assert_eq!(shape(at(110.0, 60.0)), Interaction::Text);
    assert_eq!(shape(at(10.0, 60.0)), Interaction::None);
    assert_eq!(shape(NOWHERE), Interaction::None);
}

#[test]
fn state_outlives_the_widget() {
    let image = ImageInfo::blank(1, 1);
    let widget = || -> Element<'_, ViewEvent> {
        let frame = ImageFrame {
            image: &image,
            scale: 1.0,
            selection_rects: &[],
            scroll_y: 0.0,
        };
        iced::Widget::boxed(ViewWidget {
            input: input(),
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
        view(engine, id, SIZE, 1.0, &Arc::default(), |event| event)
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
