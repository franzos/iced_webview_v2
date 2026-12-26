//! The widgets behind the `view()` functions of the basic and advanced webviews.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;

use iced::advanced::widget::{tree, Tree};
use iced::advanced::{image, layout, renderer, Clipboard, Layout, Shell, Widget};
use iced::mouse::{self, Interaction};
use iced::widget::Action;
use iced::{keyboard, touch, window, Color, Element, Event, Length, Point, Rectangle, Size};

use crate::engines::Engine;
use crate::{ImageInfo, ViewId};

#[cfg(any(feature = "servo", feature = "cef", feature = "blitz"))]
use crate::webview::shader_widget::WebViewPrimitive;
#[cfg(any(feature = "servo", feature = "cef", feature = "blitz"))]
use iced::widget::shader;

/// What a widget tells its webview. Points are logical and relative to the view. During a
/// drag they can lie outside of it.
#[derive(Debug, PartialEq)]
pub(crate) enum ViewEvent {
    Resize(Size<u32>),
    Scale(f32),
    Keyboard(keyboard::Event),
    Mouse(mouse::Event, Point),
}

/// Kept in the widget tree, so it outlives the widget, which is built anew for every message.
#[derive(Default)]
pub(crate) struct InputState {
    focused: bool,
    /// Whether the engine still has to be told when the cursor leaves.
    inside: bool,
    /// Buttons pressed inside and not released since.
    pressed: Vec<mouse::Button>,
    /// Whether the last press of the left button reached the view, and wasn't released since.
    press_seen: bool,
    /// The same for fingers.
    fingers: Vec<touch::Finger>,
    /// The last point that was forwarded.
    last: Point,
    /// The view, wanted size and view size last sent. Two views of different sizes would
    /// otherwise resize each other forever.
    resize_sent: Option<(ViewId, Size<u32>, Size<u32>)>,
    /// The same for the scale, as bits: two windows can show views of one webview.
    scale_sent: Option<(ViewId, u32, u32)>,
    /// The frame in which another one was requested to learn the scale.
    redraw_asked: Option<(ViewId, Instant)>,
}

impl InputState {
    pub(crate) fn update(
        &mut self,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
        id: ViewId,
        view_size: Size<u32>,
    ) -> Option<ViewEvent> {
        match event {
            Event::Window(window::Event::RedrawRequested(_)) => {
                // Rounded up, or a strip at the edge stays empty. The rest is clipped.
                let round = |length: f32| (length - 0.01).ceil() as u32;
                let wanted = Size::new(round(bounds.width), round(bounds.height));
                let resize = Some((id, wanted, view_size));
                if wanted == view_size || self.resize_sent == resize {
                    return None;
                }
                self.resize_sent = resize;
                Some(ViewEvent::Resize(wanted))
            }
            Event::Keyboard(event) => {
                // A Ctrl released elsewhere would stay pressed in the engine.
                let always = matches!(event, keyboard::Event::ModifiersChanged(_));
                (self.focused || always).then(|| ViewEvent::Keyboard(event.clone()))
            }
            Event::Mouse(event) => self.mouse(*event, bounds, cursor),
            // Pages don't get touches, but the focus follows them like in iced's text inputs.
            Event::Touch(event) => {
                match event {
                    touch::Event::FingerPressed { id, .. } => {
                        self.focused = cursor.is_over(bounds);
                        self.fingers.retain(|finger| finger != id);
                        self.fingers.push(*id);
                    }
                    touch::Event::FingerLifted { id, .. } | touch::Event::FingerLost { id, .. } => {
                        match self.fingers.iter().position(|finger| finger == id) {
                            Some(index) => drop(self.fingers.swap_remove(index)),
                            None => self.release(),
                        }
                    }
                    touch::Event::FingerMoved { .. } => {}
                }
                None
            }
            _ => None,
        }
    }

    fn release(&mut self) {
        // Something above the view took the press.
        if !std::mem::take(&mut self.press_seen) {
            self.focused = false;
        }
    }

    fn mouse(
        &mut self,
        event: mouse::Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<ViewEvent> {
        let position = cursor.position_from(bounds.position());
        let over = position.filter(|_| cursor.is_over(bounds));
        let point = match event {
            mouse::Event::ButtonPressed(button) => {
                if button == mouse::Button::Left {
                    self.focused = over.is_some();
                    self.press_seen = true;
                }
                let point = over?;
                if !self.pressed.contains(&button) {
                    self.pressed.push(button);
                }
                point
            }
            mouse::Event::ButtonReleased(button) => {
                if button == mouse::Button::Left {
                    self.release();
                }
                match self.pressed.iter().position(|&pressed| pressed == button) {
                    Some(index) => {
                        self.pressed.swap_remove(index);
                        position.unwrap_or(self.last)
                    }
                    None => over?,
                }
            }
            mouse::Event::CursorMoved { .. } if over.is_some() || !self.pressed.is_empty() => {
                let point = position?;
                if !self.inside {
                    // A view that competed for the size or the scale may be gone.
                    self.resize_sent = None;
                    self.scale_sent = None;
                }
                self.inside = true;
                point
            }
            mouse::Event::CursorMoved { .. } | mouse::Event::CursorLeft => {
                let left = std::mem::take(&mut self.inside);
                return left.then_some(ViewEvent::Mouse(mouse::Event::CursorLeft, self.last));
            }
            mouse::Event::WheelScrolled { .. } | mouse::Event::CursorEntered => over?,
        };
        self.last = point;
        Some(ViewEvent::Mouse(event, point))
    }

    /// Compare the scale of the view with the one of the window, which `observer` holds.
    pub(crate) fn update_scale(
        &mut self,
        event: &Event,
        id: ViewId,
        scale: f32,
        observer: &AtomicU32,
    ) -> Option<ViewEvent> {
        match event {
            // Without the scale factor of the app. Only the shader pipeline learns the exact value.
            Event::Window(window::Event::Rescaled(window_scale)) => {
                observer.store(0, Ordering::Relaxed);
                self.redraw_asked = None;
                self.scale_sent = None;
                (*window_scale != scale).then_some(ViewEvent::Scale(*window_scale))
            }
            Event::Window(window::Event::RedrawRequested(_)) => {
                let observed = observer.load(Ordering::Relaxed);
                let rescale = Some((id, observed, scale.to_bits()));
                if observed == 0 || observed == scale.to_bits() || self.scale_sent == rescale {
                    return None;
                }
                self.scale_sent = rescale;
                Some(ViewEvent::Scale(f32::from_bits(observed)))
            }
            _ => None,
        }
    }

    /// Whether another frame is needed to compare the scale. The shader pipeline only learns it
    /// while drawing. Asks for a single one, because a renderer without shaders never draws it.
    fn wants_redraw(&mut self, event: &Event, id: ViewId, observer: &AtomicU32) -> bool {
        let Event::Window(window::Event::RedrawRequested(now)) = event else {
            return false;
        };
        if observer.load(Ordering::Relaxed) != 0 {
            return false;
        }
        // iced repeats the event within a frame and only keeps the last answer.
        match self.redraw_asked {
            Some((asked, at)) if asked == id => at == *now,
            _ => {
                self.redraw_asked = Some((id, *now));
                true
            }
        }
    }
}

/// The part both widgets share.
struct Input<F> {
    id: ViewId,
    view_size: Size<u32>,
    scale: f32,
    scale_observer: Arc<AtomicU32>,
    cursor: Interaction,
    to_action: F,
}

impl<F> Input<F> {
    fn update<A>(
        &self,
        state: &mut InputState,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<Action<A>>
    where
        F: Fn(ViewEvent) -> A,
    {
        let result = state
            .update(event, bounds, cursor, self.id, self.view_size)
            .or_else(|| state.update_scale(event, self.id, self.scale, &self.scale_observer));
        if let Some(result) = result {
            return Some(Action::publish((self.to_action)(result)));
        }
        state
            .wants_redraw(event, self.id, &self.scale_observer)
            .then(Action::request_redraw)
    }

    fn mouse_interaction(&self, bounds: Rectangle, cursor: mouse::Cursor) -> Interaction {
        if cursor.is_over(bounds) {
            self.cursor
        } else {
            Interaction::None
        }
    }
}

pub(crate) fn view<'a, E, A, T>(
    engine: &'a E,
    id: ViewId,
    view_size: Size<u32>,
    scale: f32,
    scale_observer: &Arc<AtomicU32>,
    to_action: impl Fn(ViewEvent) -> A + 'a,
) -> Element<'a, A, T>
where
    E: Engine,
    A: 'a,
    T: 'a,
{
    let input = Input {
        id,
        view_size,
        scale,
        scale_observer: Arc::clone(scale_observer),
        cursor: engine.get_cursor(id),
        to_action,
    };

    // Engines that scroll on their own report no height.
    // Writing it to a texture spares iced's image cache a new entry per frame.
    #[cfg(any(feature = "servo", feature = "cef", feature = "blitz"))]
    if engine.get_content_height(id) <= 0.0 {
        return shader::Shader::new(ShaderProgram {
            input,
            image: engine.get_view(id),
            frame_viewport: engine.get_frame_viewport(id),
        })
        .width(Length::Fill)
        .height(Length::Fill)
        .into();
    }

    Element::new(ImageWidget {
        input,
        image: engine.get_view(id),
        selection_rects: engine.get_selection_rects(id),
        scroll_y: engine.get_scroll_y(id),
    })
}

/// Shows an image of the whole page, moved by the scroll offset.
struct ImageWidget<'a, F> {
    input: Input<F>,
    image: &'a ImageInfo,
    selection_rects: &'a [[f32; 4]],
    scroll_y: f32,
}

impl<A, F, Theme, Renderer> Widget<A, Theme, Renderer> for ImageWidget<'_, F>
where
    F: Fn(ViewEvent) -> A,
    Renderer: iced::advanced::Renderer + image::Renderer<Handle = image::Handle>,
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<InputState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(InputState::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::Node::new(limits.max())
    }

    fn draw(
        &self,
        _tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let fill = |renderer: &mut Renderer, bounds, color: Color| {
            let quad = renderer::Quad {
                bounds,
                ..renderer::Quad::default()
            };
            renderer.fill_quad(quad, color);
        };

        // Pages without a background are transparent.
        fill(renderer, bounds, Color::WHITE);
        renderer.with_layer(bounds, |renderer| {
            // The size the image was drawn at, so its pixels match those of the screen.
            let image_bounds = Rectangle {
                x: bounds.x,
                y: bounds.y - self.scroll_y,
                width: self.image.image_width() as f32 / self.input.scale,
                height: self.image.image_height() as f32 / self.input.scale,
            };
            renderer.draw_image(
                image::Image::new(self.image.as_handle())
                    .snap(true)
                    .filter_method(image::FilterMethod::Nearest),
                image_bounds,
                *viewport,
            );
        });

        // Within one layer, iced draws images above quads.
        if !self.selection_rects.is_empty() {
            renderer.with_layer(bounds, |renderer| {
                for &[x, y, width, height] in self.selection_rects {
                    let rect = Rectangle {
                        x: bounds.x + x,
                        y: bounds.y + y - self.scroll_y,
                        width,
                        height,
                    };
                    fill(renderer, rect, Color::from_rgba(0.26, 0.52, 0.96, 0.3));
                }
            });
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, A>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<InputState>();
        if let Some(action) = self.input.update(state, event, layout.bounds(), cursor) {
            let (message, redraw_request, _) = action.into_inner();
            shell.request_redraw_at(redraw_request);
            if let Some(message) = message {
                shell.publish(message);
            }
        }
    }

    fn mouse_interaction(
        &self,
        _tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> Interaction {
        self.input.mouse_interaction(layout.bounds(), cursor)
    }
}

/// Shows the part of a frame that covers the view through a texture of its own.
#[cfg(any(feature = "servo", feature = "cef", feature = "blitz"))]
struct ShaderProgram<'a, F> {
    input: Input<F>,
    image: &'a ImageInfo,
    frame_viewport: Rectangle,
}

#[cfg(any(feature = "servo", feature = "cef", feature = "blitz"))]
impl<A, F: Fn(ViewEvent) -> A> shader::Program<A> for ShaderProgram<'_, F> {
    type State = InputState;
    type Primitive = WebViewPrimitive;

    fn update(
        &self,
        state: &mut InputState,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<Action<A>> {
        self.input.update(state, event, bounds, cursor)
    }

    fn draw(
        &self,
        _state: &InputState,
        _cursor: mouse::Cursor,
        _bounds: Rectangle,
    ) -> WebViewPrimitive {
        WebViewPrimitive {
            pixels: self.image.pixels(),
            width: self.image.image_width(),
            height: self.image.image_height(),
            frame_viewport: self.frame_viewport,
            scale_observer: Arc::clone(&self.input.scale_observer),
        }
    }

    fn mouse_interaction(
        &self,
        _state: &InputState,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Interaction {
        self.input.mouse_interaction(bounds, cursor)
    }
}

#[cfg(test)]
mod tests;
